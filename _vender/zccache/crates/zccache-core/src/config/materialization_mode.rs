//! `ZCCACHE_MODE`: how a cache hit is delivered to its requested path (#1683).
//!
//! - `AUTO` (default): reflink where the cache and target share a
//!   reflink-capable volume, else hardlink (only for outputs whose delivery
//!   policy allows sharing an inode), else copy.
//! - `LINK`: hardlink eligible outputs; outputs the policy forbids sharing
//!   are demoted to the independent reflink-else-copy ladder.
//! - `COPY`: always an independent, writable byte copy. Never probes.
//! - `REFLINK`: an independent, writable copy-on-write clone; falls back to
//!   `COPY` (never to `LINK`) where the volume cannot reflink.
//!
//! `COPY` and `REFLINK` deliver the same thing — an independent, writable
//! inode carrying the cache file's mtime — and differ only in the syscall.
//!
//! This module is the single owner of the variable's name and grammar; a
//! guard test rejects raw reads of `ZCCACHE_MODE` anywhere else.

use std::fmt;
use std::path::Path;
use std::str::FromStr;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::OnceLock;

/// Environment variable selecting the [`MaterializationMode`].
pub const MATERIALIZATION_MODE_ENV: &str = "ZCCACHE_MODE";

/// Explicit extent-sharing policy for the copy tier (`Adv-2-03`, `ST-05`).
///
/// Replaces bare `volume_supports_reflink: bool` so every call site states
/// explicitly whether kernel `copy_file_range` (`std::fs::copy`) is safe or
/// whether `ZCCACHE_MODE=COPY` must stream unshared bytes through userspace to
/// guarantee exclusive blocks on CoW filesystems (btrfs, XFS, APFS, ReFS).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum CopyExtentPolicy {
    /// Kernel `std::fs::copy` (`copy_file_range`) is safe: either the mode
    /// permits CoW sharing, or source and destination are proven incapable of
    /// silently CoW-cloning (e.g. ext2/3/4, tmpfs, or distinct filesystems).
    KernelCopyFileRange,
    /// Stream every byte through userspace (`read` + `write`, no
    /// `copy_file_range`) so `ZCCACHE_MODE=COPY` guarantees unshared blocks on
    /// btrfs (including across sibling subvolumes of the same filesystem), XFS,
    /// APFS, ReFS, or unknown volumes.
    UserspaceUnsharedBytes,
}

/// Zero-probe classification of a `(source, destination)` filesystem pair for
/// CoW reflink and `copy_file_range` semantics (`ADV1-01`, `Adv-2-01`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum ReflinkDomain {
    /// Source and destination reside on the same btrfs filesystem (same
    /// non-zero `f_fsid` and `BTRFS_SUPER_MAGIC`), even across distinct
    /// subvolume `st_dev`s. `FICLONE` works across subvolumes AND
    /// `copy_file_range` may silently CoW-clone.
    SameBtrfsFilesystem {
        /// True when source and destination have distinct subvolume `st_dev`s
        /// (hardlinks fail with `EXDEV`, while `FICLONE` succeeds).
        cross_subvolume: bool,
    },
    /// Same volume on a filesystem known never to support reflinks or silent
    /// `copy_file_range` CoW cloning (e.g. ext2/3/4, tmpfs, ramfs, vfat, exfat,
    /// squashfs, 9p, ecryptfs).
    KnownNonReflink,
    /// Genuinely distinct filesystems (different volumes and not sibling btrfs
    /// subvolumes). Neither `FICLONE` nor `copy_file_range` can share extents.
    DistinctFilesystems,
    /// Same volume on a filesystem that may support reflinks or whose metadata
    /// could not be queried. `COPY` must stay conservative
    /// (`UserspaceUnsharedBytes`), and reflink-capable modes may attempt a
    /// cached clone.
    SameVolumeUnknownOrCow,
}

