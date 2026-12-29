//! Seed changed lint sets without sharing writable fingerprints or outputs.
use std::cell::Cell;
use std::collections::BTreeSet;
use std::path::{Path, PathBuf};

use super::gc;

const LIBRARIES: &str = ".soldr-libraries";

/// Typed path wrapper for the read-only donor closure store (`ST-03`).
#[derive(Clone, Copy)]
pub(super) struct DonorStoreRoot<'a>(&'a Path);

impl<'a> DonorStoreRoot<'a> {
    pub(super) fn new(path: &'a Path) -> Self {
        Self(path)
    }

    pub(super) fn as_path(self) -> &'a Path {
        self.0
    }
}

/// Typed path wrapper for the staging directory receiving copied donor files
/// (`ST-03`).
#[derive(Clone, Copy)]
pub(super) struct StagingStoreRoot<'a>(&'a Path);

impl<'a> StagingStoreRoot<'a> {
    pub(super) fn new(path: &'a Path) -> Self {
        Self(path)
    }

    pub(super) fn as_path(self) -> &'a Path {
        self.0
    }
}

/// Typed path wrapper for the final destination closure store (`ST-03`).
#[derive(Clone, Copy)]
pub(super) struct FinalStoreRoot<'a>(&'a Path);

impl<'a> FinalStoreRoot<'a> {
    pub(super) fn new(path: &'a Path) -> Self {
        Self(path)
    }

    pub(super) fn as_path(self) -> &'a Path {
        self.0
    }
}

/// Classification of a `reflink_file` error so only true volume-level
/// incapability (`EOPNOTSUPP` / `ENOTSUP` / `EXDEV` / `Unsupported`) latches
/// reflink off for the rest of the tree walk (`ST-02`/`ST-03`/`ADV5-03`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum ReflinkErrorClass {
    /// Filesystem/volume does not support reflinks or source/destination span
    /// filesystems (`EOPNOTSUPP`, `ENOTSUP`, `EXDEV`, `ErrorKind::Unsupported`).
    UnsupportedOnVolume,
    /// Single file is ineligible (e.g. `EINVAL` for `FS_NOCOW_FL` on btrfs):
    /// fall back to byte copy for this file only without disabling reflink.
    IneligibleFile,
    /// Transient I/O error (`EEXIST`, `EINTR`, `EMFILE`, `ENOSPC`, etc.):
    /// fall back for this file without disabling volume reflink capability.
    Transient,
}

