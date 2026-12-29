//! Race-free immutable directory publication and parallel copy-on-write
//! tree materialization (soldr#4707, soldr#5828).
//!
//! Sealed bases under `~/.soldr/cache/snapshots/bases/<key_id>/` and
//! `~/.soldr/cache/cook/unpacked/<sha256>/` are published once into a unique
//! per-process `.staging-*` directory and atomically renamed into place.
//! Sibling-won-race returns `Ok(PublishOutcome::AlreadyExisted)` without ever
//! deleting a live base (avoiding the #4685 race).
//!
//! Tree materialization walks all entries including hidden directories/files
//! (`.staged-v2`, `.cowhash-*`, `.fingerprint`), clones files in parallel with
//! copy-on-write reflinks falling back to regular copies (never hardlinks,
//! obeying #4382), restores writable permissions (`0644`/`0755`), and stamps
//! exact nanosecond mtimes.
//!
//! Reflink state is tracked by [`VolumeReflinkState`]: only filesystem-wide
//! [`ReflinkOutcome::UnsupportedFilesystem`] or [`ReflinkOutcome::CrossFilesystem`]
//! disables further reflink attempts for the walk — single-file `FS_NOCOW_FL`
//! (`EINVAL`) mismatches and transient I/O errors never poison sibling files.
//! Every destination file is staged into a unique sibling temp file and
//! atomically renamed into place so failed reflinks or copies can never leave
//! truncated files that poison `skip_existing: true`.

use std::io;
use std::path::{Component, Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};

use rayon::prelude::*;

pub use soldr_platform::fs::delivery_probe::{
    classify_reflink_error, try_reflink_file, ReflinkOutcome,
};

static STAGE_TMP_SEQ: AtomicU64 = AtomicU64::new(0);

/// Whether [`publish_immutable_dir`] published a fresh directory or observed
/// that an immutable base already existed (either before staging or because a
/// concurrent sibling won the rename race).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PublishOutcome {
    Published,
    AlreadyExisted,
}

/// Validated single directory segment safe to publish beneath an immutable
/// parent directory without path traversal or hidden dot-prefixes (ST-10).
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct SafeDirSegment(String);

impl SafeDirSegment {
    pub fn parse(name: &str) -> io::Result<Self> {
        validate_single_dir_name(name)?;
        Ok(Self(name.to_owned()))
    }

    #[must_use]
    pub fn as_str(&self) -> &str {
        &self.0
    }
}

/// Strongly typed immutable base directory (source role in tree
/// materialization so `src` and `dst` cannot be swapped, ST-10).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SealedBaseDir(PathBuf);

impl SealedBaseDir {
    pub fn open_existing(path: impl Into<PathBuf>) -> io::Result<Self> {
        let path = path.into();
        if !path.is_dir() {
            return Err(io::Error::new(
                io::ErrorKind::NotFound,
                format!("materialize source directory missing: {}", path.display()),
            ));
        }
        Ok(Self(path))
    }

    #[must_use]
    pub fn as_path(&self) -> &Path {
        &self.0
    }
}

/// Strongly typed writable target directory (destination role in tree
/// materialization so `src` and `dst` cannot be swapped, ST-10).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct WritableTargetDir(PathBuf);

impl WritableTargetDir {
    #[must_use]
    pub fn new(path: impl Into<PathBuf>) -> Self {
        Self(path.into())
    }

    #[must_use]
    pub fn as_path(&self) -> &Path {
        &self.0
    }
}

/// Policy for existing files in the destination tree (ST-10).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum MaterializeCollisionPolicy {
    /// Leave already-existing destination files untouched (additive hydrate).
    SkipExisting,
    /// Atomically replace already-existing destination files.
    ReplaceExisting,
}

/// Options controlling [`materialize_tree_reflink_or_copy`].
#[derive(Debug, Clone, Copy, Default)]
pub struct MaterializeOptions {
    /// Leave already-existing destination files untouched (additive hydrate).
    pub skip_existing: bool,
}

impl From<MaterializeOptions> for MaterializeCollisionPolicy {
    fn from(opts: MaterializeOptions) -> Self {
        if opts.skip_existing {
            Self::SkipExisting
        } else {
            Self::ReplaceExisting
        }
    }
}

