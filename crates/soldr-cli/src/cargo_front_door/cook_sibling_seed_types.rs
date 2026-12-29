//! Strong types, lock guards, reflink error classification, path-leak matchers,
//! and boundary-safe target rewriters for sibling worktree seeding
//! (`forge-ci/soldr#5830`, `ST-11`, `ST-12`, `ADV3-02`, `ADV3-08`, `ADV3-09`,
//! `ADV3-10`, `ADV3-11`, `ADV3-15`, `ADV3-16`, `ADV3-17`).

use std::collections::BTreeMap;
use std::ffi::OsStr;
use std::fmt;
use std::fs;
use std::io::{self, Read};
use std::path::{Component, Path, PathBuf};
use std::sync::atomic::{AtomicU64, AtomicU8, Ordering};
use std::time::{Duration, SystemTime};

use soldr_core::cargo_args::CargoProfile;

use crate::core::SoldrError;

pub(crate) const SEED_STAMP_FILE_NAME: &str = ".soldr-sibling-seed.stamp";
const STREAM_SCAN_CHUNK_BYTES: usize = 256 * 1024;
static TMP_SEQ: AtomicU64 = AtomicU64::new(0);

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
    pub(crate) fn commit_unit_moves(
        &self,
        staged_moves: &BTreeMap<PathBuf, PathBuf>,
        staged_fp: Option<(&Path, &Path)>,
    ) -> Result<UnitCommitResult, SoldrError> {
        // Pre-validate every destination path inside dst_profile before moving anything.
        for dst in staged_moves.values() {
            ensure_safe_dest_path(&self.dst_profile, dst)?;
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
    if matches!(
        err.kind(),
        io::ErrorKind::AlreadyExists
            | io::ErrorKind::DirectoryNotEmpty
            | io::ErrorKind::IsADirectory
    ) {
        return true;
    }
    #[cfg(unix)]
    if matches!(err.raw_os_error(), Some(17 | 39 | 66 | 21)) {
        // EEXIST (17), ENOTEMPTY (39 Linux / 66 macOS), EISDIR (21)
        return true;
    }
    false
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
    if let Some(code) = err.raw_os_error() {
        #[cfg(target_os = "linux")]
        match code {
            // EOPNOTSUPP (95), EXDEV (18), ENOSYS (38)
            95 | 18 | 38 => return ReflinkErrorKind::UnsupportedOnVolume,
            // EINVAL (22) — e.g. btrfs +C NOCOW file
            22 => return ReflinkErrorKind::IneligibleFile,
            _ => {}
        }
        #[cfg(target_os = "macos")]
        match code {
            // ENOTSUP (45), EXDEV (18), ENOSYS (78)
            45 | 18 | 78 => return ReflinkErrorKind::UnsupportedOnVolume,
            // EINVAL (22)
            22 => return ReflinkErrorKind::IneligibleFile,
            _ => {}
        }
        #[cfg(windows)]
        match code {
            // ERROR_NOT_SUPPORTED (50), ERROR_INVALID_FUNCTION (1), ERROR_NOT_SAME_DEVICE (17)
            1 | 17 | 50 => return ReflinkErrorKind::UnsupportedOnVolume,
            // ERROR_INVALID_PARAMETER (87)
            87 => return ReflinkErrorKind::IneligibleFile,
            _ => {}
        }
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
        #[cfg(unix)]
        let (ino, dev) = {
            use std::os::unix::fs::MetadataExt;
            (Some(meta.ino()), Some(meta.dev()))
        };
        #[cfg(not(unix))]
        let (ino, dev) = (None, None);
        Ok(Self {
            len: meta.len(),
            mtime,
            ino,
            dev,
        })
    }
}

/// Precomputed Boyer-Moore-Horspool subslice matcher (owned needle).
#[derive(Debug, Clone)]
pub(crate) struct OwnedSubsliceFinder {
    needle: Vec<u8>,
    skip: [usize; 256],
}

impl OwnedSubsliceFinder {
    pub(crate) fn new(needle: Vec<u8>) -> Self {
        let len = needle.len();
        let mut skip = [len; 256];
        if len > 1 {
            for (idx, &byte) in needle[..len - 1].iter().enumerate() {
                skip[usize::from(byte)] = len - 1 - idx;
            }
        }
        Self { needle, skip }
    }

    pub(crate) fn needle(&self) -> &[u8] {
        &self.needle
    }

    pub(crate) fn is_empty(&self) -> bool {
        self.needle.is_empty()
    }

    pub(crate) fn find_from(&self, haystack: &[u8], start: usize) -> Option<usize> {
        let n = self.needle.len();
        if n == 0 {
            return None;
        }
        let limit = haystack.len().checked_sub(n)?;
        if start > limit {
            return None;
        }
        let last = self.needle[n - 1];
        let prefix = &self.needle[..n - 1];
        let mut i = start;
        while i <= limit {
            let b = haystack[i + n - 1];
            if b == last && &haystack[i..i + n - 1] == prefix {
                return Some(i);
            }
            i += self.skip[usize::from(b)];
        }
        None
    }

    pub(crate) fn contains_in(&self, haystack: &[u8]) -> bool {
        self.find_from(haystack, 0).is_some()
    }
}

/// Path boundary predicate preventing prefix-substring collisions such as
/// `/ws/repo/target-custom` matching `/ws/repo/target` (`ADV3-08`, `ADV3-09`).
pub(crate) fn is_path_boundary_byte(byte: u8) -> bool {
    matches!(
        byte,
        b'/' | b'\\'
            | b'"'
            | b'\''
            | b'\0'
            | b':'
            | b'\n'
            | b'\r'
            | b' '
            | b'\t'
            | b','
            | b']'
            | b'}'
            | b';'
    )
}

pub(crate) fn has_path_boundary_after(haystack: &[u8], end: usize) -> bool {
    match haystack.get(end) {
        None => true,
        Some(&b) => is_path_boundary_byte(b),
    }
}

/// Path-leak scanning policy for a staged file (`ST-11`, `ADV3-08`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum LeakScanPolicy {
    /// Binary or non-rewritable file: must NOT contain ANY sibling workspace or
    /// external sibling target path.
    ForbidAll,
    /// Plain text / `.d` / `root-output` / `output` / `stdout` / `stderr`:
    /// sibling target prefix allowed (at a real path boundary); non-target
    /// sibling workspace paths forbidden.
    AllowTargetPrefixPlain,
    /// `fingerprint/*.json`: sibling target prefix (raw or JSON-escaped) allowed
    /// at a real path boundary; non-target sibling workspace paths forbidden.
    AllowTargetPrefixJson,
}

