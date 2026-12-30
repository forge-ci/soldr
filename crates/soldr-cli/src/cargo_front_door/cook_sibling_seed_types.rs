//! Strong types, lock guards, reflink error classification, path-leak matchers,
//! and boundary-safe target rewriters for sibling worktree seeding
//! (`forge-ci/soldr#5830`, `ST-11`, `ST-12`, `ADV3-02`, `ADV3-08`, `ADV3-09`,
//! `ADV3-10`, `ADV3-11`, `ADV3-15`, `ADV3-16`, `ADV3-17`).

use std::collections::BTreeMap;
use std::ffi::OsStr;
use std::fmt;
use std::fs;
use std::io;
use std::path::{Component, Path, PathBuf};
use std::sync::atomic::{AtomicU64, AtomicU8, Ordering};
use std::time::{Duration, SystemTime};

use soldr_core::cargo_args::CargoProfile;

use crate::core::SoldrError;

pub(crate) const SEED_STAMP_FILE_NAME: &str = ".soldr-sibling-seed.stamp";
static TMP_SEQ: AtomicU64 = AtomicU64::new(0);

#[path = "cook_sibling_seed_scan.rs"]
mod scan;
pub(crate) use scan::*;

#[expect(
    clippy::wildcard_enum_match_arm,
    reason = "path component normalization"
)]
pub(crate) fn lexically_normalize_path(path: &Path) -> PathBuf {
    let mut out = PathBuf::new();
    for component in path.components() {
        match component {
            Component::CurDir => {}
            Component::ParentDir => {
                out.pop();
            }
            other => out.push(other.as_os_str()),
        }
    }
    out
}

pub(crate) fn normalize_path(path: &Path) -> PathBuf {
    fs::canonicalize(path).unwrap_or_else(|_| lexically_normalize_path(path))
}

/// Strong newtype for Cargo's target profile **directory** name under
/// `target/[<triple>/]<profile_dir>` (`"debug"`, `"release"`, or custom).
///
/// Constructible ONLY via [`Self::from_cargo_profile`], [`Self::from_profile_str`],
/// [`Self::debug`], or [`Self::release`], so passing a raw Cargo profile name
/// like `"dev"` where a target directory name is required is a **compile error**
/// (`ADV3-17`).
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct ProfileDirName(String);

impl ProfileDirName {
    /// Map a parsed [`CargoProfile`] to its Cargo target directory name:
    /// `dev`/`test` -> `"debug"`, `release`/`bench` -> `"release"`, custom -> verbatim.
    pub fn from_cargo_profile(profile: &CargoProfile) -> Self {
        Self(profile.target_dir_name().to_owned())
    }

    /// Map a raw Cargo profile name or target directory name (e.g. `"dev"`,
    /// `"test"`, `"bench"`, `"release"`, `"debug"`, `"ci"`) into its canonical
    /// target directory name.
    pub fn from_profile_str(raw: &str) -> Self {
        match CargoProfile::parse(raw.trim()) {
            Some(profile) => Self::from_cargo_profile(&profile),
            None => Self::debug(),
        }
    }

    pub fn debug() -> Self {
        Self("debug".to_owned())
    }

    pub fn release() -> Self {
        Self("release".to_owned())
    }

    pub fn as_str(&self) -> &str {
        &self.0
    }
}

impl fmt::Display for ProfileDirName {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0)
    }
}

impl AsRef<Path> for ProfileDirName {
    fn as_ref(&self) -> &Path {
        Path::new(&self.0)
    }
}

impl AsRef<OsStr> for ProfileDirName {
    fn as_ref(&self) -> &OsStr {
        OsStr::new(&self.0)
    }
}

impl PartialEq<&str> for ProfileDirName {
    fn eq(&self, other: &&str) -> bool {
        self.0 == *other
    }
}

/// Both raw (pre-symlink) and canonical spellings of a filesystem root so
/// path-leak scans and rewrites cover symlinked worktrees and target dirs
/// (`ADV3-08`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct PathAliases {
    pub(crate) raw: PathBuf,
    pub(crate) canonical: PathBuf,
}