impl ReflinkDomain {
    /// Derive the copy-tier extent policy for `ZCCACHE_MODE=COPY` from this
    /// domain classification.
    #[must_use]
    pub const fn copy_extent_policy(self) -> CopyExtentPolicy {
        match self {
            Self::KnownNonReflink | Self::DistinctFilesystems => {
                CopyExtentPolicy::KernelCopyFileRange
            }
            Self::SameBtrfsFilesystem { .. } | Self::SameVolumeUnknownOrCow => {
                CopyExtentPolicy::UserspaceUnsharedBytes
            }
        }
    }

    /// Whether a reflink-capable mode may attempt `FICLONE` / clonefile.
    #[must_use]
    pub const fn can_attempt_reflink(self) -> bool {
        match self {
            Self::KnownNonReflink | Self::DistinctFilesystems => false,
            Self::SameBtrfsFilesystem { .. } | Self::SameVolumeUnknownOrCow => true,
        }
    }

    /// Whether `hard_link(2)` can possibly succeed for this pair.
    #[must_use]
    pub const fn hardlink_possible(self) -> bool {
        match self {
            Self::SameBtrfsFilesystem {
                cross_subvolume: true,
            }
            | Self::DistinctFilesystems => false,
            Self::SameBtrfsFilesystem {
                cross_subvolume: false,
            }
            | Self::KnownNonReflink
            | Self::SameVolumeUnknownOrCow => true,
        }
    }
}

/// Classification of a failed `reflink_file` attempt (`ADV1-06`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum ReflinkErrorClass {
    /// Volume-wide or cross-device refusal (`EOPNOTSUPP`, `ENOSYS`, `EXDEV`,
    /// `ENOTTY`). Safe to negative-cache at the volume-pair level.
    VolumeUnsupported,
    /// Per-file / per-directory ineligibility (`EINVAL`, e.g. btrfs
    /// `FS_NOCOW_FL` / `chattr +C`) or transient I/O error (`ENOSPC`,
    /// `ETXTBSY`, `EEXIST`, `EACCES`). Must NOT poison mount-wide capability.
    FileIneligibleOrTransient,
}

/// Outcome of [`MaterializationMode::reflink_or_copy_file`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CopyOutcome {
    Reflinked,
    Copied(u64),
}

/// Linux `BTRFS_SUPER_MAGIC` (`0x9123_683E`).
pub const BTRFS_SUPER_MAGIC: i64 = 0x9123_683E;

const REFLINK_NEG_CACHE_LIMIT: usize = 4096;
static REFLINK_UNSUPPORTED_PAIRS: OnceLock<dashmap::DashMap<(u128, u128), ()>> = OnceLock::new();
static REFLINK_OR_COPY_CLONE_ATTEMPTS: AtomicU64 = AtomicU64::new(0);

/// Diagnostic counter of raw `reflink_file` invocations performed by
/// [`MaterializationMode::reflink_or_copy_file`], used by ext4 zero-thrash
/// regression tests across crates.
#[doc(hidden)]
#[must_use]
pub fn reflink_or_copy_clone_attempt_count() -> u64 {
    REFLINK_OR_COPY_CLONE_ATTEMPTS.load(Ordering::Relaxed)
}

/// Classify a `reflink_file` error into volume-wide refusal vs per-file /
/// transient failure so a single btrfs `+C` (`FS_NOCOW_FL`) directory returning
/// `EINVAL` never poisons the entire mount (`ADV1-06`).
#[must_use]
pub fn classify_reflink_error(error: &std::io::Error) -> ReflinkErrorClass {
    if error.kind() == std::io::ErrorKind::Unsupported {
        return ReflinkErrorClass::VolumeUnsupported;
    }
    if error.kind() == std::io::ErrorKind::InvalidInput {
        return ReflinkErrorClass::FileIneligibleOrTransient;
    }
    if let Some(code) = error.raw_os_error() {
        // EOPNOTSUPP (Linux 95, macOS 45), ENOSYS (Linux 38, macOS 78),
        // EXDEV (18 on Unix), ENOTTY (25 on Unix),
        // ERROR_NOT_SUPPORTED (50 on Windows), ERROR_INVALID_FUNCTION (1 on Windows).
        if matches!(code, 18 | 25 | 38 | 45 | 50 | 78 | 95) {
            return ReflinkErrorClass::VolumeUnsupported;
        }
        // EINVAL (22 on Unix): on btrfs this signals per-file/dir FS_NOCOW_FL
        // (+C) or incompatible flags, NOT a non-reflink filesystem.
        if code == 22 {
            return ReflinkErrorClass::FileIneligibleOrTransient;
        }
    }
    ReflinkErrorClass::FileIneligibleOrTransient
}