/// Multi-alias, boundary-aware, streaming path-leak matcher (`ADV3-08`, `ADV3-11`).
///
/// Covers:
/// - Both canonical AND raw `sibling_workspace` spellings (symlinked worktrees).
/// - Both canonical AND raw `sibling_target` spellings (including external
///   `CARGO_TARGET_DIR` outside `sibling_workspace`).
/// - JSON-escaped spellings (`\\` / `\"`).
/// - Path-boundary enforcement so `/ws/repo/target-custom` NEVER falsely matches
///   `/ws/repo/target`.
/// - Constant-memory streaming file scan (`STREAM_SCAN_CHUNK_BYTES = 256 KiB`).
pub(crate) struct PathLeakMatcher {
    ws_plain: Vec<OwnedSubsliceFinder>,
    target_plain: Vec<Vec<u8>>,
    ws_json: Vec<OwnedSubsliceFinder>,
    target_json: Vec<Vec<u8>>,
    external_target_plain: Vec<OwnedSubsliceFinder>,
    max_pattern_len: usize,
}

impl PathLeakMatcher {
    pub(crate) fn new(ws_aliases: &PathAliases, target_aliases: &PathAliases) -> Self {
        let ws_strings = ws_aliases.unique_strings();
        let target_strings = target_aliases.unique_strings();

        let ws_plain: Vec<OwnedSubsliceFinder> = ws_strings
            .iter()
            .map(|s| OwnedSubsliceFinder::new(s.as_bytes().to_vec()))
            .collect();
        let target_plain: Vec<Vec<u8>> = target_strings
            .iter()
            .map(|s| s.as_bytes().to_vec())
            .collect();

        let mut ws_json = Vec::new();
        for s in &ws_strings {
            let esc = json_escape_str(s);
            if esc != *s {
                ws_json.push(OwnedSubsliceFinder::new(esc.into_bytes()));
            }
        }
        let mut target_json = Vec::new();
        for s in &target_strings {
            target_json.push(json_escape_str(s).into_bytes());
        }

        // External target spellings that do not start with any workspace spelling
        // must still be scanned in binary files (ADV3-08(2)).
        let mut external_target_plain = Vec::new();
        for tgt in &target_strings {
            let covered_by_ws = ws_strings.iter().any(|ws| {
                tgt.starts_with(ws.as_str()) && has_path_boundary_after(tgt.as_bytes(), ws.len())
            });
            if !covered_by_ws {
                external_target_plain.push(OwnedSubsliceFinder::new(tgt.as_bytes().to_vec()));
            }
        }

        let max_pattern_len = ws_plain
            .iter()
            .chain(ws_json.iter())
            .chain(external_target_plain.iter())
            .map(|f| f.needle().len())
            .chain(target_plain.iter().map(Vec::len))
            .chain(target_json.iter().map(Vec::len))
            .max()
            .unwrap_or(0);

        Self {
            ws_plain,
            target_plain,
            ws_json,
            target_json,
            external_target_plain,
            max_pattern_len,
        }
    }