impl PathAliases {
    pub(crate) fn from_path(path: &Path) -> Self {
        let raw = lexically_normalize_path(path);
        let canonical = normalize_path(path);
        Self { raw, canonical }
    }

    pub(crate) fn unique_strings(&self) -> Vec<String> {
        let canon = self.canonical.to_string_lossy().into_owned();
        let raw = self.raw.to_string_lossy().into_owned();
        let mut out = Vec::new();
        if !canon.is_empty() {
            out.push(canon);
        }
        if !raw.is_empty() && !out.iter().any(|existing| existing == &raw) {
            out.push(raw);
        }
        out
    }
}

/// Strong path-role newtype for a sibling worktree root (`ST-11`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct WorktreeRoot(PathBuf);

impl WorktreeRoot {
    pub fn new(path: impl Into<PathBuf>) -> Self {
        Self(path.into())
    }

    pub fn from_normalized(path: &crate::core::NormalizedPath) -> Self {
        Self(path.as_path().to_path_buf())
    }

    pub fn as_path(&self) -> &Path {
        &self.0
    }

    pub(crate) fn aliases(&self) -> PathAliases {
        PathAliases::from_path(&self.0)
    }
}

/// Strong path-role newtype for a sibling donor `target/` directory (`ST-11`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SiblingTargetDir(PathBuf);

impl SiblingTargetDir {
    pub fn new(path: impl Into<PathBuf>) -> Self {
        Self(path.into())
    }

    pub fn from_normalized(path: &crate::core::NormalizedPath) -> Self {
        Self(path.as_path().to_path_buf())
    }

    pub fn as_path(&self) -> &Path {
        &self.0
    }

    pub(crate) fn aliases(&self) -> PathAliases {
        PathAliases::from_path(&self.0)
    }
}

/// Strong path-role newtype for a destination `target/` directory (`ST-11`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DestTargetDir(PathBuf);

impl DestTargetDir {
    pub fn new(path: impl Into<PathBuf>) -> Self {
        Self(path.into())
    }

    pub fn from_normalized(path: &crate::core::NormalizedPath) -> Self {
        Self(path.as_path().to_path_buf())
    }

    pub fn as_path(&self) -> &Path {
        &self.0
    }

    pub(crate) fn normalized(&self) -> PathBuf {
        normalize_path(&self.0)
    }
}

/// Strong path-role newtype for a `CARGO_HOME` directory (`ST-11`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CargoHomeDir(PathBuf);

impl CargoHomeDir {
    pub fn new(path: impl Into<PathBuf>) -> Self {
        Self(path.into())
    }

    pub fn from_normalized(path: &crate::core::NormalizedPath) -> Self {
        Self(path.as_path().to_path_buf())
    }

    pub fn as_path(&self) -> &Path {
        &self.0
    }

    pub(crate) fn normalized(&self) -> PathBuf {
        normalize_path(&self.0)
    }
}

/// Outcome of committing a staged unit into `dst_profile` (`ADV3-03`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum UnitCommitResult {
    Committed,
    AlreadyExists,
}

/// Unforgeable witness token proving exclusive ownership of
/// `<dst_profile>/.soldr-sibling-seed.lock` (`ST-12`, `ADV3-19`).
///
/// Cleanup of stale staging directories, `.soldr-sibling-seed.stamp` I/O, and
/// unit commits all require `&SeedProfileLockGuard` so calling them unlocked is
/// a **compile error**.
#[must_use = "profile seed lock must be held while staging, stamping, or committing"]
pub struct SeedProfileLockGuard {
    _lock: fs::File,
    dst_profile: PathBuf,
}