/// Thread-safe reflink capability latch for a `(src, dst)` tree walk
/// (soldr#5828, ADV1-06, ST-02).
///
/// Only transitions to disabled on [`ReflinkOutcome::UnsupportedFilesystem`] or
/// [`ReflinkOutcome::CrossFilesystem`]. Single-file `FS_NOCOW_FL` (`EINVAL`)
/// mismatches and transient I/O errors are counted without disabling reflinks
/// for the remaining walk.
#[derive(Debug, Default)]
pub struct VolumeReflinkState {
    disabled: AtomicBool,
    nocow_fallbacks: AtomicU64,
    transient_fallbacks: AtomicU64,
}

impl VolumeReflinkState {
    /// Create a fresh enabled reflink state.
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    /// Create a state pre-latched to copy-only.
    #[must_use]
    pub fn disabled() -> Self {
        Self {
            disabled: AtomicBool::new(true),
            nocow_fallbacks: AtomicU64::new(0),
            transient_fallbacks: AtomicU64::new(0),
        }
    }

    /// Initialize state from filesystem topologies of `(src, dst)`, avoiding
    /// wasted `FICLONE` attempts on known non-reflink or disjoint filesystems
    /// while staying enabled across sibling btrfs subvolumes on the same pool.
    #[must_use]
    pub fn for_paths(src: &Path, dst: &Path) -> Self {
        use soldr_platform::fs::volume::{topology, FsTopology};
        let src_topo = topology(src);
        let dst_topo = topology(dst);
        let known_no_reflink = src_topo.is_known_non_reflink()
            || dst_topo.is_known_non_reflink()
            || (!matches!(src_topo, FsTopology::Unknown)
                && !matches!(dst_topo, FsTopology::Unknown)
                && !src_topo.same_reflink_domain(&dst_topo));
        if known_no_reflink {
            Self::disabled()
        } else {
            Self::new()
        }
    }

    #[must_use]
    pub fn should_attempt(&self) -> bool {
        !self.disabled.load(Ordering::Relaxed)
    }

    #[must_use]
    pub fn is_disabled(&self) -> bool {
        self.disabled.load(Ordering::Relaxed)
    }

    /// Record the outcome of one reflink attempt.
    pub fn record_outcome(&self, outcome: &ReflinkOutcome) {
        match outcome {
            ReflinkOutcome::Cloned => {}
            ReflinkOutcome::UnsupportedFilesystem | ReflinkOutcome::CrossFilesystem => {
                self.disabled.store(true, Ordering::Relaxed);
            }
            ReflinkOutcome::NocowMismatch => {
                self.nocow_fallbacks.fetch_add(1, Ordering::Relaxed);
            }
            ReflinkOutcome::TransientError(_) => {
                self.transient_fallbacks.fetch_add(1, Ordering::Relaxed);
            }
        }
    }

    #[must_use]
    pub fn nocow_fallbacks(&self) -> u64 {
        self.nocow_fallbacks.load(Ordering::Relaxed)
    }

    #[must_use]
    pub fn transient_fallbacks(&self) -> u64 {
        self.transient_fallbacks.load(Ordering::Relaxed)
    }
}

/// Summary counters returned by [`materialize_tree_reflink_or_copy`].
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub struct MaterializeReport {
    pub files_materialized: u64,
    pub files_reflinked: u64,
    pub files_copied: u64,
    pub files_skipped: u64,
    pub dirs_created: u64,
}

/// Populate a unique `.staging-*` directory inside `parent` and atomically
/// publish it at `parent.join(final_name)`.
///
/// If `final_dir` already exists before staging or is published concurrently
/// by a sibling process/thread, returns `Ok((final_dir, PublishOutcome::AlreadyExisted))`
/// and drops only this caller's private staging directory. Never calls
/// `remove_dir_all` on `final_dir`.
pub fn publish_immutable_dir<F>(
    parent: &Path,
    final_name: &str,
    populate: F,
) -> io::Result<(PathBuf, PublishOutcome)>
where
    F: FnOnce(&Path) -> io::Result<()>,
{
    let segment = SafeDirSegment::parse(final_name)?;
    std::fs::create_dir_all(parent)?;
    let final_dir = parent.join(segment.as_str());
    if final_dir.is_dir() {
        return Ok((final_dir, PublishOutcome::AlreadyExisted));
    }

    let staged = kernal_api::fs::TemporaryDirectory::in_directory(parent, ".staging-")?;
    populate(staged.path())?;
    soldr_platform::fs::permissions::restore_mode(staged.path(), Some(0o755))?;

    match kernal_api::platform::fs::replacement::rename_generation(staged.path(), &final_dir) {
        Ok(()) => {
            let _ = staged.persist();
            Ok((final_dir, PublishOutcome::Published))
        }
        Err(_) if final_dir.is_dir() => {
            drop(staged);
            Ok((final_dir, PublishOutcome::AlreadyExisted))
        }
        Err(error) => Err(error),
    }
}