    pub(crate) fn contains_leak_in_bytes(&self, haystack: &[u8], policy: LeakScanPolicy) -> bool {
        let allow_target = matches!(
            policy,
            LeakScanPolicy::AllowTargetPrefixPlain | LeakScanPolicy::AllowTargetPrefixJson
        );
        for finder in &self.ws_plain {
            if Self::finder_has_leak(finder, haystack, allow_target, &self.target_plain) {
                return true;
            }
        }
        if matches!(policy, LeakScanPolicy::ForbidAll) {
            for finder in &self.external_target_plain {
                if finder.contains_in(haystack) {
                    return true;
                }
            }
        }
        if matches!(policy, LeakScanPolicy::AllowTargetPrefixJson) {
            for finder in &self.ws_json {
                if Self::finder_has_leak(finder, haystack, true, &self.target_json) {
                    return true;
                }
            }
        }
        false
    }

    fn finder_has_leak(
        finder: &OwnedSubsliceFinder,
        haystack: &[u8],
        allow_target: bool,
        targets: &[Vec<u8>],
    ) -> bool {
        if finder.is_empty() || finder.needle().len() > haystack.len() {
            return false;
        }
        if !allow_target {
            return finder.contains_in(haystack);
        }
        let mut i = 0;
        while let Some(pos) = finder.find_from(haystack, i) {
            let matched_target_len =
                targets
                    .iter()
                    .filter(|target| !target.is_empty())
                    .find_map(|target| {
                        let end = pos + target.len();
                        (end <= haystack.len()
                            && &haystack[pos..end] == target.as_slice()
                            && has_path_boundary_after(haystack, end))
                        .then_some(target.len())
                    });
            match matched_target_len {
                Some(tlen) => i = pos + tlen,
                None => return true,
            }
        }
        false
    }

