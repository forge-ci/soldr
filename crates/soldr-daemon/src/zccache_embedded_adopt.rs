//! Adopt a previous daemon generation's compiler store (soldr#3568 follow-up).
//!
//! Each daemon image owns a private store, `daemon-state/embedded-v1-<route>`,
//! and the route name follows the image hash. A new soldr image therefore
//! started with an empty store even when the previous generation's store sat
//! beside it, idle: every soldr upgrade discarded the cache, and CI's Tier-2
//! `zccache-unit` restore, which brings back the previous commit's generation,
//! served 0 hits (full CI run 39980588657: 0 HIT on every ci-test stage).
//!
//! A generation whose store does not exist yet takes over the largest idle
//! sibling store of the same zccache version. "Idle" means no live daemon
//! holds its writer lock, and the lock is held across the rename so no daemon
//! can claim the store mid-move. The store is content-addressed and every
//! entry is keyed by its compiler identity, so reusing it across soldr images
//! is as safe as one generation reusing its own store across restarts.
//!
//! Only a store of the same image *lineage* is adopted: one created by a
//! daemon whose image came from the same source path. CI runs two soldrs
//! against one root -- the released bootstrap and the source build -- and
//! adopting by size alone let the source daemon take the bootstrap's store
//! each run: the bootstrap then started empty, and the source daemon served
//! the bootstrap's contexts, so both lanes missed every unit (soldr#3882).

use super::*;
use kernal_api::log::tracing;

/// The daemon image's lineage label ([`image_lineage`]), set by the broker's
/// service definition.
pub const SOLDR_DAEMON_IMAGE_SOURCE_ENV_VAR: &str = "SOLDR_DAEMON_IMAGE_SOURCE";

/// Runner directories whose absolute location differs per runner slot
/// (soldr#4619). A daemon image below one of them is recorded relative to it,
/// so the same build in slot 9 and slot 26 shares one lineage.
pub const SLOT_ANCHOR_ENV_VARS: [&str; 5] = [
    "RUNNER_TEMP",
    "RUNNER_TOOL_CACHE",
    "GITHUB_WORKSPACE",
    "RUNNER_WORKSPACE",
    "HOME",
];

/// The lineage label for a daemon image at `binary` (soldr#4619).
///
/// soldr#3882 keyed lineage on the image's raw path so CI's bootstrap soldr
/// and its source-built driver never adopt each other's store. On a forge
/// Dell that path also carries the runner slot (`.../s9/_work/_temp/...`), so
/// a store recorded in one slot was never adopted in another. The longest
/// anchor directory containing the image is replaced by `${NAME}`; the rest
/// of the path still tells the bootstrap and the source build apart. An
/// image under no anchor keeps its raw path.
pub fn image_lineage(binary: &std::path::Path, anchors: &[(&str, std::path::PathBuf)]) -> String {
    let best = anchors
        .iter()
        .filter(|(_, dir)| !dir.as_os_str().is_empty())
        .filter_map(|(name, dir)| Some((name, dir, binary.strip_prefix(dir).ok()?)))
        .max_by_key(|(_, dir, _)| dir.components().count());
    let Some((name, _, rest)) = best else {
        return binary.display().to_string();
    };
    let rest: Vec<String> = rest
        .components()
        .map(|part| part.as_os_str().to_string_lossy().into_owned())
        .collect();
    format!("${{{name}}}/{}", rest.join("/"))
}

/// [`image_lineage`] with anchors read from this process's environment.
/// Anchors are canonicalized like the image path; one that does not resolve
/// is skipped.
pub fn image_lineage_from_env(binary: &std::path::Path) -> String {
    let anchors: Vec<(&str, std::path::PathBuf)> = SLOT_ANCHOR_ENV_VARS
        .iter()
        .filter_map(|name| {
            let key = crate::core::EnvKey::from_name(name).expect("registered runner anchor");
            let dir = key.get_os().filter(|value| !value.is_empty())?;
            Some((*name, std::fs::canonicalize(dir).ok()?))
        })
        .collect();
    image_lineage(binary, &anchors)
}

/// Store-root file naming the lineage that created the store.
const LINEAGE_FILE: &str = "image-source";

/// Record this daemon's lineage in its store, so a later generation of the
/// same lineage can adopt it. Best effort: a missing marker only means the
/// store is never adopted.
pub(crate) fn record_lineage(stable_root: &std::path::Path, lineage: Option<&str>) {
    let Some(lineage) = lineage else {
        return;
    };
    let marker = stable_root.join(LINEAGE_FILE);
    if std::fs::read_to_string(&marker).is_ok_and(|current| current == lineage) {
        return;
    }
    if let Err(error) = std::fs::write(&marker, lineage) {
        eprintln!(
            "soldr-daemon: could not record store lineage at {}: {error}",
            marker.display()
        );
    }
}