/// Strongly typed tree materialization from a [`SealedBaseDir`] into a
/// [`WritableTargetDir`] governed by [`MaterializeCollisionPolicy`] and a
/// shared [`VolumeReflinkState`] (ST-10).
pub fn materialize_sealed_to_target(
    src: &SealedBaseDir,
    dst: &WritableTargetDir,
    policy: MaterializeCollisionPolicy,
    reflink_state: &VolumeReflinkState,
) -> io::Result<MaterializeReport> {
    materialize_tree_with_hooks(
        src.as_path(),
        dst.as_path(),
        policy,
        reflink_state,
        try_reflink_file,
        |s, d| std::fs::copy(s, d).map(|_| ()),
    )
}

/// Materialize all regular files and directories from `src` into `dst` using
/// parallel copy-on-write reflinks with regular-copy fallback.
///
/// Preserves hidden files/directories (`.staged-v2`, `.cowhash-*`,
/// `.fingerprint`), restores writable permissions (`| 0o200` so `0644`/`0755`
/// stay writable and `+x` is preserved), preserves exact nanosecond mtimes via
/// `zccache::core::mtime::stamp_mtime`, never creates hardlinks, never
/// follows/dereferences escaping symlinks, never leaves truncated partial files
/// on error, and never performs per-file `fsync`.
pub fn materialize_tree_reflink_or_copy(
    src: &Path,
    dst: &Path,
    opts: MaterializeOptions,
) -> io::Result<MaterializeReport> {
    let sealed = SealedBaseDir::open_existing(src)?;
    let target = WritableTargetDir::new(dst);
    let reflink_state = VolumeReflinkState::for_paths(src, dst);
    materialize_sealed_to_target(&sealed, &target, opts.into(), &reflink_state)
}

/// RAII cleanup guard ensuring a sibling staging file is always unlinked if
/// materialization fails before atomic rename publication.
struct TempFileGuard {
    path: Option<PathBuf>,
}

impl TempFileGuard {
    fn new(path: PathBuf) -> Self {
        Self { path: Some(path) }
    }

    fn path(&self) -> &Path {
        self.path.as_deref().expect("temp file path present")
    }

    fn disarm(&mut self) {
        self.path = None;
    }
}

impl Drop for TempFileGuard {
    fn drop(&mut self) {
        if let Some(path) = self.path.take() {
            let _ = std::fs::remove_file(path);
        }
    }
}

fn sibling_temp_path(target: &Path) -> io::Result<PathBuf> {
    let parent = target.parent().ok_or_else(|| {
        io::Error::new(
            io::ErrorKind::InvalidInput,
            format!("materialize target has no parent: {}", target.display()),
        )
    })?;
    let seq = STAGE_TMP_SEQ.fetch_add(1, Ordering::Relaxed);
    Ok(parent.join(format!(".soldr-mat-{}-{seq}.tmp", std::process::id())))
}

/// Validate that a symlink located at `rel` inside the source tree resolves
/// strictly within the source tree root (rejecting absolute targets and
/// `..` escapes).
fn validate_intra_tree_symlink(rel: &Path, link_target: &Path) -> io::Result<()> {
    if link_target.is_absolute() {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            format!(
                "refusing absolute symlink target {} at {}",
                link_target.display(),
                rel.display()
            ),
        ));
    }
    let mut depth: isize = 0;
    if let Some(parent) = rel.parent() {
        for comp in parent.components() {
            if matches!(comp, Component::Normal(_)) {
                depth += 1;
            }
        }
    }
    for comp in link_target.components() {
        match comp {
            Component::CurDir => {}
            Component::Normal(_) => depth += 1,
            Component::ParentDir => {
                depth -= 1;
                if depth < 0 {
                    return Err(io::Error::new(
                        io::ErrorKind::InvalidInput,
                        format!(
                            "refusing escaping symlink target {} at {}",
                            link_target.display(),
                            rel.display()
                        ),
                    ));
                }
            }
            Component::RootDir | Component::Prefix(_) => {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidInput,
                    format!(
                        "refusing non-relative symlink target {} at {}",
                        link_target.display(),
                        rel.display()
                    ),
                ));
            }
        }
    }
    Ok(())
}