    /// Stream-scan a file for path leaks using a bounded 256 KiB buffer with
    /// exact overlap so large `.rlib`/`.so`/`.a` binaries never blow up heap RAM
    /// (`ADV3-11`, `Adv-2-04`).
    pub(crate) fn scan_file_streaming(
        &self,
        path: &Path,
        policy: LeakScanPolicy,
    ) -> io::Result<bool> {
        if self.max_pattern_len == 0 {
            return Ok(false);
        }
        let mut file = fs::File::open(path)?;
        // Margin guarantees that any match starting before `safe_end` has its full
        // target prefix + 1 boundary byte inside the current window.
        let margin = self.max_pattern_len.saturating_add(1);
        let mut buf = vec![0u8; STREAM_SCAN_CHUNK_BYTES + margin];
        let mut carry = 0usize;
        loop {
            let n = file.read(&mut buf[carry..])?;
            let valid_len = carry + n;
            if valid_len == 0 {
                return Ok(false);
            }
            let eof = n == 0;
            if eof {
                return Ok(self.contains_leak_in_bytes(&buf[..valid_len], policy));
            }
            let scan_limit = valid_len.saturating_sub(margin);
            if scan_limit > 0 {
                if self.contains_leak_in_window(&buf[..valid_len], scan_limit, policy) {
                    return Ok(true);
                }
                let keep = valid_len - scan_limit;
                buf.copy_within(scan_limit..valid_len, 0);
                carry = keep;
            } else {
                carry = valid_len;
            }
        }
    }

    /// Scan matches starting at `pos < start_limit` inside `window` (whose full
    /// length includes `margin` lookahead bytes for boundary + target prefix).
    fn contains_leak_in_window(
        &self,
        window: &[u8],
        start_limit: usize,
        policy: LeakScanPolicy,
    ) -> bool {
        let allow_target = matches!(
            policy,
            LeakScanPolicy::AllowTargetPrefixPlain | LeakScanPolicy::AllowTargetPrefixJson
        );
        for finder in &self.ws_plain {
            if Self::finder_has_leak_before(
                finder,
                window,
                start_limit,
                allow_target,
                &self.target_plain,
            ) {
                return true;
            }
        }
        if matches!(policy, LeakScanPolicy::ForbidAll) {
            for finder in &self.external_target_plain {
                if finder
                    .find_from(window, 0)
                    .is_some_and(|pos| pos < start_limit)
                {
                    return true;
                }
            }
        }
        if matches!(policy, LeakScanPolicy::AllowTargetPrefixJson) {
            for finder in &self.ws_json {
                if Self::finder_has_leak_before(
                    finder,
                    window,
                    start_limit,
                    true,
                    &self.target_json,
                ) {
                    return true;
                }
            }
        }
        false
    }

    fn finder_has_leak_before(
        finder: &OwnedSubsliceFinder,
        window: &[u8],
        start_limit: usize,
        allow_target: bool,
        targets: &[Vec<u8>],
    ) -> bool {
        if finder.is_empty() || finder.needle().len() > window.len() {
            return false;
        }
        let mut i = 0;
        while let Some(pos) = finder.find_from(window, i) {
            if pos >= start_limit {
                return false;
            }
            if !allow_target {
                return true;
            }
            let matched_target_len =
                targets
                    .iter()
                    .filter(|target| !target.is_empty())
                    .find_map(|target| {
                        let end = pos + target.len();
                        (end <= window.len()
                            && &window[pos..end] == target.as_slice()
                            && has_path_boundary_after(window, end))
                        .then_some(target.len())
                    });
            match matched_target_len {
                Some(tlen) => i = pos + tlen,
                None => return true,
            }
        }
        false
    }
}

/// Syntax of a rewritable text artifact (`ADV3-09`, `ST-11`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum RewriteSyntax {
    PlainText,
    DepInfo,
    JsonString,
}

/// Single-pass, boundary-checked target path prefix rewriter (`ADV3-09`).
///
/// Replaces canonical and raw sibling target spellings in a single left-to-right
/// scan so nested destinations (such as `target/lint-targets/<lane>` seeded from
/// `workspace_root/target`) NEVER double-rewrite, `/ws/target-custom` NEVER
/// matches `/ws/target`, and JSON strings always receive properly escaped `to`
/// paths.
#[derive(Debug, Clone)]
pub(crate) struct TargetRewrite {
    plain_froms: Vec<String>,
    plain_to: String,
    dep_froms: Vec<String>,
    dep_to: String,
    json_froms: Vec<String>,
    json_to: String,
}