impl SeedProfileLockGuard {
    /// Acquire the exclusive per-profile seed lock on `dst_profile`.
    pub fn acquire(dst_profile: &Path) -> Result<Self, SoldrError> {
        ensure_real_dir_or_create(dst_profile)?;
        let lock_path = dst_profile.join(".soldr-sibling-seed.lock");
        reject_symlink_entry(&lock_path)?;
        let file = fs::OpenOptions::new()
            .create(true)
            .read(true)
            .write(true)
            .truncate(false)
            .open(&lock_path)?;
        crate::platform::wait::lock_exclusive_for(&file, Duration::from_secs(120))
            .map_err(|err| SoldrError::Other(format!("lock {}: {err}", lock_path.display())))?;
        Ok(Self {
            _lock: file,
            dst_profile: dst_profile.to_path_buf(),
        })
    }

    pub fn dst_profile(&self) -> &Path {
        &self.dst_profile
    }

    /// Clean up stale `.soldr-seed-stage-*` directories safely under the lock (`ST-12`).
    pub fn cleanup_stale_staging_dirs(&self) {
        let Ok(entries) = fs::read_dir(&self.dst_profile) else {
            return;
        };
        for entry in entries.flatten() {
            let name = entry.file_name();
            if !name.to_string_lossy().starts_with(".soldr-seed-stage-") {
                continue;
            }
            let path = entry.path();
            let Ok(meta) = fs::symlink_metadata(&path) else {
                continue;
            };
            if meta.file_type().is_dir() && !meta.file_type().is_symlink() {
                let _ = crate::cache_lib::artifact_lease::remove_dir_all_exclusive(&path);
            }
        }
    }

    /// Create a fresh staging root inside the locked destination profile directory.
    pub(crate) fn create_staging_root(&self) -> io::Result<kernal_api::fs::TemporaryDirectory> {
        kernal_api::fs::TemporaryDirectory::in_directory(&self.dst_profile, ".soldr-seed-stage-")
    }

    /// Read `.soldr-sibling-seed.stamp` while holding the exclusive profile lock (`ADV3-19`).
    pub(crate) fn read_seed_stamp(&self) -> Option<String> {
        let stamp_path = self.dst_profile.join(SEED_STAMP_FILE_NAME);
        let meta = fs::symlink_metadata(&stamp_path).ok()?;
        if !meta.file_type().is_file() {
            return None;
        }
        fs::read_to_string(&stamp_path).ok()
    }

    /// Atomically write `.soldr-sibling-seed.stamp` via unique temp file + rename
    /// while holding the exclusive profile lock (`ADV3-19`).
    pub(crate) fn write_seed_stamp_atomic(&self, content: &str) -> io::Result<()> {
        let stamp_path = self.dst_profile.join(SEED_STAMP_FILE_NAME);
        remove_dangling_or_reject_symlink(&stamp_path)?;
        let seq = TMP_SEQ.fetch_add(1, Ordering::Relaxed);
        let tmp_path = self.dst_profile.join(format!(
            ".soldr-sibling-seed.stamp.{}.{seq}.tmp",
            std::process::id()
        ));
        let write_res = fs::write(&tmp_path, content.as_bytes());
        if let Err(err) = write_res {
            let _ = fs::remove_file(&tmp_path);
            return Err(err);
        }
        if let Err(err) = fs::rename(&tmp_path, &stamp_path) {
            let _ = fs::remove_file(&tmp_path);
            return Err(err);
        }
        Ok(())
    }