/// Return whether a Linux `statfs::f_type` magic number identifies a filesystem
/// that is guaranteed never to support CoW reflinks or silent `copy_file_range`
/// extent sharing.
#[must_use]
pub const fn linux_magic_never_reflinks(f_type: i64) -> bool {
    matches!(
        f_type,
        0xEF53            // EXT2 / EXT3 / EXT4
        | 0x0102_1994     // TMPFS_MAGIC
        | 0x8584_58F6     // RAMFS_MAGIC
        | 0x4D44          // MSDOS_SUPER_MAGIC (vfat/msdos)
        | 0x2011_BAB0     // EXFAT_SUPER_MAGIC
        | 0x7371_7368     // SQUASHFS_MAGIC
        | 0xF15F          // ECRYPTFS_SUPER_MAGIC
        | 0x0102_1997     // V9FS_MAGIC (9p)
        | 0x9FA0          // PROC_SUPER_MAGIC
        | 0x6265_6572     // SYSFS_MAGIC
        | 0x1CD1 // DEVPTS_SUPER_MAGIC
    )
}

/// Pure Linux filesystem-pair classifier: distinguishes sibling btrfs
/// subvolumes (different `st_dev`, identical non-zero `f_fsid` +
/// `BTRFS_SUPER_MAGIC`) from genuinely distinct filesystems and known
/// non-reflink mounts (`ADV1-01`).
#[must_use]
pub const fn classify_linux_fs_pair(
    src_dev: u128,
    dst_dev: u128,
    src_fs: Option<(i64, [i32; 2])>,
    dst_fs: Option<(i64, [i32; 2])>,
) -> ReflinkDomain {
    if src_dev == dst_dev {
        return match dst_fs {
            Some((BTRFS_SUPER_MAGIC, _)) => ReflinkDomain::SameBtrfsFilesystem {
                cross_subvolume: false,
            },
            Some((magic, _)) if linux_magic_never_reflinks(magic) => ReflinkDomain::KnownNonReflink,
            _ => ReflinkDomain::SameVolumeUnknownOrCow,
        };
    }
    if let (Some((src_magic, src_fsid)), Some((dst_magic, dst_fsid))) = (src_fs, dst_fs) {
        if src_magic == BTRFS_SUPER_MAGIC
            && dst_magic == BTRFS_SUPER_MAGIC
            && (src_fsid[0] != 0 || src_fsid[1] != 0)
            && src_fsid[0] == dst_fsid[0]
            && src_fsid[1] == dst_fsid[1]
        {
            return ReflinkDomain::SameBtrfsFilesystem {
                cross_subvolume: true,
            };
        }
    }
    ReflinkDomain::DistinctFilesystems
}