pub(super) fn classify_reflink_error(error: &std::io::Error) -> ReflinkErrorClass {
    if matches!(
        error.kind(),
        std::io::ErrorKind::Unsupported | std::io::ErrorKind::CrossesDevices
    ) {
        return ReflinkErrorClass::UnsupportedOnVolume;
    }
    if error.kind() == std::io::ErrorKind::InvalidInput {
        return ReflinkErrorClass::IneligibleFile;
    }
    use soldr_platform::fs::contention::{classify_reflink_raw_os_error, ReflinkRawError};
    match error.raw_os_error().and_then(classify_reflink_raw_os_error) {
        Some(ReflinkRawError::UnsupportedFilesystem | ReflinkRawError::CrossFilesystem) => {
            ReflinkErrorClass::UnsupportedOnVolume
        }
        Some(ReflinkRawError::NocowMismatch) => ReflinkErrorClass::IneligibleFile,
        None => ReflinkErrorClass::Transient,
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum VolumeReflinkCapability {
    Untested,
    Supported,
    VolumeUnsupported,
}

/// Per-tree-walk reflink capability latch (`ST-03`, `ADV5-03`).
///
/// Latches to `VolumeUnsupported` ONLY on `ReflinkErrorClass::UnsupportedOnVolume`
/// (ext4 `EOPNOTSUPP`, cross-device `EXDEV`), eliminating thousands of redundant
/// `open + create + FICLONE + unlink` syscalls on ext4 while never permanently
/// disabling CoW on btrfs for a single `FS_NOCOW_FL` (`EINVAL`) or transient error.
#[derive(Debug)]
pub(super) struct VolumeReflinkState {
    capability: Cell<VolumeReflinkCapability>,
    reflink_attempts: Cell<usize>,
    copy_fallbacks: Cell<usize>,
}

impl VolumeReflinkState {
    pub(super) fn new() -> Self {
        Self {
            capability: Cell::new(VolumeReflinkCapability::Untested),
            reflink_attempts: Cell::new(0),
            copy_fallbacks: Cell::new(0),
        }
    }

    pub(super) fn should_try_reflink(&self) -> bool {
        self.capability.get() != VolumeReflinkCapability::VolumeUnsupported
    }

    pub(super) fn record_attempt(&self) {
        self.reflink_attempts.set(self.reflink_attempts.get() + 1);
    }

    pub(super) fn record_success(&self) {
        self.capability.set(VolumeReflinkCapability::Supported);
    }

    pub(super) fn record_error(&self, class: ReflinkErrorClass) {
        self.copy_fallbacks.set(self.copy_fallbacks.get() + 1);
        if class == ReflinkErrorClass::UnsupportedOnVolume {
            self.capability
                .set(VolumeReflinkCapability::VolumeUnsupported);
        }
    }

    #[cfg(test)]
    pub(super) fn reflink_attempts(&self) -> usize {
        self.reflink_attempts.get()
    }

    #[cfg(test)]
    pub(super) fn is_volume_unsupported(&self) -> bool {
        self.capability.get() == VolumeReflinkCapability::VolumeUnsupported
    }
}

/// Proof context for a single donor-to-staging tree walk (`ST-03`).
pub(super) struct SeedTreeContext<'a> {
    pub(super) donor_root: DonorStoreRoot<'a>,
    pub(super) staging_root: StagingStoreRoot<'a>,
    pub(super) final_root: FinalStoreRoot<'a>,
    pub(super) allowed_libraries: &'a BTreeSet<String>,
    pub(super) reflink: VolumeReflinkState,
}

/// Active read snapshot lease over a donor closure store (`ADV5-02`).
///
/// Holds BOTH a shared per-key lock (excluding `gc::prune` and
/// `reconcile_store_libraries`) AND a `CargoLockGuard` over all Cargo lock
/// sentinels (`CargoLockKind::ALL` across `release/` and `debug/`).
#[must_use]
struct DonorSnapshotLease {
    _key_lock: gc::SharedKeyLock,
    _cargo_lock: crate::cache_lib::cargo_lock::CargoLockGuard,
}

impl DonorSnapshotLease {
    fn try_acquire(donor: &Path) -> Option<Self> {
        let key_lock = gc::try_lock_key_shared(donor).ok()??;
        let cargo_lock = match crate::cache_lib::cargo_lock::probe(donor) {
            Ok(crate::cache_lib::cargo_lock::CargoLockProbe::Idle(guard)) => guard,
            Ok(crate::cache_lib::cargo_lock::CargoLockProbe::Active(_)) | Err(_) => return None,
        };
        Some(Self {
            _key_lock: key_lock,
            _cargo_lock: cargo_lock,
        })
    }
}

/// Exhaustive classification of every entry encountered while seeding a donor
/// closure store (`ADV5-02`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum SeedEntryDisposition {
    CopyFile,
    CopyDir,
    CopyInternalLink,
    SkipMetadata,
    SkipFreshnessStamp,
    SkipCompiledCdylib,
    SkipLock,
    SkipRetiring,
    SkipBuildScriptRunFingerprint,
}