/// Verify no existing path component between `dst_root` and `dir` is a symlink.
fn ensure_no_symlink_dir_escape(dst_root: &Path, rel_dir: &Path) -> io::Result<()> {
    let mut current = dst_root.to_path_buf();
    for comp in rel_dir.components() {
        if let Component::Normal(part) = comp {
            current.push(part);
            if let Ok(meta) = std::fs::symlink_metadata(&current) {
                if meta.file_type().is_symlink() {
                    return Err(io::Error::new(
                        io::ErrorKind::InvalidInput,
                        format!(
                            "refusing to traverse destination symlink directory {}",
                            current.display()
                        ),
                    ));
                }
            }
        }
    }
    Ok(())
}

type SourceTreeEntries = (
    Vec<PathBuf>,
    Vec<(PathBuf, PathBuf)>,
    Vec<(PathBuf, PathBuf)>,
);

fn collect_source_tree_entries(src: &Path) -> io::Result<SourceTreeEntries> {
    let mut rel_dirs = Vec::new();
    let mut files = Vec::new();
    let mut symlinks = Vec::new();
    for entry in kernal_api::fs::DirectoryWalk::new(src.to_path_buf())
        .parallelism(kernal_api::fs::DirectoryWalkParallelism::Sequential)
        .walk()
    {
        let entry = entry.map_err(|error| io::Error::other(error.to_string()))?;
        let path = entry.into_path();
        let Ok(rel) = path.strip_prefix(src).map(Path::to_path_buf) else {
            continue;
        };
        if rel.as_os_str().is_empty() {
            continue;
        }
        // Inspect with symlink_metadata so symlinks never dereference outside `src`.
        let ft = std::fs::symlink_metadata(&path)?.file_type();
        if ft.is_symlink() {
            let link_target = std::fs::read_link(&path)?;
            validate_intra_tree_symlink(&rel, &link_target)?;
            symlinks.push((rel, link_target));
        } else if ft.is_dir() {
            rel_dirs.push(rel);
        } else if ft.is_file() {
            files.push((path, rel));
        }
    }
    Ok((rel_dirs, files, symlinks))
}

fn materialize_tree_with_hooks<R, C>(
    src: &Path,
    dst: &Path,
    policy: MaterializeCollisionPolicy,
    reflink_state: &VolumeReflinkState,
    reflink_fn: R,
    copy_fn: C,
) -> io::Result<MaterializeReport>
where
    R: Fn(&Path, &Path) -> ReflinkOutcome + Sync,
    C: Fn(&Path, &Path) -> io::Result<()> + Sync,
{
    if !src.is_dir() {
        return Err(io::Error::new(
            io::ErrorKind::NotFound,
            format!("materialize source directory missing: {}", src.display()),
        ));
    }

    let (mut rel_dirs, files, symlinks) = collect_source_tree_entries(src)?;

    let mut dirs_created: u64 = 0;
    if !dst.is_dir() {
        std::fs::create_dir_all(dst)?;
        dirs_created = dirs_created.saturating_add(1);
    }
    rel_dirs.sort();
    for rel_dir in &rel_dirs {
        ensure_no_symlink_dir_escape(dst, rel_dir)?;
        let target_dir = dst.join(rel_dir);
        if !target_dir.is_dir() {
            std::fs::create_dir_all(&target_dir)?;
            dirs_created = dirs_created.saturating_add(1);
        }
    }

    let skip_existing = policy == MaterializeCollisionPolicy::SkipExisting;
    let files_materialized = AtomicU64::new(0);
    let files_reflinked = AtomicU64::new(0);
    let files_copied = AtomicU64::new(0);
    let files_skipped = AtomicU64::new(0);

    files
        .par_iter()
        .try_for_each(|(src_file, rel)| -> io::Result<()> {
            let target = dst.join(rel);
            if skip_existing && target.symlink_metadata().is_ok() {
                files_skipped.fetch_add(1, Ordering::Relaxed);
                return Ok(());
            }

            let meta = std::fs::symlink_metadata(src_file)?;
            let src_mode = soldr_platform::fs::permissions::mode(src_file);
            let src_mtime = meta
                .modified()
                .ok()
                .map(zccache::core::mtime::FileTime::from_system_time);
            let mut staged = TempFileGuard::new(sibling_temp_path(&target)?);

            let did_reflink = if reflink_state.should_attempt() {
                let outcome = reflink_fn(src_file, staged.path());
                match outcome {
                    ReflinkOutcome::Cloned => {
                        files_reflinked.fetch_add(1, Ordering::Relaxed);
                        true
                    }
                    other @ (ReflinkOutcome::UnsupportedFilesystem
                    | ReflinkOutcome::CrossFilesystem
                    | ReflinkOutcome::NocowMismatch
                    | ReflinkOutcome::TransientError(_)) => {
                        reflink_state.record_outcome(&other);
                        let _ = std::fs::remove_file(staged.path());
                        false
                    }
                }
            } else {
                false
            };

            if !did_reflink {
                copy_fn(src_file, staged.path())?;
                files_copied.fetch_add(1, Ordering::Relaxed);
            }

            let writable_mode = src_mode.map(|bits| (bits & 0o777) | 0o200);
            soldr_platform::fs::permissions::restore_mode(staged.path(), writable_mode)?;
            if let Some(mtime) = src_mtime {
                zccache::core::mtime::stamp_mtime(staged.path(), mtime)?;
            }

            if skip_existing && target.symlink_metadata().is_ok() {
                files_skipped.fetch_add(1, Ordering::Relaxed);
                return Ok(());
            }

            std::fs::rename(staged.path(), &target)?;
            staged.disarm();
            files_materialized.fetch_add(1, Ordering::Relaxed);
            Ok(())
        })?;

    // Recreate validated intra-tree relative symlinks without dereferencing.
    for (rel, link_target) in symlinks {
        let target = dst.join(&rel);
        if skip_existing && target.symlink_metadata().is_ok() {
            files_skipped.fetch_add(1, Ordering::Relaxed);
            continue;
        }
        if target.symlink_metadata().is_ok() {
            let _ = std::fs::remove_file(&target);
        }
        let target_str = link_target.to_string_lossy();
        soldr_platform::fs::links::create(&target_str, &target, false)?;
        files_materialized.fetch_add(1, Ordering::Relaxed);
    }

    Ok(MaterializeReport {
        files_materialized: files_materialized.load(Ordering::Relaxed),
        files_reflinked: files_reflinked.load(Ordering::Relaxed),
        files_copied: files_copied.load(Ordering::Relaxed),
        files_skipped: files_skipped.load(Ordering::Relaxed),
        dirs_created,
    })
}