/// Query Linux `statfs(2)` `(f_type, f_fsid)` directly on an existing path
/// (following symlinks, immune to `/proc/self/mountinfo` mismatches and nested
/// btrfs subvolumes). Returns `None` on non-Linux or non-64-bit targets.
#[cfg(all(target_os = "linux", target_pointer_width = "64"))]
#[must_use]
pub fn linux_statfs_identity(path: &Path) -> Option<(i64, [i32; 2])> {
    use std::ffi::CString;
    use std::os::unix::ffi::OsStrExt;

    #[repr(C)]
    struct RawStatFs64 {
        f_type: i64,
        f_bsize: i64,
        f_blocks: u64,
        f_bfree: u64,
        f_bavail: u64,
        f_files: u64,
        f_ffree: u64,
        f_fsid: [i32; 2],
        f_namelen: i64,
        f_frsize: i64,
        f_flags: i64,
        f_spare: [i64; 4],
    }

    const _: () = assert!(std::mem::size_of::<RawStatFs64>() == 120);

    extern "C" {
        fn statfs(path: *const std::ffi::c_char, buf: *mut RawStatFs64) -> std::ffi::c_int;
    }

    let c_path = CString::new(path.as_os_str().as_bytes()).ok()?;
    let mut raw = std::mem::MaybeUninit::<RawStatFs64>::zeroed();
    // SAFETY: `c_path` is a valid NUL-terminated C string and `raw` points to
    // writable `RawStatFs64` storage matching the 64-bit Linux `struct statfs` ABI.
    let rc = unsafe { statfs(c_path.as_ptr(), raw.as_mut_ptr()) };
    if rc != 0 {
        return None;
    }
    // SAFETY: `statfs` succeeded and initialized the struct.
    let info = unsafe { raw.assume_init() };
    Some((info.f_type, info.f_fsid))
}

#[cfg(not(all(target_os = "linux", target_pointer_width = "64")))]
#[must_use]
pub fn linux_statfs_identity(_path: &Path) -> Option<(i64, [i32; 2])> {
    None
}

fn nearest_existing_ancestor(path: &Path) -> Option<&Path> {
    let mut candidate = path;
    loop {
        if candidate.exists() {
            return Some(candidate);
        }
        candidate = candidate.parent()?;
    }
}

/// Zero-probe classification of the filesystem pair for `source` -> `destination`.
#[must_use]
pub fn probe_reflink_domain(source: &Path, destination: &Path) -> ReflinkDomain {
    let Some(src_existing) = nearest_existing_ancestor(source) else {
        return ReflinkDomain::SameVolumeUnknownOrCow;
    };
    let Some(dst_existing) = nearest_existing_ancestor(destination.parent().unwrap_or(destination))
    else {
        return ReflinkDomain::SameVolumeUnknownOrCow;
    };
    let Some(src_dev) = kernal_api::platform::fs::volume_identity_u128(src_existing) else {
        return ReflinkDomain::SameVolumeUnknownOrCow;
    };
    let Some(dst_dev) = kernal_api::platform::fs::volume_identity_u128(dst_existing) else {
        return ReflinkDomain::SameVolumeUnknownOrCow;
    };
    let src_fs = linux_statfs_identity(src_existing);
    let dst_fs = linux_statfs_identity(dst_existing);
    classify_linux_fs_pair(src_dev, dst_dev, src_fs, dst_fs)
}

fn reflink_pair_key(source: &Path, destination: &Path) -> Option<(u128, u128)> {
    let src_existing = nearest_existing_ancestor(source)?;
    let dst_existing = nearest_existing_ancestor(destination.parent().unwrap_or(destination))?;
    let src_dev = kernal_api::platform::fs::volume_identity_u128(src_existing)?;
    let dst_dev = kernal_api::platform::fs::volume_identity_u128(dst_existing)?;
    Some((src_dev, dst_dev))
}

fn is_pair_reflink_unsupported(key: (u128, u128)) -> bool {
    REFLINK_UNSUPPORTED_PAIRS
        .get_or_init(dashmap::DashMap::new)
        .contains_key(&key)
}

fn record_pair_reflink_unsupported(key: (u128, u128)) {
    let cache = REFLINK_UNSUPPORTED_PAIRS.get_or_init(dashmap::DashMap::new);
    if cache.len() >= REFLINK_NEG_CACHE_LIMIT {
        cache.clear();
    }
    cache.insert(key, ());
}