pub(super) fn record_libraries(
    store: &Path,
    libraries: &[PathBuf],
    _lock: &gc::ExclusiveKeyLock,
) -> std::io::Result<()> {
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

fn normalized_allowed_lib_stems(libraries: &BTreeSet<String>) -> BTreeSet<String> {
    let mut stems = BTreeSet::new();
    for name in libraries {
        stems.insert(name.clone());
        stems.insert(name.replace('-', "_"));
        stems.insert(name.replace('_', "-"));
    }
    stems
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

fn is_profile_root_dir(dir: &Path) -> bool {
    dir.file_name()
        .and_then(|n| n.to_str())
        .is_some_and(|name| matches!(name, "release" | "debug"))
}

fn is_compiled_cdylib_filename(name: &str) -> bool {
    matches!(
        Path::new(name).extension().and_then(|ext| ext.to_str()),
        Some("so" | "dylib" | "dll")
    )
}

fn cdylib_matches_allowed(name: &str, allowed_stems: &BTreeSet<String>) -> bool {
    let stem = name.strip_prefix("lib").unwrap_or(name);
    let crate_part = stem
        .split_once('@')
        .map(|(head, _)| head)
        .or_else(|| stem.split_once('.').map(|(head, _)| head))
        .unwrap_or(stem);
    allowed_stems.contains(crate_part) || allowed_stems.contains(&crate_part.replace('-', "_"))
}

fn donor_has_cargo_locks(store: &Path, toolchain: &str, allow_modern_layout: bool) -> bool {
    let mut dirs = Vec::new();
    let legacy_dir = store.join(toolchain);
    if is_real_dir(&legacy_dir) {
        dirs.push(legacy_dir);
    }
    if allow_modern_layout {
        if let Ok(entries) = std::fs::read_dir(store) {
            for entry in entries.flatten() {
                let name = entry.file_name();
                if name.to_string_lossy().starts_with('.') {
                    continue;
                }
                let subdir = entry.path();
                if is_real_dir(&subdir) {
                    dirs.push(subdir);
                }
            }
        }
    }
    for dir in dirs {
        if crate::cache_lib::cargo_lock::dir_has_any_cargo_lock(&dir) {
            return true;
        }
        for profile in ["release", "debug"] {
            if crate::cache_lib::cargo_lock::dir_has_any_cargo_lock(&dir.join(profile)) {
                return true;
            }
        }
    }
    false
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
    _dest_lock: &gc::ExclusiveKeyLock,
) -> std::io::Result<()> {
    if store.exists() {
        return Ok(());
    }
    let channel = super::normalize_store_channel(channel, triple);
    let toolchain = format!("{channel}-{triple}");
    let prefix = format!("{toolchain}-");
    let legacy_prefix = format!("{channel}-");
    let names = library_names(libraries);
    let allowed_stems = normalized_allowed_lib_stems(&names);
    let mut candidates = Vec::new();
    let read_dir = match std::fs::read_dir(root) {
        Ok(entries) => entries,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(()),
        Err(error) => return Err(error),
    };
    for entry in read_dir {
        let Ok(entry) = entry else {
            continue;
        };
        let name = entry.file_name().to_string_lossy().into_owned();
        let target_aware = name.starts_with(&prefix);
        let legacy = name
            .strip_prefix(&legacy_prefix)
            .is_some_and(|key| key.len() == 16 && key.bytes().all(|byte| byte.is_ascii_hexdigit()));
        let is_dir = match entry.file_type() {
            Ok(ft) => ft.is_dir(),
            Err(_) => continue,
        };
        if !is_dir || !(target_aware || legacy) {
            continue;
        }
        let path = entry.path();
        if !donor_has_cargo_locks(&path, &toolchain, target_aware) {
            continue;
        }
        let shared = candidate_names(&path, &toolchain)
            .intersection(&names)
            .count();
        // ADV5-02: skip candidates removed concurrently by GC instead of
        // aborting the entire seed scan.
        let Ok(modified) = std::fs::metadata(path.join(".last-used"))
            .or_else(|_| path.metadata())
            .and_then(|meta| meta.modified())
        else {
            continue;
        };
        candidates.push((shared, modified, path));
    }
    candidates.sort_by(|a, b| b.cmp(a));
    for (_, _, source) in candidates {
        // ADV5-02: never snapshot a live build writer or a donor being pruned/
        // reconciled. Hold BOTH the shared per-key lock AND all Cargo locks.
        let Some(lease) = DonorSnapshotLease::try_acquire(&source) else {
            continue;
        };
        let staging = kernal_api::fs::TemporaryDirectory::in_directory(root, ".seed-")?;
        let ctx = SeedTreeContext {
            donor_root: DonorStoreRoot::new(&source),
            staging_root: StagingStoreRoot::new(staging.path()),
            final_root: FinalStoreRoot::new(store),
            allowed_libraries: &allowed_stems,
            reflink: VolumeReflinkState::new(),
        };
        match copy_tree_with_context(&ctx, &lease) {
            Ok(()) => {
                std::fs::rename(ctx.staging_root.as_path(), store)?;
                drop(lease);
                return Ok(());
            }
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
                drop(lease);
                continue;
            }
            Err(error) => {
                drop(lease);
                return Err(error);
            }
        }
    }
    Ok(())
}

fn classify_entry(
    parent_dir: &Path,
    name: &std::ffi::OsStr,
    meta: &std::fs::Metadata,
    allowed_libraries: &BTreeSet<String>,
) -> SeedEntryDisposition {
    let in_fingerprint_dir = parent_dir
        .parent()
        .is_some_and(|parent| parent.file_name() == Some(std::ffi::OsStr::new(".fingerprint")))
        || is_build_dir_fingerprint_dir(parent_dir);
    if let Some(name_str) = name.to_str() {
        if in_fingerprint_dir && name_str.starts_with("run-build-script-") {
            return SeedEntryDisposition::SkipBuildScriptRunFingerprint;
        }
        if matches!(
            name_str,
            ".soldr-links" | ".soldr-libraries" | ".last-used" | "incremental"
        ) {
            return SeedEntryDisposition::SkipMetadata;
        }
        if name_str.starts_with(".soldr-source-digest-") {
            return SeedEntryDisposition::SkipFreshnessStamp;
        }
        if name_str.starts_with(crate::cache_lib::dylint_libraries_gc::RETIRING_VARIANT_PREFIX) {
            return SeedEntryDisposition::SkipRetiring;
        }
        // ADV5-02: never leak foreign compiled cdylibs from a donor store into
        // a destination store whose library set does not include them.
        if is_profile_root_dir(parent_dir)
            && meta.is_file()
            && !crate::platform::fs::links::is_link_or_reparse(meta)
            && is_compiled_cdylib_filename(name_str)
            && !cdylib_matches_allowed(name_str, allowed_libraries)
        {
            return SeedEntryDisposition::SkipCompiledCdylib;
        }
    }
    if crate::cache_lib::cargo_lock::is_cargo_lock_file_name(name).is_some() {
        return SeedEntryDisposition::SkipLock;
    }
    if crate::platform::fs::links::is_link_or_reparse(meta) {
        SeedEntryDisposition::CopyInternalLink
    } else if meta.is_dir() {
        SeedEntryDisposition::CopyDir
    } else {
        SeedEntryDisposition::CopyFile
    }
}

fn copy_tree_with_context(
    ctx: &SeedTreeContext<'_>,
    _lease: &DonorSnapshotLease,
) -> std::io::Result<()> {
    copy_tree_inner(
        ctx.donor_root.as_path(),
        ctx.staging_root.as_path(),
        ctx,
        &|src, dst| soldr_platform::fs::reflink::reflink_file(src, dst),
    )
}

fn copy_tree_inner<F>(
    source: &Path,
    target: &Path,
    ctx: &SeedTreeContext<'_>,
    reflink_fn: &F,
) -> std::io::Result<()>
where
    F: Fn(&Path, &Path) -> std::io::Result<()>,
{
    for entry in std::fs::read_dir(source)? {
        let entry = entry?;
        let name = entry.file_name();
        let entry_path = entry.path();
        let meta = match std::fs::symlink_metadata(&entry_path) {
            Ok(meta) => meta,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => continue,
            Err(error) => return Err(error),
        };
        let disposition = classify_entry(source, &name, &meta, ctx.allowed_libraries);
        match disposition {
            SeedEntryDisposition::SkipMetadata
            | SeedEntryDisposition::SkipFreshnessStamp
            | SeedEntryDisposition::SkipCompiledCdylib
            | SeedEntryDisposition::SkipLock
            | SeedEntryDisposition::SkipRetiring
            | SeedEntryDisposition::SkipBuildScriptRunFingerprint => continue,
            SeedEntryDisposition::CopyInternalLink => {
                let destination = target.join(&name);
                copy_link(&entry_path, &destination, ctx.donor_root, ctx.final_root)?;
            }
            SeedEntryDisposition::CopyDir => {
                let destination = target.join(&name);
                std::fs::create_dir_all(&destination)?;
                copy_tree_inner(&entry_path, &destination, ctx, reflink_fn)?;
            }
            SeedEntryDisposition::CopyFile => {
                let destination = target.join(&name);
                materialize_writable_file(
                    &entry_path,
                    &destination,
                    &meta,
                    &ctx.reflink,
                    reflink_fn,
                )?;
            }
        }
    }
    Ok(())
}

/// Materialize one seeded file using the volume capability latch (`ST-03`),
/// unlinking partial destinations on failure and guaranteeing owner-write
/// permissions (`| 0o200` on Unix) before restoring the donor mtime (`ADV5-03`).
fn materialize_writable_file<F>(
    source: &Path,
    destination: &Path,
    metadata: &std::fs::Metadata,
    reflink_state: &VolumeReflinkState,
    reflink_fn: &F,
) -> std::io::Result<()>
where
    F: Fn(&Path, &Path) -> std::io::Result<()>,
{
    let mut materialized = false;
    if reflink_state.should_try_reflink() {
        reflink_state.record_attempt();
        match reflink_fn(source, destination) {
            Ok(()) => {
                reflink_state.record_success();
                materialized = true;
            }
            Err(error) => {
                // ADV5-03: remove any partial/empty destination before copy fallback.
                let _ = std::fs::remove_file(destination);
                reflink_state.record_error(classify_reflink_error(&error));
            }
        }
    }
    if !materialized {
        if let Err(error) = std::fs::copy(source, destination) {
            let _ = std::fs::remove_file(destination);
            return Err(error);
        }
    }
    // ADV5-03: ensure seeded build outputs are always writable even when the
    // donor contained read-only files (e.g. 0o444 from Nix/RO stores).
    let file = std::fs::OpenOptions::new().read(true).open(destination)?;
    crate::platform::fs::permissions::make_writable_like(&file, &metadata.permissions())?;
    drop(file);
    // Fresh timestamps would make byte-identical fingerprints dirty.
    zccache::core::mtime::stamp_mtime(
        destination,
        zccache::core::mtime::FileTime::from_system_time(metadata.modified()?),
    )?;
    Ok(())
}

fn copy_link(
    source: &Path,
    target: &Path,
    source_root: DonorStoreRoot<'_>,
    final_root: FinalStoreRoot<'_>,
) -> std::io::Result<()> {
    // ADV5-02: skip dangling internal links instead of aborting the whole seed.
    let resolved = match source.canonicalize() {
        Ok(resolved) => resolved,
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(()),
        Err(error) => return Err(error),
    };
    let root = source_root.as_path().canonicalize()?;
    let relative = resolved.strip_prefix(&root).map_err(|error| {
        std::io::Error::other(format!(
            "cannot seed external build-output link {}: {error}",
            source.display()
        ))
    })?;
    let link = std::fs::read_link(source)?;
    let link = if link.is_absolute() {
        final_root.as_path().join(relative)
    } else {
        link
    };
    crate::platform::fs::links::create(&link.to_string_lossy(), target, resolved.is_dir())
}

#[cfg(test)]
#[path = "dylint_library_store_seed_tests.rs"]
mod tests;