/// Whether `stable_root` is a schema-keyed store (`embedded-v1-schema-*`,
/// soldr#5474) intentionally shared across all binaries speaking that schema.
fn is_schema_keyed_root(path: &std::path::Path) -> bool {
    path.file_name()
        .and_then(|name| name.to_str())
        .is_some_and(|name| name.starts_with(schema::EMBEDDED_SCHEMA_DIR_PREFIX))
}

fn is_cross_device_error(error: &std::io::Error) -> bool {
    error.kind() == std::io::ErrorKind::CrossesDevices
}

fn is_runtime_coordination_entry(name: &std::ffi::OsStr, is_dir: bool) -> bool {
    let Some(name) = name.to_str() else {
        return false;
    };
    if is_dir {
        return name == "staging";
    }
    name == ZCCACHE_WRITER_LOCK_FILE
        || name.ends_with(".lock")
        || name.ends_with(".sock")
        || name.ends_with(".socket")
        || name.ends_with(".pid")
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum StagingAdoptOutcome {
    Adopted,
    AlreadyExists,
}

fn copy_store_tree(src: &std::path::Path, dst: &std::path::Path) -> std::io::Result<()> {
    let mut pending = vec![(src.to_path_buf(), dst.to_path_buf())];
    while let Some((src_dir, dst_dir)) = pending.pop() {
        std::fs::create_dir_all(&dst_dir)?;
        for entry in std::fs::read_dir(&src_dir)? {
            let entry = entry?;
            let src_path = entry.path();
            let metadata = std::fs::symlink_metadata(&src_path)?;
            if crate::cache_lib::path_safety::is_link_or_reparse(&metadata) {
                continue;
            }
            if is_runtime_coordination_entry(&entry.file_name(), metadata.is_dir()) {
                continue;
            }
            let dst_path = dst_dir.join(entry.file_name());
            if metadata.is_dir() {
                pending.push((src_path, dst_path));
            } else if metadata.is_file() && std::fs::hard_link(&src_path, &dst_path).is_err() {
                std::fs::copy(&src_path, &dst_path)?;
            }
        }
    }
    Ok(())
}

/// Overlayfs lower-layer directories return `EXDEV` on `rename(2)` when
/// `redirect_dir=off` (soldr#5572). Copy `sibling` into a fresh upper-layer
/// staging directory beside `stable_root` and atomically rename that staging
/// directory into place.
fn adopt_via_staging_copy(
    parent: &std::path::Path,
    sibling: &std::path::Path,
    stable_root: &std::path::Path,
) -> std::io::Result<StagingAdoptOutcome> {
    let staging = kernal_api::fs::TemporaryDirectory::in_directory(parent, ".adopt-")?;
    copy_store_tree(sibling, staging.path())?;
    match std::fs::rename(staging.path(), stable_root) {
        Ok(()) => {
            let _ = staging.persist();
            Ok(StagingAdoptOutcome::Adopted)
        }
        Err(_) if stable_root.exists() => Ok(StagingAdoptOutcome::AlreadyExists),
        Err(error) => Err(error),
    }
}

fn try_cross_device_adopt(
    parent: &std::path::Path,
    sibling: &std::path::Path,
    stable_root: &std::path::Path,
    lock: zccache::core::cache_root_lock::CacheRootWriterLock,
    rename_error: &std::io::Error,
) -> bool {
    eprintln!(
        "soldr-daemon: rename {} -> {} hit cross-device/overlayfs error ({rename_error}); falling back to staging copy+rename",
        sibling.display(),
        stable_root.display()
    );
    let outcome = adopt_via_staging_copy(parent, sibling, stable_root);
    match outcome {
        Ok(StagingAdoptOutcome::Adopted) => {
            // Reclaim/whiteout the old sibling so overlayfs snapshots do not
            // double-count both the legacy and schema-keyed stores. Route the
            // removal through the host-wide artifact lease while keeping the
            // writer lock held on Unix (Windows refuses to rename a directory
            // containing an open handle, so release the handle under the
            // exclusive host lease immediately before rename).
            let delete_outcome =
                crate::cache_lib::artifact_lease::delete_artifact_allowing_exdev_in_place(
                    sibling,
                    |_resolved| {
                        if crate::platform::host::facts::os()
                            == crate::platform::host::facts::HostOs::Windows
                        {
                            lock.release();
                        }
                        Ok(crate::cache_lib::artifact_lease::Recheck::Delete(lock))
                    },
                );
            match delete_outcome {
                crate::cache_lib::artifact_lease::DeleteOutcome::Deleted
                | crate::cache_lib::artifact_lease::DeleteOutcome::Missing => {}
                crate::cache_lib::artifact_lease::DeleteOutcome::DeletedWithLeftover {
                    leftover,
                    error,
                } => {
                    eprintln!(
                        "soldr-daemon: adopted {} as {} via staging copy, but leftover {} could not be removed: {error}",
                        sibling.display(),
                        stable_root.display(),
                        leftover.display()
                    );
                }
                crate::cache_lib::artifact_lease::DeleteOutcome::Kept(reason) => {
                    eprintln!(
                        "soldr-daemon: adopted {} as {} via staging copy, but kept old sibling: {reason}",
                        sibling.display(),
                        stable_root.display()
                    );
                }
            }
            eprintln!(
                "soldr-daemon: adopted sibling store {} as {} (cross-device copy fallback)",
                sibling.display(),
                stable_root.display()
            );
            tracing::info!(
                from = %sibling.display(),
                to = %stable_root.display(),
                "adopted an idle sibling generation's embedded zccache store via cross-device copy fallback"
            );
            true
        }
        Ok(StagingAdoptOutcome::AlreadyExists) => {
            drop(lock);
            eprintln!(
                "soldr-daemon: store adoption raced cleanly: {} already exists",
                stable_root.display()
            );
            true
        }
        Err(copy_error) => {
            drop(lock);
            eprintln!(
                "soldr-daemon: could not adopt sibling store {} as {} via cross-device fallback: {copy_error}",
                sibling.display(),
                stable_root.display()
            );
            tracing::warn!(
                %copy_error,
                from = %sibling.display(),
                to = %stable_root.display(),
                "could not adopt a sibling generation's embedded zccache store via cross-device fallback"
            );
            false
        }
    }
}

pub(crate) fn adopt_sibling_store(
    paths: &SoldrPaths,
    stable_root: &std::path::Path,
    lineage: Option<&str>,
) -> Result<(), EmbeddedServiceError> {
    adopt_sibling_store_within(&paths.root, stable_root, lineage)
}

pub(crate) fn adopt_sibling_store_within(
    boundary: &std::path::Path,
    stable_root: &std::path::Path,
    lineage: Option<&str>,
) -> Result<(), EmbeddedServiceError> {
    adopt_sibling_store_with_mover(boundary, stable_root, lineage, |from, to| {
        std::fs::rename(from, to)
    })
}

fn log_adopted_store(sibling: &std::path::Path, stable_root: &std::path::Path) {
    // soldr#3882: stderr lands in `daemon-spawn.log`, which CI uploads;
    // a tracing record would not.
    eprintln!(
        "soldr-daemon: adopted sibling store {} as {}",
        sibling.display(),
        stable_root.display()
    );
    tracing::info!(
        from = %sibling.display(),
        to = %stable_root.display(),
        "adopted an idle sibling generation's embedded zccache store"
    );
}

fn try_adopt_candidate<F>(
    parent: &std::path::Path,
    sibling: &std::path::Path,
    stable_root: &std::path::Path,
    rename_dir: &mut F,
) -> bool
where
    F: FnMut(&std::path::Path, &std::path::Path) -> std::io::Result<()>,
{
    let version_root = sibling.join(zccache::core::config::versioned_subdir());
    let Ok(lock) = zccache::core::cache_root_lock::CacheRootWriterLock::acquire(&version_root)
    else {
        // A live daemon owns it; try the next largest.
        eprintln!(
            "soldr-daemon: store adoption skipped {} (held by a live daemon)",
            sibling.display()
        );
        return false;
    };
    // Pre-schema stores have no format identity. Check once under the writer
    // lock before either rename or the overlayfs copy fallback. An incompatible
    // graph also prevents the next checkpoint from being written (#5919).
    if is_schema_keyed_root(stable_root) {
        use zccache::depgraph::{classify_load, DepGraphLoadOutcome};
        let path = schema::EmbeddedCacheSchema::depgraph_path_in(sibling);
        if !matches!(
            classify_load(&path),
            DepGraphLoadOutcome::Missing | DepGraphLoadOutcome::Loaded { .. }
        ) {
            eprintln!(
                "soldr-daemon: skipping legacy store with incompatible dependency graph at {}",
                path.display()
            );
            return false;
        }
    }
    match rename_dir(sibling, stable_root) {
        Ok(()) => {
            drop(lock);
            log_adopted_store(sibling, stable_root);
            return true;
        }
        Err(error) if is_cross_device_error(&error) => {
            return try_cross_device_adopt(parent, sibling, stable_root, lock, &error);
        }
        Err(_) => {}
    }

    // Windows refuses to rename a directory with an open handle inside; retry
    // after releasing. A daemon that claims the store in between holds its own
    // handle there, so the retry then fails the same way.
    lock.release();
    let retry = rename_dir(sibling, stable_root);
    drop(lock);
    match retry {
        Ok(()) => {
            log_adopted_store(sibling, stable_root);
            true
        }
        Err(error) if is_cross_device_error(&error) => {
            let Ok(copy_lock) =
                zccache::core::cache_root_lock::CacheRootWriterLock::acquire(&version_root)
            else {
                eprintln!(
                    "soldr-daemon: store adoption skipped {} (claimed before cross-device fallback)",
                    sibling.display()
                );
                return false;
            };
            try_cross_device_adopt(parent, sibling, stable_root, copy_lock, &error)
        }
        Err(error) => {
            eprintln!(
                "soldr-daemon: could not adopt sibling store {} as {}: {error}",
                sibling.display(),
                stable_root.display()
            );
            tracing::warn!(
                %error,
                from = %sibling.display(),
                to = %stable_root.display(),
                "could not adopt a sibling generation's embedded zccache store"
            );
            false
        }
    }
}

fn adopt_sibling_store_with_mover<F>(
    boundary: &std::path::Path,
    stable_root: &std::path::Path,
    lineage: Option<&str>,
    mut rename_dir: F,
) -> Result<(), EmbeddedServiceError>
where
    F: FnMut(&std::path::Path, &std::path::Path) -> std::io::Result<()>,
{
    // soldr#3882: every outcome is printed to the daemon's stderr (CI's
    // uploaded daemon-spawn.log). A silent no-op left a 0-hit lane with no
    // way to tell which of these held.
    let schema_keyed = is_schema_keyed_root(stable_root);
    if !schema_keyed && lineage.is_none() {
        eprintln!("soldr-daemon: store adoption off: no {SOLDR_DAEMON_IMAGE_SOURCE_ENV_VAR}");
        return Ok(());
    }
    if stable_root.exists() {
        eprintln!(
            "soldr-daemon: store adoption not needed: {} exists",
            stable_root.display()
        );
        return Ok(());
    }
    let Some(parent) = stable_root.parent().filter(|parent| parent.exists()) else {
        eprintln!(
            "soldr-daemon: store adoption found no store directory beside {}",
            stable_root.display()
        );
        return Ok(());
    };
    let validated_parent =
        crate::cache_lib::path_safety::validate_owned_directory(boundary, parent)?;
    let candidates = sibling_stores_largest_first(
        validated_parent.as_path(),
        stable_root,
        lineage,
        schema_keyed,
    )?;
    if candidates.is_empty() {
        if schema_keyed {
            eprintln!(
                "soldr-daemon: store adoption found no idle legacy sibling for schema root {}: {}",
                stable_root.display(),
                describe_siblings(parent)
            );
        } else {
            eprintln!(
                "soldr-daemon: store adoption found no sibling of lineage {}: {}",
                lineage.unwrap_or("<none>"),
                describe_siblings(parent)
            );
        }
    }
    for sibling in candidates {
        if try_adopt_candidate(
            validated_parent.as_path(),
            &sibling,
            stable_root,
            &mut rename_dir,
        ) {
            return Ok(());
        }
    }
    Ok(())
}

/// `name=lineage` for every generation store beside this one, for the
/// no-candidate diagnostic.
fn describe_siblings(parent: &std::path::Path) -> String {
    let Ok(entries) = std::fs::read_dir(parent) else {
        return "unreadable".into();
    };
    let mut seen: Vec<String> = entries
        .flatten()
        .filter_map(|entry| {
            let name = entry.file_name().to_str()?.to_string();
            let marker = std::fs::read_to_string(entry.path().join(LINEAGE_FILE))
                .unwrap_or_else(|_| "<no marker>".into());
            let index = entry
                .path()
                .join(zccache::core::config::versioned_subdir())
                .join("index.bin");
            let index = std::fs::metadata(index)
                .map(|meta| format!("index={}B", meta.len()))
                .unwrap_or_else(|_| "no index".into());
            Some(format!("{name}={marker} ({index})"))
        })
        .collect();
    seen.sort();
    if seen.is_empty() {
        "none".into()
    } else {
        seen.join(", ")
    }
}

/// Sibling generation stores for this zccache version, largest artifact index
/// first: the most to offer. Size, not age, because a store just created by
/// another generation is the newest and the emptiest. Every candidate is
/// returned, not just the largest: in CI the largest is often the bootstrap
/// soldr's own store, still held by its live daemon, while the previous
/// commit's idle store sits right behind it (soldr#3882).
///
/// For schema-keyed stores (`embedded-v1-schema-*`, soldr#5474 / soldr#5572),
/// `allow_any_lineage` permits one-time migration from any idle pre-#5474
/// `embedded-v1-<route>` sibling regardless of old binary lineage while still
/// excluding incompatible `embedded-v1-schema-*` directories.
fn sibling_stores_largest_first(
    parent: &std::path::Path,
    stable_root: &std::path::Path,
    lineage: Option<&str>,
    allow_any_lineage: bool,
) -> std::io::Result<Vec<std::path::PathBuf>> {
    let version = zccache::core::config::versioned_subdir();
    let mut stores = Vec::new();
    for entry in std::fs::read_dir(parent)? {
        let path = entry?.path();
        let is_generation = path
            .file_name()
            .and_then(|name| name.to_str())
            .is_some_and(|name| {
                name.starts_with("embedded-v1-")
                    && !name.starts_with(schema::EMBEDDED_SCHEMA_DIR_PREFIX)
            });
        if !is_generation || path == stable_root {
            continue;
        }
        let Ok(metadata) = std::fs::symlink_metadata(&path) else {
            continue;
        };
        if !metadata.is_dir() || crate::cache_lib::path_safety::is_link_or_reparse(&metadata) {
            continue;
        }
        if !allow_any_lineage
            && std::fs::read_to_string(path.join(LINEAGE_FILE))
                .ok()
                .as_deref()
                != lineage
        {
            continue;
        }
        let Ok(index) = std::fs::metadata(path.join(&version).join("index.bin")) else {
            continue;
        };
        stores.push((index.len(), path));
    }
    stores.sort_by_key(|(size, _)| std::cmp::Reverse(*size));
    Ok(stores.into_iter().map(|(_, path)| path).collect())
}

#[cfg(test)]
mod tests {
    use super::*;

    const LINEAGE: &str = "/ci/soldr-source-driver/debug/soldr";

    fn store(parent: &std::path::Path, name: &str, index_bytes: usize) -> std::path::PathBuf {
        lineage_store(parent, name, index_bytes, LINEAGE)
    }

    fn lineage_store(
        parent: &std::path::Path,
        name: &str,
        index_bytes: usize,
        lineage: &str,
    ) -> std::path::PathBuf {
        let root = parent.join(name);
        let version = root.join(zccache::core::config::versioned_subdir());
        std::fs::create_dir_all(&version).unwrap();
        std::fs::write(version.join("index.bin"), vec![0_u8; index_bytes]).unwrap();
        record_lineage(&root, Some(lineage));
        root
    }

    fn fixture() -> (
        kernal_api::fs::TemporaryDirectory,
        SoldrPaths,
        std::path::PathBuf,
    ) {
        let temp = kernal_api::fs::TemporaryDirectory::new().unwrap();
        let paths = SoldrPaths::with_root(temp.path().join(".soldr"));
        let parent = paths.cache.join("zccache").join("daemon-state");
        std::fs::create_dir_all(&parent).unwrap();
        (temp, paths, parent)
    }

    /// soldr#4619: the same source-built driver in two Dell runner slots.
    fn slot_anchors(slot: &str) -> Vec<(&'static str, std::path::PathBuf)> {
        let base =
            std::path::PathBuf::from(format!("/var/lib/obs-runner/dyn/forge-ci/{slot}/_work"));
        vec![
            ("RUNNER_TEMP", base.join("_temp")),
            ("RUNNER_TOOL_CACHE", base.join("_tool")),
            ("RUNNER_WORKSPACE", base.join("soldr")),
            ("GITHUB_WORKSPACE", base.join("soldr").join("soldr")),
        ]
    }

    fn source_driver(slot: &str) -> std::path::PathBuf {
        std::path::PathBuf::from(format!(
            "/var/lib/obs-runner/dyn/forge-ci/{slot}/_work/_temp/soldr-source-driver/x86_64-unknown-linux-gnu/debug/soldr"
        ))
    }

    #[test]
    fn the_lineage_does_not_carry_the_runner_slot() {
        let s9 = image_lineage(&source_driver("s9"), &slot_anchors("s9"));
        let s26 = image_lineage(&source_driver("s26"), &slot_anchors("s26"));
        assert_eq!(s9, s26);
        assert_eq!(
            s9,
            "${RUNNER_TEMP}/soldr-source-driver/x86_64-unknown-linux-gnu/debug/soldr"
        );
    }

    #[test]
    fn a_store_recorded_in_one_slot_is_adopted_in_another() {
        let (_temp, paths, parent) = fixture();
        let s9 = image_lineage(&source_driver("s9"), &slot_anchors("s9"));
        lineage_store(&parent, "embedded-v1-soldr-daemon-s9", 700, &s9);
        let s26 = image_lineage(&source_driver("s26"), &slot_anchors("s26"));
        let current = parent.join("embedded-v1-soldr-daemon-s26");
        adopt_sibling_store(&paths, &current, Some(&s26)).unwrap();
        let version = zccache::core::config::versioned_subdir();
        assert_eq!(
            std::fs::metadata(current.join(&version).join("index.bin"))
                .unwrap()
                .len(),
            700
        );
    }

    #[test]
    fn the_bootstrap_store_is_still_not_adopted_by_the_source_driver() {
        let (_temp, paths, parent) = fixture();
        let bootstrap_binary = std::path::PathBuf::from(
            "/var/lib/obs-runner/dyn/forge-ci/s9/_work/_tool/soldr/0.9.66/x64/soldr",
        );
        let bootstrap = image_lineage(&bootstrap_binary, &slot_anchors("s9"));
        let kept = lineage_store(
            &parent,
            "embedded-v1-soldr-daemon-bootstrap",
            900,
            &bootstrap,
        );
        let source = image_lineage(&source_driver("s26"), &slot_anchors("s26"));
        assert_ne!(bootstrap, source);
        let current = parent.join("embedded-v1-soldr-daemon-new");
        adopt_sibling_store(&paths, &current, Some(&source)).unwrap();
        assert!(!current.exists());
        assert!(kept.exists());
    }

    #[test]
    fn the_longest_anchor_wins_and_an_unanchored_image_keeps_its_path() {
        let anchors = vec![
            ("HOME", std::path::PathBuf::from("/home/runner")),
            (
                "RUNNER_TEMP",
                std::path::PathBuf::from("/home/runner/work/_temp"),
            ),
            ("RUNNER_WORKSPACE", std::path::PathBuf::new()),
        ];
        assert_eq!(
            image_lineage(
                std::path::Path::new("/home/runner/work/_temp/d/soldr"),
                &anchors
            ),
            "${RUNNER_TEMP}/d/soldr"
        );
        assert_eq!(
            image_lineage(std::path::Path::new("/opt/soldr/bin/soldr"), &anchors),
            "/opt/soldr/bin/soldr"
        );
    }

    #[test]
    fn a_new_generation_adopts_the_largest_idle_sibling_store() {
        let (_temp, paths, parent) = fixture();
        store(&parent, "embedded-v1-soldr-daemon-old", 900);
        store(&parent, "embedded-v1-soldr-daemon-bootstrap", 10);
        let current = parent.join("embedded-v1-soldr-daemon-new");
        adopt_sibling_store(&paths, &current, Some(LINEAGE)).unwrap();
        let version = zccache::core::config::versioned_subdir();
        assert_eq!(
            std::fs::metadata(current.join(&version).join("index.bin"))
                .unwrap()
                .len(),
            900
        );
        assert!(!parent.join("embedded-v1-soldr-daemon-old").exists());
        assert!(parent.join("embedded-v1-soldr-daemon-bootstrap").exists());
    }

    #[test]
    fn a_store_held_by_a_live_daemon_is_never_adopted() {
        let (_temp, paths, parent) = fixture();
        let live = store(&parent, "embedded-v1-soldr-daemon-live", 900);
        let version_root = live.join(zccache::core::config::versioned_subdir());
        let _held =
            zccache::core::cache_root_lock::CacheRootWriterLock::acquire(&version_root).unwrap();
        let current = parent.join("embedded-v1-soldr-daemon-new");
        adopt_sibling_store(&paths, &current, Some(LINEAGE)).unwrap();
        assert!(!current.exists());
        assert!(live.exists());
    }

    #[test]
    fn a_live_largest_store_does_not_block_adopting_the_next_idle_one() {
        let (_temp, paths, parent) = fixture();
        let live = store(&parent, "embedded-v1-soldr-daemon-bootstrap", 900);
        store(&parent, "embedded-v1-soldr-daemon-previous", 500);
        let version = zccache::core::config::versioned_subdir();
        let _held =
            zccache::core::cache_root_lock::CacheRootWriterLock::acquire(&live.join(&version))
                .unwrap();
        let current = parent.join("embedded-v1-soldr-daemon-new");
        adopt_sibling_store(&paths, &current, Some(LINEAGE)).unwrap();
        assert_eq!(
            std::fs::metadata(current.join(&version).join("index.bin"))
                .unwrap()
                .len(),
            500
        );
        assert!(live.exists());
        assert!(!parent.join("embedded-v1-soldr-daemon-previous").exists());
    }

    #[test]
    fn another_lineages_store_is_never_adopted() {
        let (_temp, paths, parent) = fixture();
        let bootstrap = lineage_store(
            &parent,
            "embedded-v1-soldr-daemon-bootstrap",
            900,
            "/ci/setup-soldr/bin/soldr",
        );
        let previous = store(&parent, "embedded-v1-soldr-daemon-previous", 500);
        let current = parent.join("embedded-v1-soldr-daemon-new");
        adopt_sibling_store(&paths, &current, Some(LINEAGE)).unwrap();
        let version = zccache::core::config::versioned_subdir();
        assert_eq!(
            std::fs::metadata(current.join(&version).join("index.bin"))
                .unwrap()
                .len(),
            500
        );
        assert!(bootstrap.exists());
        assert!(!previous.exists());
    }

    #[test]
    fn a_daemon_without_a_lineage_adopts_nothing() {
        let (_temp, paths, parent) = fixture();
        let old = store(&parent, "embedded-v1-soldr-daemon-old", 900);
        let current = parent.join("embedded-v1-soldr-daemon-new");
        adopt_sibling_store(&paths, &current, None).unwrap();
        assert!(!current.exists());
        assert!(old.exists());
    }

    #[test]
    fn an_existing_store_is_kept() {
        let (_temp, paths, parent) = fixture();
        store(&parent, "embedded-v1-soldr-daemon-old", 900);
        let current = store(&parent, "embedded-v1-soldr-daemon-new", 5);
        adopt_sibling_store(&paths, &current, Some(LINEAGE)).unwrap();
        assert!(parent.join("embedded-v1-soldr-daemon-old").exists());
        let version = zccache::core::config::versioned_subdir();
        assert_eq!(
            std::fs::metadata(current.join(&version).join("index.bin"))
                .unwrap()
                .len(),
            5
        );
    }

    #[test]
    fn schema_keyed_store_skips_stale_legacy_graph_and_adopts_next_candidate() {
        let (_temp, paths, parent) = fixture();
        let stale = store(&parent, "embedded-v1-soldr-daemon-stale", 900);
        let compatible = store(&parent, "embedded-v1-soldr-daemon-compatible", 500);
        let snapshot = schema::EmbeddedCacheSchema::depgraph_path_in(&stale);
        std::fs::create_dir_all(snapshot.parent().unwrap()).unwrap();
        let mut header = zccache::depgraph::snapshot::DEPGRAPH_MAGIC.to_vec();
        header.extend_from_slice(&(zccache::depgraph::DEPGRAPH_VERSION - 1).to_le_bytes());
        header.extend_from_slice(&0_u64.to_le_bytes());
        std::fs::write(&snapshot, &header).unwrap();
        assert!(matches!(
            zccache::depgraph::classify_load(&snapshot),
            zccache::depgraph::DepGraphLoadOutcome::VersionMismatch { .. }
        ));
        let schema_root = parent.join(schema::EmbeddedCacheSchema::CURRENT.dir_name());
        adopt_sibling_store(&paths, &schema_root, None).unwrap();
        assert!(schema_root.is_dir());
        assert!(!compatible.exists());
        assert_eq!(std::fs::read(snapshot).unwrap(), header);
    }

    #[test]
    fn schema_keyed_store_adopts_idle_legacy_sibling_across_lineages() {
        let (_temp, paths, parent) = fixture();
        let bootstrap = lineage_store(
            &parent,
            "embedded-v1-soldr-daemon-bootstrap",
            900,
            "/opt/forge/soldr/linux-x64-u1001/setup-soldr/bin/soldr",
        );
        let source = lineage_store(
            &parent,
            "embedded-v1-soldr-daemon-source",
            500,
            "${RUNNER_TEMP}/soldr-source-driver/x86_64-unknown-linux-gnu/debug/soldr",
        );
        let schema_root = parent.join(schema::EmbeddedCacheSchema::CURRENT.dir_name());
        adopt_sibling_store(
            &paths,
            &schema_root,
            Some("${RUNNER_TEMP}/soldr-hosted-lint/bin/soldr"),
        )
        .unwrap();
        let version = zccache::core::config::versioned_subdir();
        assert_eq!(
            std::fs::metadata(schema_root.join(&version).join("index.bin"))
                .unwrap()
                .len(),
            900
        );
        assert!(!bootstrap.exists());
        assert!(source.exists());
    }

    #[test]
    fn schema_keyed_store_adopts_when_lineage_is_none() {
        let (_temp, paths, parent) = fixture();
        let legacy = lineage_store(
            &parent,
            "embedded-v1-soldr-daemon-bootstrap",
            750,
            "/opt/forge/soldr/setup-soldr/bin/soldr",
        );
        let schema_root = parent.join(schema::EmbeddedCacheSchema::CURRENT.dir_name());
        adopt_sibling_store(&paths, &schema_root, None).unwrap();
        let version = zccache::core::config::versioned_subdir();
        assert_eq!(
            std::fs::metadata(schema_root.join(&version).join("index.bin"))
                .unwrap()
                .len(),
            750
        );
        assert!(!legacy.exists());
    }

    #[test]
    fn adopt_falls_back_to_copy_and_rename_on_exdev() {
        let (_temp, paths, parent) = fixture();
        let legacy = lineage_store(
            &parent,
            "embedded-v1-soldr-daemon-bootstrap",
            900,
            "/opt/forge/soldr/setup-soldr/bin/soldr",
        );
        let version = zccache::core::config::versioned_subdir();
        let legacy_ver = legacy.join(&version);
        std::fs::create_dir_all(legacy_ver.join("artifacts")).unwrap();
        std::fs::create_dir_all(legacy_ver.join("depgraph")).unwrap();
        std::fs::create_dir_all(legacy_ver.join("staging")).unwrap();
        std::fs::write(legacy_ver.join("artifacts").join("unit.o"), b"cached-obj").unwrap();
        let snapshot = schema::EmbeddedCacheSchema::depgraph_path_in(&legacy);
        zccache::depgraph::save_to_file(&zccache::depgraph::DepGraph::new(), &snapshot).unwrap();
        let graph = std::fs::read(snapshot).unwrap();
        std::fs::write(legacy_ver.join("staging").join("partial.tmp"), b"transient").unwrap();
        std::fs::write(legacy_ver.join("stale.pid"), b"12345").unwrap();

        let schema_root = parent.join(schema::EmbeddedCacheSchema::CURRENT.dir_name());
        adopt_sibling_store_with_mover(
            &paths.root,
            &schema_root,
            Some("${RUNNER_TEMP}/soldr-hosted-lint/bin/soldr"),
            |_from, _to| Err(std::io::Error::from(std::io::ErrorKind::CrossesDevices)),
        )
        .unwrap();

        let adopted_ver = schema_root.join(&version);
        assert_eq!(
            std::fs::metadata(adopted_ver.join("index.bin"))
                .unwrap()
                .len(),
            900
        );
        assert_eq!(
            std::fs::read(adopted_ver.join("artifacts").join("unit.o")).unwrap(),
            b"cached-obj"
        );
        assert_eq!(
            std::fs::read(adopted_ver.join("depgraph").join("depgraph.bin")).unwrap(),
            graph
        );
        assert!(!adopted_ver.join(ZCCACHE_WRITER_LOCK_FILE).exists());
        assert!(!adopted_ver.join("staging").exists());
        assert!(!adopted_ver.join("stale.pid").exists());
        assert!(!legacy.exists());
        let leftover_staging: Vec<_> = std::fs::read_dir(&parent)
            .unwrap()
            .flatten()
            .filter(|entry| {
                entry
                    .file_name()
                    .to_str()
                    .is_some_and(|name| name.starts_with(".adopt-"))
            })
            .collect();
        assert!(leftover_staging.is_empty(), "{leftover_staging:?}");
    }

    #[test]
    fn adopt_exdev_fallback_handles_concurrent_target_creation_cleanly() {
        let (_temp, paths, parent) = fixture();
        let legacy = lineage_store(
            &parent,
            "embedded-v1-soldr-daemon-bootstrap",
            900,
            "/opt/forge/soldr/setup-soldr/bin/soldr",
        );
        let schema_root = parent.join(schema::EmbeddedCacheSchema::CURRENT.dir_name());
        let version = zccache::core::config::versioned_subdir();

        // Simulate a sibling daemon creating `schema_root` after our initial
        // existence check and before staging rename completes.
        let racing_root = schema_root.clone();
        let racing_version = version.clone();
        adopt_sibling_store_with_mover(
            &paths.root,
            &schema_root,
            Some("${RUNNER_TEMP}/soldr-hosted-lint/bin/soldr"),
            move |_from, _to| {
                std::fs::create_dir_all(racing_root.join(&racing_version)).unwrap();
                std::fs::write(
                    racing_root.join(&racing_version).join("index.bin"),
                    vec![7_u8; 42],
                )
                .unwrap();
                Err(std::io::Error::from(std::io::ErrorKind::CrossesDevices))
            },
        )
        .unwrap();

        assert_eq!(
            std::fs::metadata(schema_root.join(&version).join("index.bin"))
                .unwrap()
                .len(),
            42
        );
        assert!(legacy.exists());
        let leftover_staging: Vec<_> = std::fs::read_dir(&parent)
            .unwrap()
            .flatten()
            .filter(|entry| {
                entry
                    .file_name()
                    .to_str()
                    .is_some_and(|name| name.starts_with(".adopt-"))
            })
            .collect();
        assert!(leftover_staging.is_empty(), "{leftover_staging:?}");
    }
}