/// How a cached artifact is delivered to its requested output path.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Hash)]
pub enum MaterializationMode {
    /// For rustc outputs: reflink, else copy. Never shares the cache file's
    /// inode, so a rustc outside zccache (a plain `cargo`, rust-analyzer,
    /// `ZCCACHE_DISABLE=1`) can always replace the output (#1791, #1792).
    /// Outputs of every other compiler or tool keep the full
    /// `REFLINK_OR_LINK_OR_COPY` chain under AUTO (the daemon maps it). Hosts that own the
    /// whole build environment opt into hardlinks with `REFLINK_OR_LINK_OR_COPY`
    /// or `LINK`.
    #[default]
    Auto,
    /// Reflink, else hardlink (policy permitting), else copy: the full chain
    /// (the pre-#1792 `AUTO`). The fastest, disk-sharing delivery, for hosts
    /// where every writer of the target dir goes through zccache; the
    /// published benchmarks run under it.
    ReflinkOrLinkOrCopy,
    /// Hardlink policy-eligible outputs; others take reflink-else-copy.
    Link,
    /// Always an independent byte copy.
    Copy,
    /// Independent copy-on-write clone, falling back to a copy.
    Reflink,
}

impl MaterializationMode {
    /// Every mode, in documentation order.
    pub const ALL: [Self; 5] = [
        Self::Auto,
        Self::ReflinkOrLinkOrCopy,
        Self::Link,
        Self::Copy,
        Self::Reflink,
    ];

    /// Canonical upper-case spelling, as documented and as `Display` prints.
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Auto => "AUTO",
            Self::ReflinkOrLinkOrCopy => "REFLINK_OR_LINK_OR_COPY",
            Self::Link => "LINK",
            Self::Copy => "COPY",
            Self::Reflink => "REFLINK",
        }
    }

    /// Parse one configured value. Case and surrounding whitespace are
    /// ignored. An empty (or all-whitespace) value is *unset* (`Ok(None)`),
    /// so a lower-precedence source still applies; any other unrecognised
    /// value is an error rather than a silent `AUTO`.
    pub fn parse(raw: &str) -> Result<Option<Self>, InvalidMaterializationMode> {
        let trimmed = raw.trim();
        if trimmed.is_empty() {
            return Ok(None);
        }
        Self::ALL
            .into_iter()
            .find(|mode| trimmed.eq_ignore_ascii_case(mode.as_str()))
            .map(Some)
            .ok_or_else(|| InvalidMaterializationMode {
                value: raw.to_string(),
            })
    }
}

/// Which sharing tiers a delivery may try, in the fixed order reflink ->
/// hardlink; an independent byte copy always follows.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct MaterializationTiers {
    pub reflink: bool,
    pub hardlink: bool,
}

impl MaterializationMode {
    /// Tiers for a delivery with no per-output policy restriction (the
    /// cache store, `zccache warm`, rust-plan bundles), before volume
    /// capabilities are known. AUTO and REFLINK only clone; LINK only
    /// links; REFLINK_OR_LINK_OR_COPY tries both; COPY does neither.
    #[must_use]
    pub const fn tiers_for_shareable(self) -> MaterializationTiers {
        MaterializationTiers {
            reflink: matches!(self, Self::Auto | Self::ReflinkOrLinkOrCopy | Self::Reflink),
            hardlink: matches!(self, Self::ReflinkOrLinkOrCopy | Self::Link),
        }
    }
}

impl MaterializationMode {
    /// The copy tier for this mode using conservative extent-isolation
    /// (`CopyExtentPolicy::UserspaceUnsharedBytes`). Prefer
    /// [`Self::copy_file_with_policy`] whenever the filesystem pair's reflink
    /// capability is known.
    pub fn copy_file(
        self,
        source: &std::path::Path,
        destination: &std::path::Path,
    ) -> std::io::Result<u64> {
        self.copy_file_with_policy(
            source,
            destination,
            CopyExtentPolicy::UserspaceUnsharedBytes,
        )
    }