    /// Commit staged unit files (`out/`/`deps/`/`build/`/`run/`) first and the
    /// fingerprint directory LAST, refusing symlink escapes and never clobbering
    /// already-existing destination files (`ADV3-03`, `ADV3-10`, `ST-12`).
    pub(crate) fn commit_unit_moves<P: AsRef<Path>>(
        &self,
        staged_moves: &BTreeMap<P, P>,
        staged_fp: Option<(&Path, &Path)>,
    ) -> Result<UnitCommitResult, SoldrError> {
        // Pre-validate every destination path inside dst_profile before moving anything.
        for dst in staged_moves.values() {
            ensure_safe_dest_path(&self.dst_profile, dst.as_ref())?;
        }
        if let Some((_, dst_fp)) = staged_fp {
            ensure_safe_dest_path(&self.dst_profile, dst_fp)?;
            if let Ok(meta) = fs::symlink_metadata(dst_fp) {
                if meta.file_type().is_dir() && !meta.file_type().is_symlink() {
                    return Ok(UnitCommitResult::AlreadyExists);
                }
            }
        }

        // Move non-fingerprint outputs first without clobbering existing files.
        for (src, dst) in staged_moves {
            let src = src.as_ref();
            let dst = dst.as_ref();
            if let Some(parent) = dst.parent() {
                ensure_safe_dest_ancestors(&self.dst_profile, parent)?;
                fs::create_dir_all(parent)?;
            }
            if let Ok(meta) = fs::symlink_metadata(dst) {
                if meta.file_type().is_symlink() {
                    let _ = fs::remove_file(dst);
                } else {
                    // Existing real file/dir created concurrently by Cargo — do NOT clobber.
                    continue;
                }
            }
            fs::rename(src, dst)?;
        }

        // Commit fingerprint directory LAST; ENOTEMPTY/EEXIST means a concurrent Cargo
        // build already created this unit's fingerprint, which is non-fatal (ADV3-03).
        if let Some((src_fp, dst_fp)) = staged_fp {
            if let Some(parent) = dst_fp.parent() {
                ensure_safe_dest_ancestors(&self.dst_profile, parent)?;
                fs::create_dir_all(parent)?;
            }
            if let Ok(meta) = fs::symlink_metadata(dst_fp) {
                if meta.file_type().is_symlink() {
                    let _ = fs::remove_file(dst_fp);
                } else if meta.file_type().is_dir() {
                    return Ok(UnitCommitResult::AlreadyExists);
                }
            }
            match fs::rename(src_fp, dst_fp) {
                Ok(()) => {}
                Err(err) if is_dir_already_exists_err(&err) => {
                    return Ok(UnitCommitResult::AlreadyExists);
                }
                Err(err) => return Err(err.into()),
            }
        }
        Ok(UnitCommitResult::Committed)
    }
}

fn is_dir_already_exists_err(err: &io::Error) -> bool {
    crate::platform::fs::contention::is_dir_already_exists_error(err)
}

/// Ensure `dir` exists as a real directory (not a symlink).
pub(crate) fn ensure_real_dir_or_create(dir: &Path) -> io::Result<()> {
    match fs::symlink_metadata(dir) {
        Ok(meta) => {
            if meta.file_type().is_symlink() {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidInput,
                    format!("refusing symlink directory {}", dir.display()),
                ));
            }
            if !meta.file_type().is_dir() {
                return Err(io::Error::new(
                    io::ErrorKind::AlreadyExists,
                    format!("expected directory at {}", dir.display()),
                ));
            }
            Ok(())
        }
        Err(err) if err.kind() == io::ErrorKind::NotFound => fs::create_dir_all(dir),
        Err(err) => Err(err),
    }
}

fn reject_symlink_entry(path: &Path) -> io::Result<()> {
    match fs::symlink_metadata(path) {
        Ok(meta) if meta.file_type().is_symlink() => Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            format!("refusing symlink at {}", path.display()),
        )),
        Ok(_) => Ok(()),
        Err(err) if err.kind() == io::ErrorKind::NotFound => Ok(()),
        Err(err) => Err(err),
    }
}

/// Remove a symlink at `path` (including dangling symlinks!) so subsequent
/// writes can NEVER follow a symlink outside `dest_root` (`ADV3-10`).
pub(crate) fn remove_dangling_or_reject_symlink(path: &Path) -> io::Result<()> {
    match fs::symlink_metadata(path) {
        Ok(meta) if meta.file_type().is_symlink() => fs::remove_file(path),
        Ok(_) => Ok(()),
        Err(err) if err.kind() == io::ErrorKind::NotFound => Ok(()),
        Err(err) => Err(err),
    }
}

