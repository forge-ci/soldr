//! Seed changed lint sets without sharing writable fingerprints or outputs.
use std::collections::BTreeSet;
use std::path::{Path, PathBuf};

const LIBRARIES: &str = ".soldr-libraries";

pub(super) fn record_libraries(store: &Path, libraries: &[PathBuf]) -> std::io::Result<()> {
    let inventory = store.join(LIBRARIES);
    std::fs::create_dir_all(&inventory)?;
    for name in library_names(libraries) {
        std::fs::write(inventory.join(name), [])?;
    }
    Ok(())
}

fn library_names(libraries: &[PathBuf]) -> BTreeSet<String> {
    libraries
        .iter()
        .filter_map(|p| p.file_name())
        .map(|name| name.to_string_lossy().into_owned())
        .collect()
}

fn is_real_dir(path: &Path) -> bool {
    std::fs::symlink_metadata(path)
        .is_ok_and(|meta| meta.is_dir() && !crate::platform::fs::links::is_link_or_reparse(&meta))
}

fn is_build_dir_fingerprint_dir(dir: &Path) -> bool {
    dir.file_name() == Some(std::ffi::OsStr::new("fingerprint"))
        && dir
            .parent()
            .and_then(Path::parent)
            .and_then(Path::parent)
            .and_then(Path::file_name)
            == Some(std::ffi::OsStr::new("build"))
}

fn donor_cargo_lock_paths(
    store: &Path,
    toolchain: &str,
    allow_modern_layout: bool,
) -> Vec<PathBuf> {
    let mut locks = BTreeSet::new();
    let legacy_dir = store.join(toolchain);
    if is_real_dir(&legacy_dir) {
        let lock = legacy_dir.join("release/.cargo-lock");
        if lock.is_file() {
            locks.insert(lock);
        }
    }
    if allow_modern_layout {
        if let Ok(entries) = std::fs::read_dir(store) {
            for entry in entries.flatten() {
                let name = entry.file_name();
                if name.to_string_lossy().starts_with('.') {
                    continue;
                }
                let subdir = entry.path();
                if !is_real_dir(&subdir) {
                    continue;
                }
                let lock = subdir.join("release/.cargo-lock");
                if lock.is_file() {
                    locks.insert(lock);
                }
            }
        }
    }
    locks.into_iter().collect()
}

fn candidate_names(store: &Path, toolchain: &str) -> BTreeSet<String> {
    if let Ok(entries) = std::fs::read_dir(store.join(LIBRARIES)) {
        return entries
            .filter_map(Result::ok)
            .map(|entry| entry.file_name().to_string_lossy().into_owned())
            .collect();
    }
    // Existing stores predate the manifest. Their stamped cdylibs identify lints.
    let mut names = BTreeSet::new();
    let mut release_dirs = vec![store.join(toolchain).join("release")];
    if let Ok(entries) = std::fs::read_dir(store) {
        for entry in entries.flatten() {
            if entry.file_name().to_string_lossy().starts_with('.') {
                continue;
            }
            let path = entry.path();
            if is_real_dir(&path) {
                release_dirs.push(path.join("release"));
            }
        }
    }
    for release_dir in release_dirs {
        for entry in std::fs::read_dir(release_dir)
            .into_iter()
            .flatten()
            .filter_map(Result::ok)
        {
            let name = entry.file_name().to_string_lossy().into_owned();
            if let Some((stem, _)) = name.split_once('@') {
                names.insert(stem.strip_prefix("lib").unwrap_or(stem).to_owned());
            }
        }
    }
    names
}