    /// The copy tier governed by an explicit [`CopyExtentPolicy`]
    /// (`Adv-2-03`, `Adv-2-11`, `ST-05`).
    ///
    /// - When `self == Self::Copy` and `policy == CopyExtentPolicy::UserspaceUnsharedBytes`,
    ///   streams bytes through userspace (`byte_copy`, exclusive create) so
    ///   `copy_file_range` can never silently CoW-clone on btrfs (including
    ///   across sibling subvolumes), XFS, APFS, or ReFS.
    /// - Otherwise uses `std::fs::copy` (`copy_file_range` fast path) and
    ///   removes any partial destination left behind on failure (e.g. `ENOSPC`),
    ///   matching `byte_copy`'s cleanup guarantee.
    pub fn copy_file_with_policy(
        self,
        source: &std::path::Path,
        destination: &std::path::Path,
        policy: CopyExtentPolicy,
    ) -> std::io::Result<u64> {
        if self == Self::Copy && policy == CopyExtentPolicy::UserspaceUnsharedBytes {
            return byte_copy(source, destination);
        }
        kernel_copy_cleanup_on_error(source, destination)
    }

    /// Mode-aware reflink-or-copy transfer with mount/filesystem-domain
    /// classification and bounded negative caching (`Adv-2-01`, `Adv-2-03`,
    /// `Adv-2-11`).
    ///
    /// - On Linux ext4/tmpfs/non-reflink mounts or cross-filesystem pairs:
    ///   performs **0** `FICLONE` syscalls and uses
    ///   [`CopyExtentPolicy::KernelCopyFileRange`] even under `COPY`.
    /// - On btrfs (including across distinct subvolume `st_dev`s of the same
    ///   filesystem): reflinks under non-`COPY` modes, and uses
    ///   [`CopyExtentPolicy::UserspaceUnsharedBytes`] under `COPY`.
    /// - On failed `reflink_file`: unlinks any partial destination before
    ///   falling back to the copy tier, and negative-caches only volume-wide
    ///   refusals (`EOPNOTSUPP`/`EXDEV`), never per-file `EINVAL` (`+C` NOCOW).
    pub fn reflink_or_copy_file(
        self,
        source: &std::path::Path,
        destination: &std::path::Path,
    ) -> std::io::Result<CopyOutcome> {
        let domain = probe_reflink_domain(source, destination);
        let pair_key = reflink_pair_key(source, destination);
        let try_reflink = self != Self::Copy
            && domain.can_attempt_reflink()
            && !pair_key.is_some_and(is_pair_reflink_unsupported);
        if try_reflink {
            REFLINK_OR_COPY_CLONE_ATTEMPTS.fetch_add(1, Ordering::Relaxed);
            match kernal_api::platform::fs::reflink_file(source, destination) {
                Ok(()) => return Ok(CopyOutcome::Reflinked),
                Err(error) => {
                    // Remove any partial destination left by a failed reflink.
                    if std::fs::symlink_metadata(destination).is_ok() {
                        let _ = std::fs::remove_file(destination);
                    }
                    if classify_reflink_error(&error) == ReflinkErrorClass::VolumeUnsupported {
                        if let Some(key) = pair_key {
                            record_pair_reflink_unsupported(key);
                        }
                    }
                }
            }
        }
        // Clear any pre-existing file (including stale destination or leftover
        // from a failed clone) so exclusive-create `byte_copy` succeeds too.
        if std::fs::symlink_metadata(destination).is_ok() {
            let _ = std::fs::remove_file(destination);
        }
        let policy = domain.copy_extent_policy();
        let bytes = self.copy_file_with_policy(source, destination, policy)?;
        Ok(CopyOutcome::Copied(bytes))
    }
}

/// Kernel `std::fs::copy` (`copy_file_range`) with partial-destination cleanup
/// on failure (`Adv-2-11`), matching `byte_copy`'s guarantee.
fn kernel_copy_cleanup_on_error(
    source: &std::path::Path,
    destination: &std::path::Path,
) -> std::io::Result<u64> {
    let existed_before = std::fs::symlink_metadata(destination).is_ok();
    match std::fs::copy(source, destination) {
        Ok(bytes) => Ok(bytes),
        Err(error) => {
            // Only remove `destination` if this call could have created or
            // truncated it; leave an untouched pre-existing file intact when
            // `source` itself was missing or not a regular file.
            if !existed_before || std::fs::metadata(source).is_ok_and(|meta| meta.is_file()) {
                let _ = std::fs::remove_file(destination);
            }
            Err(error)
        }
    }
}