impl TargetRewrite {
    pub(crate) fn new(norm_from: &str, norm_to: &str, raw_from: &str) -> Self {
        let mut plain_froms = Vec::new();
        for cand in [norm_from, raw_from] {
            if !cand.is_empty() && cand != norm_to && !plain_froms.iter().any(|p| p == cand) {
                plain_froms.push(cand.to_owned());
            }
        }
        // Longest-first avoids shorter prefix shadowing longer spelling.
        plain_froms.sort_by_key(|a| std::cmp::Reverse(a.len()));

        let dep_to = dep_info_escape_path(norm_to);
        let mut dep_froms = Vec::new();
        for cand in &plain_froms {
            let escaped = dep_info_escape_path(cand);
            if !escaped.is_empty() && escaped != dep_to && !dep_froms.iter().any(|p| p == &escaped)
            {
                dep_froms.push(escaped);
            }
            if !dep_froms.iter().any(|p| p == cand) && cand != &dep_to {
                dep_froms.push(cand.clone());
            }
        }
        dep_froms.sort_by_key(|a| std::cmp::Reverse(a.len()));

        let json_to = json_escape_str(norm_to);
        let mut json_froms = Vec::new();
        for cand in &plain_froms {
            let escaped = json_escape_str(cand);
            if !escaped.is_empty()
                && escaped != json_to
                && !json_froms.iter().any(|p| p == &escaped)
            {
                json_froms.push(escaped);
            }
            if !json_froms.iter().any(|p| p == cand) && cand != &json_to {
                json_froms.push(cand.clone());
            }
        }
        json_froms.sort_by_key(|a| std::cmp::Reverse(a.len()));

        Self {
            plain_froms,
            plain_to: norm_to.to_owned(),
            dep_froms,
            dep_to,
            json_froms,
            json_to,
        }
    }

    pub(crate) fn rewrite_text(&self, text: &str, syntax: RewriteSyntax) -> Option<String> {
        let (froms, to) = match syntax {
            RewriteSyntax::PlainText => (&self.plain_froms, self.plain_to.as_str()),
            RewriteSyntax::DepInfo => (&self.dep_froms, self.dep_to.as_str()),
            RewriteSyntax::JsonString => (&self.json_froms, self.json_to.as_str()),
        };
        single_pass_boundary_replace(text, froms, to)
    }
}

pub(crate) fn single_pass_boundary_replace(
    text: &str,
    froms: &[String],
    to: &str,
) -> Option<String> {
    if froms.is_empty() {
        return None;
    }
    let bytes = text.as_bytes();
    let mut out = String::new();
    let mut cursor = 0usize;
    let mut changed = false;

    while cursor < bytes.len() {
        let matched = froms.iter().find_map(|from| {
            let fb = from.as_bytes();
            let end = cursor + fb.len();
            if end <= bytes.len()
                && &bytes[cursor..end] == fb
                && has_path_boundary_after(bytes, end)
            {
                Some(fb.len())
            } else {
                None
            }
        });
        if let Some(match_len) = matched {
            if !changed {
                out.reserve(text.len());
                out.push_str(&text[..cursor]);
                changed = true;
            }
            out.push_str(to);
            cursor += match_len;
        } else {
            let ch_len = text[cursor..].chars().next().map_or(1, char::len_utf8);
            if changed {
                out.push_str(&text[cursor..cursor + ch_len]);
            }
            cursor += ch_len;
        }
    }
    changed.then_some(out)
}

pub(crate) fn json_escape_str(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    for ch in s.chars() {
        match ch {
            '\\' => out.push_str("\\\\"),
            '"' => out.push_str("\\\""),
            other => out.push(other),
        }
    }
    out
}

fn dep_info_escape_path(s: &str) -> String {
    s.replace(' ', "\\ ")
}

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