pub(super) fn seed_store(
    root: &Path,
    store: &Path,
    channel: &str,
    triple: &str,
    libraries: &[PathBuf],
) -> std::io::Result<()> {
    if store.exists() {
        return Ok(());
    }
    let channel = super::normalize_store_channel(channel, triple);
    let toolchain = format!("{channel}-{triple}");
    let prefix = format!("{toolchain}-");
    let legacy_prefix = format!("{channel}-");
    let names = library_names(libraries);
    let mut candidates = Vec::new();
    for entry in std::fs::read_dir(root)? {
        let entry = entry?;
        let name = entry.file_name().to_string_lossy().into_owned();
        let target_aware = name.starts_with(&prefix);
        let legacy = name
            .strip_prefix(&legacy_prefix)
            .is_some_and(|key| key.len() == 16 && key.bytes().all(|byte| byte.is_ascii_hexdigit()));
        if !entry.file_type()?.is_dir() || !(target_aware || legacy) {
            continue;
        }
        let path = entry.path();
        let lock_paths = donor_cargo_lock_paths(&path, &toolchain, target_aware);
        if lock_paths.is_empty() {
            continue;
        }
        let shared = candidate_names(&path, &toolchain)
            .intersection(&names)
            .count();
        let modified = std::fs::metadata(path.join(".last-used"))
            .or_else(|_| path.metadata())?
            .modified()?;
        candidates.push((shared, modified, path, lock_paths));
    }
    candidates.sort_by(|a, b| b.cmp(a));
    for (_, _, source, lock_paths) in candidates {
        // Never snapshot a live build writer. Lock every target dir inside the
        // donor store non-blockingly before copying.
        let mut lock_guards = Vec::with_capacity(lock_paths.len());
        let mut all_locked = true;
        for lock_path in &lock_paths {
            let Ok(lock) = std::fs::OpenOptions::new()
                .read(true)
                .write(true)
                .open(lock_path)
            else {
                all_locked = false;
                break;
            };
            let Ok(guard) = kernal_api::platform::fs::try_lock_exclusive_owned(lock) else {
                all_locked = false;
                break;
            };
            lock_guards.push(guard);
        }
        if !all_locked {
            continue;
        }
        let staging = kernal_api::fs::TemporaryDirectory::in_directory(root, ".seed-")?;
        copy_tree(&source, staging.path(), &source, store)?;
        std::fs::rename(staging.path(), store)?;
        drop(lock_guards);
        return Ok(());
    }
    Ok(())
}

fn copy_tree(
    source: &Path,
    target: &Path,
    source_root: &Path,
    final_root: &Path,
) -> std::io::Result<()> {
    for entry in std::fs::read_dir(source)? {
        let entry = entry?;
        let name = entry.file_name();
        // Script output can contain absolute donor paths (for example native
        // link-search directories). Reuse the executable, but rerun the script
        // so its output describes this store before dependent units are reused.
        // Scrub both legacy `.fingerprint/<pkg>/run-build-script-*` and Cargo
        // `build-dir-new-layout` `build/<pkg>/<hash>/fingerprint/run-build-script-*`
        // (LINT-05 / soldr#5767).
        let in_fingerprint_dir = source
            .parent()
            .is_some_and(|parent| parent.file_name() == Some(std::ffi::OsStr::new(".fingerprint")))
            || is_build_dir_fingerprint_dir(source);
        if in_fingerprint_dir
            && name
                .to_str()
                .is_some_and(|name| name.starts_with("run-build-script-"))
        {
            continue;
        }
        // Backlinks/recency belong to the new key; locks, retiring variants,
        // and incremental state cannot be reused. Links must stay inside the
        // source store.
        if name.to_str().is_some_and(|name| {
            matches!(
                name,
                ".soldr-links" | ".soldr-libraries" | ".last-used" | "incremental"
            ) || name.starts_with(crate::cache_lib::dylint_libraries_gc::RETIRING_VARIANT_PREFIX)
        }) || crate::cache_lib::cargo_lock::is_cargo_lock_file_name(&name).is_some()
        {
            continue;
        }
        let destination = target.join(name);
        let kind = entry.file_type()?;
        if crate::platform::fs::links::is_link_or_reparse(&std::fs::symlink_metadata(entry.path())?)
        {
            copy_link(&entry.path(), &destination, source_root, final_root)?;
        } else if kind.is_dir() {
            std::fs::create_dir_all(&destination)?;
            copy_tree(&entry.path(), &destination, source_root, final_root)?;
        } else if kind.is_file() {
            if soldr_platform::fs::reflink::reflink_file(&entry.path(), &destination).is_err() {
                std::fs::copy(entry.path(), &destination)?;
            }
            // Fresh timestamps would make byte-identical fingerprints dirty.
            let metadata = entry.metadata()?;
            zccache::core::mtime::stamp_mtime(
                &destination,
                zccache::core::mtime::FileTime::from_system_time(metadata.modified()?),
            )?;
            std::fs::set_permissions(&destination, metadata.permissions())?;
        }
    }
    Ok(())
}

fn copy_link(
    source: &Path,
    target: &Path,
    source_root: &Path,
    final_root: &Path,
) -> std::io::Result<()> {
    let resolved = source.canonicalize()?;
    let root = source_root.canonicalize()?;
    let relative = resolved.strip_prefix(&root).map_err(|error| {
        std::io::Error::other(format!(
            "cannot seed external build-output link {}: {error}",
            source.display()
        ))
    })?;
    let link = std::fs::read_link(source)?;
    let link = if link.is_absolute() {
        final_root.join(relative)
    } else {
        link
    };
    crate::platform::fs::links::create(&link.to_string_lossy(), target, resolved.is_dir())
}

#[cfg(test)]
#[path = "dylint_library_store_seed_tests.rs"]
mod tests;