/// Verify no existing directory component strictly inside `dest_root` up to
/// `target_dir` is a symlink (`ADV3-10`).
pub(crate) fn ensure_safe_dest_ancestors(dest_root: &Path, target_dir: &Path) -> io::Result<()> {
    let Ok(rel) = target_dir.strip_prefix(dest_root) else {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            format!(
                "destination {} escapes root {}",
                target_dir.display(),
                dest_root.display()
            ),
        ));
    };
    let mut cur = dest_root.to_path_buf();
    for component in rel.components() {
        match component {
            Component::Normal(part) => {
                cur.push(part);
                match fs::symlink_metadata(&cur) {
                    Ok(meta) if meta.file_type().is_symlink() => {
                        return Err(io::Error::new(
                            io::ErrorKind::InvalidInput,
                            format!(
                                "refusing to traverse symlink ancestor {} inside {}",
                                cur.display(),
                                dest_root.display()
                            ),
                        ));
                    }
                    Ok(meta) if !meta.file_type().is_dir() => {
                        return Err(io::Error::new(
                            io::ErrorKind::AlreadyExists,
                            format!("expected directory ancestor at {}", cur.display()),
                        ));
                    }
                    Ok(_) => {}
                    Err(err) if err.kind() == io::ErrorKind::NotFound => break,
                    Err(err) => return Err(err),
                }
            }
            Component::CurDir => {}
            Component::ParentDir | Component::RootDir | Component::Prefix(_) => {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidInput,
                    format!("unsafe destination path {}", target_dir.display()),
                ));
            }
        }
    }
    Ok(())
}

/// Validate `dst` stays inside `dest_root` with no symlink ancestors (`ADV3-10`).
pub(crate) fn ensure_safe_dest_path(dest_root: &Path, dst: &Path) -> io::Result<()> {
    if let Some(parent) = dst.parent() {
        ensure_safe_dest_ancestors(dest_root, parent)?;
    }
    Ok(())
}

/// Classified reflink error taxonomy (`ST-02`, `ADV3-15`, `ADV3-16`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum ReflinkErrorKind {
    SourceVanished,
    /// Permanent volume/cross-filesystem incompatibility (`EOPNOTSUPP`/`EXDEV`/`ENOSYS`).
    /// ONLY this variant disables reflinks for the rest of the walk.
    UnsupportedOnVolume,
    /// Per-file ineligibility (e.g. btrfs `FS_NOCOW_FL` `+C` returning `EINVAL`).
    /// Fall back to copy for THIS file only; keep reflinks enabled for other files!
    IneligibleFile,
    /// Transient I/O error (`EMFILE`, `EINTR`, `EEXIST`, `ENOSPC`, etc.).
    /// Fall back to copy for this file without poisoning the volume latch.
    Transient,
}