/// COPY's copy tier: every byte through userspace, no `copy_file_range`.
fn byte_copy(source: &std::path::Path, destination: &std::path::Path) -> std::io::Result<u64> {
    let mut reader = std::fs::File::open(source)?;
    let metadata = reader.metadata()?;
    let writer = std::fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(destination)?;
    // Only a file this call created is removed on failure.
    let result = fill(&mut reader, writer, &metadata, destination);
    if result.is_err() {
        let _ = std::fs::remove_file(destination);
    }
    result
}

fn fill(
    reader: &mut std::fs::File,
    mut writer: std::fs::File,
    metadata: &std::fs::Metadata,
    destination: &std::path::Path,
) -> std::io::Result<u64> {
    use std::io::{Read, Write};
    let mut buffer = vec![0_u8; 256 * 1024];
    let mut copied = 0_u64;
    loop {
        let read = reader.read(&mut buffer)?;
        if read == 0 {
            break;
        }
        writer.write_all(&buffer[..read])?;
        copied += read as u64;
    }
    writer.flush()?;
    drop(writer);
    std::fs::set_permissions(destination, metadata.permissions())?;
    Ok(copied)
}

impl fmt::Display for MaterializationMode {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

impl FromStr for MaterializationMode {
    type Err = InvalidMaterializationMode;

    fn from_str(raw: &str) -> Result<Self, Self::Err> {
        Self::parse(raw)?.ok_or_else(|| InvalidMaterializationMode {
            value: raw.to_string(),
        })
    }
}

/// A `ZCCACHE_MODE` value that is not one of the modes.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct InvalidMaterializationMode {
    value: String,
}

impl InvalidMaterializationMode {
    /// The rejected value, verbatim.
    #[must_use]
    pub fn value(&self) -> &str {
        &self.value
    }
}

impl fmt::Display for InvalidMaterializationMode {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(
            f,
            "invalid {MATERIALIZATION_MODE_ENV} value {:?}: expected one of AUTO, REFLINK_OR_LINK_OR_COPY, LINK, COPY, REFLINK",
            self.value
        )
    }
}

impl std::error::Error for InvalidMaterializationMode {}

/// Parse an optional configured value (e.g. a request environment entry).
pub fn parse_materialization_mode(
    value: Option<&str>,
) -> Result<Option<MaterializationMode>, InvalidMaterializationMode> {
    value.map_or(Ok(None), MaterializationMode::parse)
}

/// Read `ZCCACHE_MODE` from this process's environment.
///
/// A value that is not valid Unicode is reported as invalid.
pub fn materialization_mode_from_env(
) -> Result<Option<MaterializationMode>, InvalidMaterializationMode> {
    match std::env::var(MATERIALIZATION_MODE_ENV) {
        Ok(value) => MaterializationMode::parse(&value),
        Err(std::env::VarError::NotPresent) => Ok(None),
        Err(std::env::VarError::NotUnicode(value)) => Err(InvalidMaterializationMode {
            value: value.to_string_lossy().into_owned(),
        }),
    }
}

/// Look up `ZCCACHE_MODE` in a forwarded client environment.
pub fn materialization_mode_from_client_env(
    client_env: Option<&[(String, String)]>,
) -> Result<Option<MaterializationMode>, InvalidMaterializationMode> {
    parse_materialization_mode(client_env.and_then(|env| {
        env.iter()
            .find_map(|(key, value)| (key == MATERIALIZATION_MODE_ENV).then_some(value.as_str()))
    }))
}

#[cfg(test)]
#[path = "materialization_mode_tests.rs"]
mod tests;