/// Measure total regular-file bytes under `root` (including hidden files).
pub fn dir_regular_bytes(root: &Path) -> u64 {
    if !root.is_dir() {
        return 0;
    }
    let mut total = 0u64;
    for entry in kernal_api::fs::DirectoryWalk::new(root.to_path_buf())
        .parallelism(kernal_api::fs::DirectoryWalkParallelism::Sequential)
        .walk()
    {
        let entry = match entry {
            Ok(entry) => entry,
            Err(error) => {
                kernal_api::log::tracing::debug!(
                    root = %root.display(),
                    error = %error,
                    "skipping unreadable entry while measuring directory bytes"
                );
                continue;
            }
        };
        if entry.is_file() {
            if let Ok(meta) = entry.metadata() {
                total = total.saturating_add(meta.len());
            }
        }
    }
    total
}

fn validate_single_dir_name(name: &str) -> io::Result<()> {
    let mut components = Path::new(name).components();
    match (components.next(), components.next()) {
        (Some(Component::Normal(_)), None) if !name.is_empty() && !name.starts_with('.') => Ok(()),
        _ => Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            format!("invalid immutable directory name: {name:?}"),
        )),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::{Arc, Barrier};
    use std::time::{Duration, UNIX_EPOCH};

    #[test]
    fn concurrent_four_thread_publish_race_succeeds_without_leftover_staging() {
        let root = kernal_api::fs::TemporaryDirectory::new().expect("tempdir");
        let parent = root.path().join("bases");
        let barrier = Arc::new(Barrier::new(4));
        let mut handles = Vec::new();
        for tid in 0..4 {
            let parent = parent.clone();
            let barrier = Arc::clone(&barrier);
            handles.push(std::thread::spawn(move || {
                barrier.wait();
                publish_immutable_dir(&parent, "shared-key-01", |staging| {
                    std::fs::create_dir_all(staging.join(".staged-v2"))?;
                    std::fs::write(staging.join("manifest.json"), b"{\"ok\":true}")?;
                    std::fs::write(
                        staging.join(".staged-v2").join("output-0"),
                        format!("payload-from-winner-compatible-{tid:02}"),
                    )?;
                    Ok(())
                })
            }));
        }

        let mut published_count = 0usize;
        let mut existed_count = 0usize;
        for handle in handles {
            let (dir, outcome) = handle.join().expect("thread join").expect("publish ok");
            assert_eq!(dir, parent.join("shared-key-01"));
            match outcome {
                PublishOutcome::Published => published_count += 1,
                PublishOutcome::AlreadyExisted => existed_count += 1,
            }
        }
        assert_eq!(published_count, 1, "exactly one thread must win publish");
        assert_eq!(
            existed_count, 3,
            "three siblings must observe AlreadyExisted"
        );

        // Zero leftover `.staging-*` directories.
        let entries: Vec<String> = std::fs::read_dir(&parent)
            .expect("read parent")
            .map(|e| e.expect("entry").file_name().to_string_lossy().into_owned())
            .collect();
        assert_eq!(entries, vec!["shared-key-01"]);
        assert_eq!(
            std::fs::read(parent.join("shared-key-01/manifest.json")).expect("read manifest"),
            b"{\"ok\":true}"
        );
    }

    #[test]
    fn materialize_preserves_hidden_files_ns_mtimes_and_writable_exec_modes() {
        let root = kernal_api::fs::TemporaryDirectory::new().expect("tempdir");
        let src = root.path().join("base");
        let dst = root.path().join("target");
        std::fs::create_dir_all(src.join(".staged-v2/nested")).expect("mkdir");
        let exe = src.join(".staged-v2/nested/build-script-build");
        let hidden = src.join(".staged-v2/.cowhash-abcd");
        std::fs::write(&exe, b"#!/bin/sh\necho ok\n").expect("write exe");
        std::fs::write(&hidden, b"digest-bytes").expect("write hidden");

        soldr_platform::fs::permissions::restore_mode(&exe, Some(0o755)).expect("chmod exe");
        soldr_platform::fs::permissions::restore_mode(&hidden, Some(0o644)).expect("chmod hidden");

        let exact_ts = UNIX_EPOCH + Duration::new(1_700_000_123, 456_789_000);
        let exact_ft = zccache::core::mtime::FileTime::from_system_time(exact_ts);
        zccache::core::mtime::stamp_mtime(&exe, exact_ft).expect("stamp exe");
        zccache::core::mtime::stamp_mtime(&hidden, exact_ft).expect("stamp hidden");

        let report = materialize_tree_reflink_or_copy(
            &src,
            &dst,
            MaterializeOptions {
                skip_existing: true,
            },
        )
        .expect("materialize");
        assert_eq!(report.files_materialized, 2);
        assert_eq!(report.files_skipped, 0);
        assert_eq!(report.files_reflinked + report.files_copied, 2);

        let dst_exe = dst.join(".staged-v2/nested/build-script-build");
        let dst_hidden = dst.join(".staged-v2/.cowhash-abcd");
        assert!(dst_exe.is_file());
        assert_eq!(std::fs::read(&dst_hidden).expect("read"), b"digest-bytes");

        if let Some(mode) = soldr_platform::fs::permissions::mode(&dst_exe) {
            assert_eq!(
                mode & 0o777,
                0o755,
                "exec + writable mode must be preserved"
            );
        }
        if let Some(mode) = soldr_platform::fs::permissions::mode(&dst_hidden) {
            assert_eq!(
                mode & 0o777,
                0o644,
                "regular writable mode must be preserved"
            );
        }

        // Exact nanosecond mtime check.
        let dst_mtime = std::fs::metadata(&dst_exe)
            .expect("meta")
            .modified()
            .expect("mtime")
            .duration_since(UNIX_EPOCH)
            .expect("since epoch");
        assert_eq!(dst_mtime.as_secs(), 1_700_000_123);
        assert_eq!(dst_mtime.subsec_nanos(), 456_789_000);

        // Mutating dst must NOT mutate sealed src (never hardlinked).
        std::fs::write(&dst_hidden, b"mutated").expect("mutate dst");
        assert_eq!(std::fs::read(&hidden).expect("read src"), b"digest-bytes");

        // Second materialize with skip_existing leaves mutated dst alone.
        let second = materialize_tree_reflink_or_copy(
            &src,
            &dst,
            MaterializeOptions {
                skip_existing: true,
            },
        )
        .expect("second materialize");
        assert_eq!(second.files_materialized, 0);
        assert_eq!(second.files_skipped, 2);
        assert_eq!(std::fs::read(&dst_hidden).expect("read dst"), b"mutated");
    }

    #[test]
    fn volume_reflink_state_ignores_nocow_and_transient_but_latches_on_unsupported_and_exdev() {
        let state = VolumeReflinkState::new();
        assert!(state.should_attempt());

        state.record_outcome(&ReflinkOutcome::NocowMismatch);
        assert!(
            state.should_attempt(),
            "single FS_NOCOW_FL EINVAL must NOT disable reflinks for the rest of the walk"
        );
        assert_eq!(state.nocow_fallbacks(), 1);

        state.record_outcome(&ReflinkOutcome::TransientError(io::Error::new(
            io::ErrorKind::Interrupted,
            "EINTR",
        )));
        assert!(
            state.should_attempt(),
            "transient error must NOT disable reflinks"
        );
        assert_eq!(state.transient_fallbacks(), 1);

        state.record_outcome(&ReflinkOutcome::UnsupportedFilesystem);
        assert!(
            !state.should_attempt(),
            "EOPNOTSUPP must disable further reflink attempts"
        );

        let exdev_state = VolumeReflinkState::new();
        exdev_state.record_outcome(&ReflinkOutcome::CrossFilesystem);
        assert!(
            !exdev_state.should_attempt(),
            "EXDEV must disable further reflink attempts"
        );
    }

    #[test]
    fn single_nocow_file_falls_back_without_poisoning_sibling_reflinks() {
        let root = kernal_api::fs::TemporaryDirectory::new().expect("tempdir");
        let src = root.path().join("src");
        let dst = root.path().join("dst");
        std::fs::create_dir_all(&src).unwrap();
        std::fs::write(src.join("nocow.db"), b"nocow-bytes").unwrap();
        std::fs::write(src.join("cow-a.rlib"), b"cow-a").unwrap();
        std::fs::write(src.join("cow-b.rlib"), b"cow-b").unwrap();

        let state = VolumeReflinkState::new();
        let report = materialize_tree_with_hooks(
            &src,
            &dst,
            MaterializeCollisionPolicy::ReplaceExisting,
            &state,
            |src_file, staged_dst| {
                if src_file.file_name().is_some_and(|n| n == "nocow.db") {
                    // Simulate kernel creating a 0-byte dest before returning EINVAL.
                    let _ = std::fs::write(staged_dst, b"");
                    ReflinkOutcome::NocowMismatch
                } else {
                    std::fs::copy(src_file, staged_dst).unwrap();
                    ReflinkOutcome::Cloned
                }
            },
            |s, d| std::fs::copy(s, d).map(|_| ()),
        )
        .expect("materialize");

        assert!(
            state.should_attempt(),
            "reflink state must remain enabled after a single NOCOW EINVAL"
        );
        assert_eq!(state.nocow_fallbacks(), 1);
        assert_eq!(report.files_reflinked, 2);
        assert_eq!(report.files_copied, 1);
        assert_eq!(std::fs::read(dst.join("nocow.db")).unwrap(), b"nocow-bytes");
        assert_eq!(std::fs::read(dst.join("cow-a.rlib")).unwrap(), b"cow-a");
        assert_eq!(std::fs::read(dst.join("cow-b.rlib")).unwrap(), b"cow-b");
    }

    #[test]
    fn failed_copy_never_leaves_partial_destination_that_poisons_skip_existing() {
        let root = kernal_api::fs::TemporaryDirectory::new().expect("tempdir");
        let src = root.path().join("src");
        let dst = root.path().join("dst");
        std::fs::create_dir_all(&src).unwrap();
        std::fs::write(src.join("artifact.rlib"), b"full-valid-payload").unwrap();

        let state = VolumeReflinkState::disabled();
        let err = materialize_tree_with_hooks(
            &src,
            &dst,
            MaterializeCollisionPolicy::SkipExisting,
            &state,
            |_, _| ReflinkOutcome::UnsupportedFilesystem,
            |_s, staged_dst| {
                // Simulate a truncated write followed by ENOSPC.
                std::fs::write(staged_dst, b"trunc")?;
                Err(io::Error::other("simulated ENOSPC mid-copy"))
            },
        )
        .expect_err("simulated copy error must fail");
        assert!(err.to_string().contains("ENOSPC"));
        assert!(
            !dst.join("artifact.rlib").exists(),
            "failed copy must NOT leave a truncated target file"
        );
        // Zero leftover temp files in dst.
        let leftovers: Vec<_> = std::fs::read_dir(&dst)
            .unwrap()
            .filter_map(Result::ok)
            .collect();
        assert!(
            leftovers.is_empty(),
            "leftover staging files: {leftovers:?}"
        );

        // Subsequent additive hydrate with skip_existing=true must succeed cleanly!
        let report = materialize_tree_reflink_or_copy(
            &src,
            &dst,
            MaterializeOptions {
                skip_existing: true,
            },
        )
        .expect("retry hydrate");
        assert_eq!(report.files_materialized, 1);
        assert_eq!(report.files_skipped, 0);
        assert_eq!(
            std::fs::read(dst.join("artifact.rlib")).unwrap(),
            b"full-valid-payload"
        );
    }

    #[test]
    fn symlinks_escaping_source_are_rejected_and_intra_tree_symlinks_are_preserved() {
        let root = kernal_api::fs::TemporaryDirectory::new().expect("tempdir");
        let outside = root.path().join("secret.txt");
        std::fs::write(&outside, b"secret").unwrap();

        // Escaping symlink must be rejected without dereferencing.
        let bad_src = root.path().join("bad-src");
        let bad_dst = root.path().join("bad-dst");
        std::fs::create_dir_all(&bad_src).unwrap();
        if soldr_platform::fs::links::create(
            &outside.to_string_lossy(),
            &bad_src.join("escape"),
            false,
        )
        .is_err()
        {
            return; // host cannot create symlinks (unprivileged Windows)
        }
        let err = materialize_tree_reflink_or_copy(
            &bad_src,
            &bad_dst,
            MaterializeOptions {
                skip_existing: false,
            },
        )
        .expect_err("escaping symlink must be rejected");
        assert_eq!(err.kind(), io::ErrorKind::InvalidInput);
        assert!(!bad_dst.join("escape").exists());

        // Safe intra-tree relative symlink is recreated as a symlink.
        let good_src = root.path().join("good-src");
        let good_dst = root.path().join("good-dst");
        std::fs::create_dir_all(good_src.join("sub")).unwrap();
        std::fs::write(good_src.join("real.txt"), b"hello").unwrap();
        soldr_platform::fs::links::create("../real.txt", &good_src.join("sub/link.txt"), false)
            .unwrap();
        let report = materialize_tree_reflink_or_copy(
            &good_src,
            &good_dst,
            MaterializeOptions {
                skip_existing: false,
            },
        )
        .expect("safe relative symlink should materialize");
        assert_eq!(report.files_materialized, 2);
        let dst_link = good_dst.join("sub/link.txt");
        assert!(
            std::fs::symlink_metadata(&dst_link)
                .unwrap()
                .file_type()
                .is_symlink(),
            "intra-tree symlink must remain a symlink"
        );
        assert_eq!(
            std::fs::read_link(&dst_link).unwrap(),
            Path::new("../real.txt")
        );
    }

    // soldr#4991 (same defect class as soldr#2760): DirectoryWalk::new defaults
    // to SharedPool (1s busy timeout returning ResourceBusy). Combining the
    // default pool with `.flatten()` silently returns 0 bytes under CI load.
    #[test]
    fn every_directory_walk_in_reflink_tree_avoids_shared_pool_and_flatten() {
        let full_src = include_str!("reflink_tree.rs");
        let prod_code: String = full_src
            .split("#[cfg(test)]")
            .next()
            .expect("production source before #[cfg(test)]")
            .lines()
            .filter(|line| !line.trim_start().starts_with("//"))
            .collect::<Vec<_>>()
            .join("\n");
        let walkers = prod_code.matches("DirectoryWalk::new").count();
        let explicit_parallelism = prod_code
            .matches(".parallelism(kernal_api::fs::DirectoryWalkParallelism::")
            .count();
        assert!(
            walkers > 0,
            "expected at least one DirectoryWalk in reflink_tree.rs"
        );
        assert_eq!(
            walkers, explicit_parallelism,
            "every DirectoryWalk in reflink_tree.rs must select explicit parallelism \
             (found {walkers} walkers, {explicit_parallelism} explicit parallelism calls)"
        );
        let compact: String = prod_code.chars().filter(|c| !c.is_whitespace()).collect();
        assert!(
            !compact.contains(".walk().flatten()"),
            "reflink_tree.rs must not silence DirectoryWalk errors with .walk().flatten()"
        );
    }

    #[test]
    fn dir_regular_bytes_counts_regular_and_hidden_files() {
        let root = kernal_api::fs::TemporaryDirectory::new().expect("tempdir");
        let nested = root.path().join(".staged-v2/nested");
        std::fs::create_dir_all(&nested).expect("mkdir");
        std::fs::write(nested.join(".cowhash-abcd"), b"12345").expect("write hidden");
        std::fs::write(root.path().join("output-0"), vec![0u8; 100]).expect("write file");
        assert_eq!(dir_regular_bytes(root.path()), 105);
        assert_eq!(dir_regular_bytes(&root.path().join("missing")), 0);
    }
}