pub(crate) fn classify_reflink_error(err: &io::Error) -> ReflinkErrorKind {
    if err.kind() == io::ErrorKind::NotFound {
        return ReflinkErrorKind::SourceVanished;
    }
    if matches!(
        err.kind(),
        io::ErrorKind::Unsupported | io::ErrorKind::CrossesDevices
    ) {
        return ReflinkErrorKind::UnsupportedOnVolume;
    }
    if err.kind() == io::ErrorKind::InvalidInput {
        return ReflinkErrorKind::IneligibleFile;
    }
    if let Some(raw) = err
        .raw_os_error()
        .and_then(crate::platform::fs::contention::classify_reflink_raw_os_error)
    {
        return match raw {
            crate::platform::fs::contention::ReflinkRawError::UnsupportedFilesystem
            | crate::platform::fs::contention::ReflinkRawError::CrossFilesystem => {
                ReflinkErrorKind::UnsupportedOnVolume
            }
            crate::platform::fs::contention::ReflinkRawError::NocowMismatch => {
                ReflinkErrorKind::IneligibleFile
            }
        };
    }
    ReflinkErrorKind::Transient
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum ReflinkAttempt {
    Cloned,
    SourceVanished,
    FallbackCopy,
}

/// Classified volume-level reflink latch replacing bare `AtomicBool` (`ST-02`,
/// `ADV3-15`, `ADV3-16`).
///
/// Only transitions to `Unsupported` on [`ReflinkErrorKind::UnsupportedOnVolume`]
/// (`EOPNOTSUPP`/`EXDEV`), never on per-file `EINVAL` (btrfs `+C` NOCOW) or
/// transient errors. Also always unlinks any partial destination on failure.
pub(crate) struct VolumeReflinkLatch {
    state: AtomicU8,
}

const LATCH_UNKNOWN: u8 = 0;
const LATCH_SUPPORTED: u8 = 1;
const LATCH_UNSUPPORTED: u8 = 2;

impl Default for VolumeReflinkLatch {
    fn default() -> Self {
        Self::new()
    }
}

impl VolumeReflinkLatch {
    pub(crate) const fn new() -> Self {
        Self {
            state: AtomicU8::new(LATCH_UNKNOWN),
        }
    }

    pub(crate) fn may_try_reflink(&self) -> bool {
        self.state.load(Ordering::Relaxed) != LATCH_UNSUPPORTED
    }

    pub(crate) fn record_error(&self, err: &io::Error) -> ReflinkErrorKind {
        let kind = classify_reflink_error(err);
        if kind == ReflinkErrorKind::UnsupportedOnVolume {
            self.state.store(LATCH_UNSUPPORTED, Ordering::Relaxed);
        }
        kind
    }

    /// Perform a single pre-parallelism probe between `src_sample_file` and
    /// `staging_root` so ext4/tmpfs latches `Unsupported` ONCE before Rayon
    /// threads start (`ADV3-15`).
    pub(crate) fn probe_once(&self, src_sample_file: Option<&Path>, staging_root: &Path) {
        if self.state.load(Ordering::Relaxed) != LATCH_UNKNOWN {
            return;
        }
        let Some(src) = src_sample_file else {
            return;
        };
        let seq = TMP_SEQ.fetch_add(1, Ordering::Relaxed);
        let probe_dst = staging_root.join(format!(".reflink-probe-{}-{seq}", std::process::id()));
        match soldr_platform::fs::reflink::reflink_file(src, &probe_dst) {
            Ok(()) => {
                self.state.store(LATCH_SUPPORTED, Ordering::Relaxed);
            }
            Err(err) => {
                let _ = self.record_error(&err);
            }
        }
        let _ = fs::remove_file(&probe_dst);
    }

    pub(crate) fn try_reflink(&self, src: &Path, dst: &Path) -> ReflinkAttempt {
        if !self.may_try_reflink() {
            return ReflinkAttempt::FallbackCopy;
        }
        match soldr_platform::fs::reflink::reflink_file(src, dst) {
            Ok(()) => {
                self.state.store(LATCH_SUPPORTED, Ordering::Relaxed);
                ReflinkAttempt::Cloned
            }
            Err(err) => {
                let _ = fs::remove_file(dst);
                match self.record_error(&err) {
                    ReflinkErrorKind::SourceVanished => ReflinkAttempt::SourceVanished,
                    ReflinkErrorKind::UnsupportedOnVolume
                    | ReflinkErrorKind::IneligibleFile
                    | ReflinkErrorKind::Transient => ReflinkAttempt::FallbackCopy,
                }
            }
        }
    }
}

/// File snapshot identity `(ino, size, mtime)` used to detect concurrent
/// live-sibling modification during transfer (`ADV3-01`, `ADV3-02`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct FileSnapshotId {
    pub(crate) len: u64,
    pub(crate) mtime: Option<SystemTime>,
    pub(crate) ino: Option<u64>,
    pub(crate) dev: Option<u64>,
}

impl FileSnapshotId {
    pub(crate) fn capture(path: &Path) -> io::Result<Self> {
        let meta = fs::symlink_metadata(path)?;
        if !meta.file_type().is_file() {
            return Err(io::Error::new(
                io::ErrorKind::InvalidInput,
                format!("not a regular file: {}", path.display()),
            ));
        }
        let mtime = meta.modified().ok();
        let (ino, dev) = crate::platform::fs::identity::hardlink_identity(&meta)
            .map(|id| (Some(id.index), Some(id.dev)))
            .unwrap_or((None, None));
        Ok(Self {
            len: meta.len(),
            mtime,
            ino,
            dev,
        })
    }
}
