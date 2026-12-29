//! Capability probing and per-volume-pair materialization policy (#1039).

use super::*;
use crate::core::config::{
    classify_linux_fs_pair, classify_reflink_error, linux_statfs_identity, CopyExtentPolicy,
    ReflinkDomain, ReflinkErrorClass,
};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::OnceLock;
use zccache_core::blocking_sync::Mutex;

pub(in crate::daemon::server) const COW_READONLY_ENV: &str = "ZCCACHE_COW_READONLY";
const CAPS_CACHE_LIMIT: usize = 4096;
/// zccache's conservative cache-materialization policy. This is not a claim
/// about every filesystem's native maximum: at this threshold zccache copies
/// rather than risking a cache payload link count that a target rejects.
/// Windows hosts cap at 1023; Unix hosts at 65,000.
const ZCCACHE_HARDLINK_LIMIT: u64 = if kernal_api::platform::host::target_is_windows() {
    WINDOWS_HARDLINK_LIMIT
} else {
    UNIX_HARDLINK_LIMIT
};
const WINDOWS_HARDLINK_LIMIT: u64 = 1023;
const UNIX_HARDLINK_LIMIT: u64 = 65_000;

#[derive(Clone, Copy, Debug, Eq, Hash, PartialEq)]
pub(in crate::daemon::server) enum FileIdWidth {
    Bits64,
    Bits128,
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub(in crate::daemon::server) struct VolumeCaps {
    pub(in crate::daemon::server) reflink: bool,
    pub(in crate::daemon::server) hardlink: bool,
    pub(in crate::daemon::server) readonly_enforced: bool,
    pub(in crate::daemon::server) file_id: FileIdWidth,
    pub(in crate::daemon::server) hardlink_limit: u64,
}

impl VolumeCaps {
    pub(in crate::daemon::server) fn copy_only() -> Self {
        Self {
            reflink: false,
            hardlink: false,
            readonly_enforced: false,
            file_id: if crate::platform::fs::volume::file_id_width() > 64 {
                FileIdWidth::Bits128
            } else {
                FileIdWidth::Bits64
            },
            hardlink_limit: 0,
        }
    }
}

// The mount root path is part of the key, not just the raw volume id — AND
// not `dst.parent()` (MAT-07).
//
// Ephemeral disk-image / loop-mount volumes (macOS hdiutil, Linux losetup)
// reliably recycle their device id after unmount — a later, unrelated
// filesystem can attach at the SAME `st_dev`. Keying on `(src_volume,
// dst_volume, mount_root)` distinguishes distinct mounts that reuse a device
// id (mount points differ), while collapsing all 40,000+ Cargo
// `build/<pkg>/<hash>/out/` directories on one real filesystem to a single
// entry so the capability cache probes once per mount instead of thrashing.
#[derive(Clone, Debug, Eq, Hash, PartialEq)]
struct VolumePair(u128, u128, NormalizedPath);

static CAPS: OnceLock<dashmap::DashMap<VolumePair, VolumeCaps>> = OnceLock::new();
static MOUNT_ROOTS: OnceLock<dashmap::DashMap<u128, NormalizedPath>> = OnceLock::new();
/// Per-directory `FS_NOCOW_FL` (`chattr +C`) negative cache (`ADV1-06`).
/// Keyed by canonicalized parent directory, bounded by `CAPS_CACHE_LIMIT`, so a
/// single `+C` directory returning `EINVAL` never poisons the entire btrfs mount.
static NOCOW_DIRS: OnceLock<dashmap::DashMap<NormalizedPath, ()>> = OnceLock::new();
#[cfg(target_os = "linux")]
static MOUNT_NON_REFLINK: OnceLock<dashmap::DashMap<NormalizedPath, bool>> = OnceLock::new();
static CAPS_INSERT_LOCK: OnceLock<Mutex<()>> = OnceLock::new();
static PROBE_COUNT: AtomicU64 = AtomicU64::new(0);

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
enum ReflinkProbeOutcome {
    Supported,
    /// Volume-wide or cross-device refusal (`EOPNOTSUPP`, `EXDEV`, `ENOSYS`,
    /// known non-reflink magic): safe to cache at the mount-pair level.
    VolumeUnsupported,
    /// Per-directory `FS_NOCOW_FL` (`EINVAL`) or transient failure: must NOT
    /// poison the mount-wide `CAPS` entry (`ADV1-06`).
    IneligibleOrTransient,
}

fn cache() -> &'static dashmap::DashMap<VolumePair, VolumeCaps> {
    CAPS.get_or_init(dashmap::DashMap::new)
}

fn mount_roots() -> &'static dashmap::DashMap<u128, NormalizedPath> {
    MOUNT_ROOTS.get_or_init(dashmap::DashMap::new)
}

fn nocow_dirs() -> &'static dashmap::DashMap<NormalizedPath, ()> {
    NOCOW_DIRS.get_or_init(dashmap::DashMap::new)
}

fn canonical_dir_key(dir: &Path) -> NormalizedPath {
    let resolved = std::fs::canonicalize(dir).unwrap_or_else(|_| dir.to_path_buf());
    NormalizedPath::from(resolved)
}

/// Record that `dir` rejected `FICLONE` with per-file/per-directory `EINVAL`
/// (e.g. btrfs `FS_NOCOW_FL` / `chattr +C`) without poisoning mount-wide caps.
pub(in crate::daemon::server) fn record_dir_reflink_ineligible(dir: Option<&Path>) {
    let Some(dir) = dir else {
        return;
    };
    let key = canonical_dir_key(dir);
    let dirs = nocow_dirs();
    if dirs.len() >= CAPS_CACHE_LIMIT {
        dirs.clear();
    }
    dirs.insert(key, ());
}

pub(in crate::daemon::server) fn is_dir_reflink_ineligible(dir: &Path) -> bool {
    let key = canonical_dir_key(dir);
    nocow_dirs().contains_key(&key)
}

/// Resolve the mountpoint / volume root for an existing directory `path`
/// whose volume identity is `volume`.
///
/// Canonicalizes symlinked paths first (`Adv-2-05`) so symlinked worktrees and
/// mounts match `/proc/self/mountinfo` cleanly, and bounds `MOUNT_ROOTS` at
/// `CAPS_CACHE_LIMIT` (`ADV1-05`) so ephemeral btrfs subvolumes never leak.
fn mount_root_for(path: &Path, volume: u128) -> NormalizedPath {
    let abs_buf;
    let abs_path: &Path = if path.is_absolute() {
        path
    } else if let Ok(cwd) = std::env::current_dir() {
        abs_buf = cwd.join(path);
        abs_buf.as_path()
    } else {
        path
    };
    let resolved = std::fs::canonicalize(abs_path).unwrap_or_else(|_| abs_path.to_path_buf());
    let normalized = NormalizedPath::from(resolved.as_path());
    if let Some(cached) = mount_roots().get(&volume) {
        if normalized.as_path().starts_with(cached.as_path()) {
            return cached.clone();
        }
    }
    let mut current = resolved.as_path();
    while let Some(parent) = current.parent() {
        if parent == current {
            break;
        }
        if crate::platform::fs::volume::volume_identity_u128(parent) == Some(volume) {
            current = parent;
        } else {
            break;
        }
    }
    let root = NormalizedPath::from(current);
    let roots = mount_roots();
    if roots.len() >= CAPS_CACHE_LIMIT {
        roots.clear();
    }
    roots.insert(volume, root.clone());
    root
}

/// Return the [`CopyExtentPolicy`] for `src` -> `dst` under `ZCCACHE_MODE=COPY`
/// without running any filesystem write probes (`ADV1-01`, `Adv-2-03`,
/// `Adv-2-05`, `ST-05`).
///
/// On Linux, checks `statfs(2)` (`f_type` + `f_fsid`) directly so:
/// - Sibling btrfs subvolumes of the **same** btrfs filesystem (distinct
///   `st_dev`, matching `f_fsid` + `BTRFS_SUPER_MAGIC`) return
///   `CopyExtentPolicy::UserspaceUnsharedBytes`, preventing silent
///   `copy_file_range` CoW clones under `ZCCACHE_MODE=COPY`.
/// - Known non-reflink filesystems (ext2/3/4, tmpfs, etc.) and genuinely
///   distinct filesystems return `CopyExtentPolicy::KernelCopyFileRange` even
///   behind symlinks or nested mounts.
pub(in crate::daemon::server) fn copy_extent_policy_without_probing(
    src: &Path,
    dst: &Path,
) -> CopyExtentPolicy {
    let Some(src_existing) = existing_path(src) else {
        return CopyExtentPolicy::UserspaceUnsharedBytes;
    };
    let Some(src_volume) = crate::platform::fs::volume::volume_identity_u128(&src_existing) else {
        return CopyExtentPolicy::UserspaceUnsharedBytes;
    };
    let Some(dst_probe) = existing_path(dst.parent().unwrap_or(dst)) else {
        return CopyExtentPolicy::UserspaceUnsharedBytes;
    };
    let Some(dst_volume) = crate::platform::fs::volume::volume_identity_u128(&dst_probe) else {
        return CopyExtentPolicy::UserspaceUnsharedBytes;
    };
    let domain = classify_linux_fs_pair(
        src_volume,
        dst_volume,
        linux_statfs_identity(&src_existing),
        linux_statfs_identity(&dst_probe),
    );
    match domain {
        ReflinkDomain::SameBtrfsFilesystem { .. } => CopyExtentPolicy::UserspaceUnsharedBytes,
        ReflinkDomain::KnownNonReflink | ReflinkDomain::DistinctFilesystems => {
            CopyExtentPolicy::KernelCopyFileRange
        }
        ReflinkDomain::SameVolumeUnknownOrCow => {
            let mount_root = mount_root_for(&dst_probe, dst_volume);
            let key = VolumePair(src_volume, dst_volume, mount_root.clone());
            if let Some(caps) = cache().get(&key) {
                return if caps.reflink {
                    CopyExtentPolicy::UserspaceUnsharedBytes
                } else {
                    CopyExtentPolicy::KernelCopyFileRange
                };
            }
            if mount_fstype_forbids_reflink(&mount_root) {
                CopyExtentPolicy::KernelCopyFileRange
            } else {
                CopyExtentPolicy::UserspaceUnsharedBytes
            }
        }
    }
}

#[cfg(target_os = "linux")]
fn mount_fstype_forbids_reflink(mount_root: &NormalizedPath) -> bool {
    let cache = MOUNT_NON_REFLINK.get_or_init(dashmap::DashMap::new);
    if let Some(cached) = cache.get(mount_root) {
        return *cached;
    }
    let forbids = linux_mount_fstype_for_root(mount_root)
        .as_deref()
        .is_some_and(linux_fstype_never_reflinks);
    if cache.len() >= CAPS_CACHE_LIMIT {
        cache.clear();
    }
    cache.insert(mount_root.clone(), forbids);
    forbids
}

#[cfg(not(target_os = "linux"))]
fn mount_fstype_forbids_reflink(_mount_root: &NormalizedPath) -> bool {
    false
}

#[cfg(target_os = "linux")]
fn linux_fstype_never_reflinks(fstype: &str) -> bool {
    matches!(
        fstype,
        "ext2"
            | "ext3"
            | "ext4"
            | "tmpfs"
            | "ramfs"
            | "vfat"
            | "msdos"
            | "exfat"
            | "squashfs"
            | "9p"
            | "ecryptfs"
            | "nfs"
            | "fuseblk"
            | "fuse.sshfs"
            | "fuse.gvfsd-fuse"
    )
}

#[cfg(target_os = "linux")]
fn linux_mount_fstype_for_root(mount_root: &NormalizedPath) -> Option<String> {
    let raw = std::fs::read_to_string("/proc/self/mountinfo").ok()?;
    parse_mountinfo_fstype(&raw, mount_root.as_path())
}

#[cfg(target_os = "linux")]
fn parse_mountinfo_fstype(raw: &str, target: &Path) -> Option<String> {
    let target_str = target.to_string_lossy();
    let mut best_exact: Option<String> = None;
    let mut best_prefix: Option<(usize, String)> = None;
    for line in raw.lines() {
        let Some((pre, post)) = line.split_once(" - ") else {
            continue;
        };
        let mut pre_fields = pre.split(' ');
        let Some(raw_mount_point) = pre_fields.nth(4) else {
            continue;
        };
        let Some(fstype) = post.split(' ').next() else {
            continue;
        };
        let mount_point = unescape_mountinfo_path(raw_mount_point);
        if mount_point == target_str {
            // Later mountinfo lines shadow earlier mounts at the same mountpoint.
            best_exact = Some(fstype.to_string());
        } else if path_is_ancestor_prefix(&mount_point, &target_str) {
            let len = mount_point.len();
            if best_prefix
                .as_ref()
                .is_none_or(|(best_len, _)| len >= *best_len)
            {
                best_prefix = Some((len, fstype.to_string()));
            }
        }
    }
    best_exact.or_else(|| best_prefix.map(|(_, fstype)| fstype))
}

#[cfg(target_os = "linux")]
fn path_is_ancestor_prefix(mount_point: &str, target: &str) -> bool {
    if mount_point == "/" {
        return target.starts_with('/');
    }
    target
        .strip_prefix(mount_point)
        .is_some_and(|rest| rest.is_empty() || rest.starts_with('/'))
}

#[cfg(target_os = "linux")]
fn unescape_mountinfo_path(raw: &str) -> String {
    if !raw.contains('\\') {
        return raw.to_string();
    }
    let bytes = raw.as_bytes();
    let mut out = Vec::with_capacity(bytes.len());
    let mut i = 0;
    while i < bytes.len() {
        if bytes[i] == b'\\' && i + 3 < bytes.len() {
            let d0 = bytes[i + 1];
            let d1 = bytes[i + 2];
            let d2 = bytes[i + 3];
            if (b'0'..=b'3').contains(&d0)
                && (b'0'..=b'7').contains(&d1)
                && (b'0'..=b'7').contains(&d2)
            {
                let value = ((d0 - b'0') << 6) | ((d1 - b'0') << 3) | (d2 - b'0');
                out.push(value);
                i += 4;
                continue;
            }
        }
        out.push(bytes[i]);
        i += 1;
    }
    String::from_utf8_lossy(&out).into_owned()
}

pub(in crate::daemon::server) fn readonly_enabled() -> bool {
    env_flag(COW_READONLY_ENV, true)
}

pub(in crate::daemon::server) fn hardlink_below_limit(caps: VolumeCaps, link_count: u64) -> bool {
    caps.hardlink && link_count < caps.hardlink_limit
}

fn env_flag(name: &str, default: bool) -> bool {
    std::env::var(name)
        .ok()
        .map(|value| {
            !matches!(
                value.trim().to_ascii_lowercase().as_str(),
                "" | "0" | "false" | "off" | "no"
            )
        })
        .unwrap_or(default)
}

/// Probed capabilities for a volume pair, before `ZCCACHE_MODE` narrows
/// them. One probe per mount pair, cached.
///
/// On Linux btrfs, sibling subvolumes have distinct anonymous `st_dev`s but
/// share `BTRFS_SUPER_MAGIC` and `f_fsid`: `fs_caps_raw` enables `FICLONE`
/// reflinks across them while keeping `hardlink = false` (`ADV1-01`).
/// Per-directory `FS_NOCOW_FL` (`EINVAL`) is cached per directory without
/// poisoning the mount-wide `CAPS` entry (`ADV1-06`).
pub(in crate::daemon::server) fn fs_caps_raw(src: &Path, dst: &Path) -> VolumeCaps {
    let Some(src_existing) = existing_path(src) else {
        return VolumeCaps::copy_only();
    };
    let Some(src_volume) = crate::platform::fs::volume::volume_identity_u128(&src_existing) else {
        return VolumeCaps::copy_only();
    };
    let Some(dst_probe) = existing_path(dst.parent().unwrap_or(dst)) else {
        return VolumeCaps::copy_only();
    };
    let Some(dst_volume) = crate::platform::fs::volume::volume_identity_u128(&dst_probe) else {
        return VolumeCaps::copy_only();
    };
    let domain = classify_linux_fs_pair(
        src_volume,
        dst_volume,
        linux_statfs_identity(&src_existing),
        linux_statfs_identity(&dst_probe),
    );
    if domain == ReflinkDomain::DistinctFilesystems {
        return VolumeCaps::copy_only();
    }
    let dir_nocow = is_dir_reflink_ineligible(&dst_probe);
    let mount_root = mount_root_for(&dst_probe, dst_volume);
    let key = VolumePair(src_volume, dst_volume, mount_root);
    if let Some(caps) = cache().get(&key) {
        let mut caps = *caps;
        if dir_nocow {
            caps.reflink = false;
        }
        return caps;
    }
    // Serialize the one-time probe per mount root so concurrent startup
    // deliveries do not race into duplicate probe_caps calls on the same mount.
    let _insert_guard = CAPS_INSERT_LOCK
        .get_or_init(|| Mutex::new(()))
        .lock_for(zccache_core::sync::STATE_TIMEOUT)
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    if let Some(caps) = cache().get(&key) {
        let mut caps = *caps;
        if dir_nocow {
            caps.reflink = false;
        }
        return caps;
    }
    let (caps, probe_outcome) = probe_caps_with_domain(src, dst, &dst_probe, domain);
    #[cfg(test)]
    record_probe(&key, &dst_probe);
    // ADV1-06: only cache mount-wide when the reflink probe was definitive
    // (Supported or VolumeUnsupported). A single `+C` (FS_NOCOW_FL) directory
    // returning EINVAL must not poison the whole btrfs mount.
    if probe_outcome != ReflinkProbeOutcome::IneligibleOrTransient {
        if cache().len() >= CAPS_CACHE_LIMIT {
            cache().clear();
        }
        cache().insert(key, caps);
    }
    caps
}

/// Per-volume-pair probe tally, for tests only.
///
/// A process-wide total cannot answer "was this pair re-probed?" while ~770
/// other tests run in parallel and probe their own directories -- measured at
/// 102 unrelated probes during one suite run. Counting per key isolates the
/// question from that noise.
#[cfg(test)]
static PROBES_BY_KEY: OnceLock<dashmap::DashMap<VolumePair, u64>> = OnceLock::new();
#[cfg(test)]
static PROBES_BY_DST: OnceLock<dashmap::DashMap<NormalizedPath, u64>> = OnceLock::new();

#[cfg(test)]
fn record_probe(key: &VolumePair, dst_probe: &NormalizedPath) {
    *PROBES_BY_KEY
        .get_or_init(dashmap::DashMap::new)
        .entry(key.clone())
        .or_insert(0) += 1;
    *PROBES_BY_DST
        .get_or_init(dashmap::DashMap::new)
        .entry(dst_probe.clone())
        .or_insert(0) += 1;
}

/// The highest number of probes any single volume pair has incurred.
///
/// The cache promises one probe per pair, so this stays at 1 no matter how many
/// deliveries or concurrent tests run. A regression that re-probes per delivery
/// pushes exactly one key up to the delivery count, which is visible here
/// without needing to know which key belongs to which test.
#[cfg(test)]
pub(in crate::daemon::server) fn max_probes_for_any_volume_pair() -> u64 {
    PROBES_BY_KEY
        .get_or_init(dashmap::DashMap::new)
        .iter()
        .map(|entry| *entry.value())
        .max()
        .unwrap_or(0)
}

/// Probes recorded for volume pairs whose destination probe path lies under
/// `root`, for tests that must prove a mode never probed their own tree.
#[cfg(test)]
pub(in crate::daemon::server) fn probes_under(root: &Path) -> u64 {
    let root = NormalizedPath::from(root);
    PROBES_BY_DST
        .get_or_init(dashmap::DashMap::new)
        .iter()
        .filter(|entry| entry.key().starts_with(&root))
        .map(|entry| *entry.value())
        .sum()
}

fn probe_caps_with_domain(
    src: &Path,
    dst: &Path,
    dst_probe: &NormalizedPath,
    domain: ReflinkDomain,
) -> (VolumeCaps, ReflinkProbeOutcome) {
    PROBE_COUNT.fetch_add(1, Ordering::Relaxed);
    let Some(parent) = dst.parent() else {
        return (
            VolumeCaps::copy_only(),
            ReflinkProbeOutcome::IneligibleOrTransient,
        );
    };
    if std::fs::create_dir_all(parent).is_err() {
        return (
            VolumeCaps::copy_only(),
            ReflinkProbeOutcome::IneligibleOrTransient,
        );
    }

    let (reflink, reflink_outcome) = if !domain.can_attempt_reflink() {
        // Known non-reflink filesystem (e.g. ext4/tmpfs) or disjoint fs:
        // zero FICLONE syscalls even during the one-time mount probe.
        (false, ReflinkProbeOutcome::VolumeUnsupported)
    } else if is_dir_reflink_ineligible(dst_probe.as_path()) {
        (false, ReflinkProbeOutcome::IneligibleOrTransient)
    } else {
        match OutputDestination::fresh_temporary(parent) {
            Ok((reflink_name, reflink_probe)) if reflink_probe.unlink().is_ok() => {
                let res = kernal_api::platform::fs::reflink_file(src, &reflink_name);
                let _ = reflink_probe.unlink();
                match res {
                    Ok(()) => (true, ReflinkProbeOutcome::Supported),
                    Err(error) => match classify_reflink_error(&error) {
                        ReflinkErrorClass::VolumeUnsupported => {
                            (false, ReflinkProbeOutcome::VolumeUnsupported)
                        }
                        ReflinkErrorClass::FileIneligibleOrTransient => {
                            if error.kind() == std::io::ErrorKind::InvalidInput
                                || error.raw_os_error() == Some(22)
                            {
                                record_dir_reflink_ineligible(Some(dst_probe.as_path()));
                            }
                            (false, ReflinkProbeOutcome::IneligibleOrTransient)
                        }
                    },
                }
            }
            _ => (false, ReflinkProbeOutcome::IneligibleOrTransient),
        }
    };

    let hardlink = if !domain.hardlink_possible() {
        false
    } else {
        match OutputDestination::fresh_temporary(parent) {
            Ok((hardlink_name, hardlink_probe)) if hardlink_probe.unlink().is_ok() => {
                let ok = std::fs::hard_link(src, &hardlink_name).is_ok();
                let _ = hardlink_probe.unlink();
                ok
            }
            _ => false,
        }
    };

    let caps = VolumeCaps {
        reflink,
        hardlink,
        readonly_enforced: hardlink,
        file_id: if crate::platform::fs::volume::file_id_width() > 64 {
            FileIdWidth::Bits128
        } else {
            FileIdWidth::Bits64
        },
        hardlink_limit: ZCCACHE_HARDLINK_LIMIT,
    };
    (caps, reflink_outcome)
}

fn existing_path(path: &Path) -> Option<NormalizedPath> {
    let mut candidate = path;
    loop {
        if candidate.exists() {
            return Some(candidate.into());
        }
        candidate = candidate.parent()?;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn hardlink_ceiling_is_zccache_product_policy() {
        assert_eq!(WINDOWS_HARDLINK_LIMIT, 1023);
        assert_eq!(UNIX_HARDLINK_LIMIT, 65_000);
        let expected = if kernal_api::platform::host::target_is_windows() {
            WINDOWS_HARDLINK_LIMIT
        } else {
            UNIX_HARDLINK_LIMIT
        };
        assert_eq!(ZCCACHE_HARDLINK_LIMIT, expected);
    }

    #[test]
    fn volume_pair_normalizes_equivalent_probe_paths() {
        let canonical = VolumePair(1, 1, NormalizedPath::new("probe/out"));
        let equivalent = VolumePair(1, 1, NormalizedPath::new("probe/./out"));

        assert_eq!(canonical, equivalent);
    }

    #[cfg(target_os = "linux")]
    #[test]
    fn mountinfo_octal_unescape_and_nested_subvolume_prefix_matching() {
        assert_eq!(
            unescape_mountinfo_path("/mnt/my\\040disk/tab\\011cr\\015slash\\134end"),
            "/mnt/my disk/tab\tcr\rslash\\end"
        );
        let mountinfo = "\
66 1 259:2 / / rw,relatime - ext4 /dev/nvme0n1p2 rw
77 66 0:40 /@work /mnt/btrfs rw,relatime - btrfs /dev/nvme0n1p3 rw
88 66 0:50 / /mnt/my\\040ext4 rw,relatime - ext4 /dev/sda1 rw
";
        assert_eq!(
            parse_mountinfo_fstype(mountinfo, Path::new("/mnt/btrfs/nested-subvol")).as_deref(),
            Some("btrfs"),
            "ADV1-05: nested btrfs subvolume must match ancestor mountinfo entry"
        );
        assert_eq!(
            parse_mountinfo_fstype(mountinfo, Path::new("/mnt/my ext4")).as_deref(),
            Some("ext4")
        );
        assert!(linux_fstype_never_reflinks("ext4"));
        assert!(linux_fstype_never_reflinks("tmpfs"));
        assert!(linux_fstype_never_reflinks("9p"));
        assert!(linux_fstype_never_reflinks("ecryptfs"));
        assert!(!linux_fstype_never_reflinks("btrfs"));
        assert!(!linux_fstype_never_reflinks("xfs"));
    }

    #[cfg(unix)]
    #[test]
    fn mount_root_for_canonicalizes_symlinked_paths() {
        let tmp = tempfile::tempdir().unwrap();
        let real_dir = tmp.path().join("real");
        std::fs::create_dir_all(&real_dir).unwrap();
        let link_dir = tmp.path().join("symlink");
        std::os::unix::fs::symlink(&real_dir, &link_dir).unwrap();

        let vol = crate::platform::fs::volume::volume_identity_u128(&real_dir).unwrap();
        let real_root = mount_root_for(&real_dir, vol);
        let link_root = mount_root_for(&link_dir, vol);
        assert_eq!(
            link_root, real_root,
            "Adv-2-05: symlinked path must resolve to the same canonical mount root"
        );
    }

    #[test]
    fn per_dir_einval_nocow_does_not_poison_sibling_directories() {
        let tmp = tempfile::tempdir().unwrap();
        let nocow_dir = tmp.path().join("nocow");
        let sibling_dir = tmp.path().join("sibling");
        std::fs::create_dir_all(&nocow_dir).unwrap();
        std::fs::create_dir_all(&sibling_dir).unwrap();

        assert!(!is_dir_reflink_ineligible(&nocow_dir));
        assert!(!is_dir_reflink_ineligible(&sibling_dir));
        record_dir_reflink_ineligible(Some(&nocow_dir));
        assert!(
            is_dir_reflink_ineligible(&nocow_dir),
            "ADV1-06: +C directory must be recorded as reflink-ineligible"
        );
        assert!(
            !is_dir_reflink_ineligible(&sibling_dir),
            "ADV1-06: recording one +C directory must not poison sibling directories"
        );
    }

    #[test]
    fn copy_extent_policy_without_probing_uses_kernel_copy_on_non_reflink_without_probing() {
        let tmp = tempfile::tempdir().unwrap();
        let src = tmp.path().join("src.bin");
        std::fs::write(&src, b"payload").unwrap();
        let dst = tmp.path().join("dst.bin");
        let probes_before = probes_under(tmp.path());
        let policy = copy_extent_policy_without_probing(&src, &dst);
        assert_eq!(
            probes_under(tmp.path()),
            probes_before,
            "COPY must never run write probes"
        );
        if crate::core::config::probe_reflink_domain(&src, &dst) == ReflinkDomain::KnownNonReflink {
            assert_eq!(policy, CopyExtentPolicy::KernelCopyFileRange);
        }
    }

    #[test]
    fn fs_caps_probes_at_most_once_across_5000_build_layout_dirs_on_one_mount() {
        // MAT-07: build-dir-new-layout places each crate in a distinct
        // target/debug/build/<pkg>/<hash>/out/ directory. Keying VolumePair on
        // the mount root ensures 5,000+ distinct directories on one mount
        // share one cache entry and probe at most once (1 when cold, 0 if the
        // mount was already probed by another test in the process).
        let tmp = tempfile::tempdir().unwrap();
        let src = tmp.path().join("cache_blob.rlib");
        std::fs::write(&src, b"cached rlib payload").unwrap();

        let src_volume = crate::platform::fs::volume::volume_identity_u128(&src).unwrap();
        let expected_mount = mount_root_for(tmp.path(), src_volume);
        let probes_before = PROBE_COUNT.load(Ordering::Relaxed);

        let mut first_caps = None;
        for i in 0..5_000_usize {
            let out_dir = tmp
                .path()
                .join(format!("target/debug/build/pkg_{i}/h_{i}/out"));
            std::fs::create_dir_all(&out_dir).unwrap();
            let dst = out_dir.join("lib.rlib");
            assert_eq!(
                mount_root_for(&out_dir, src_volume),
                expected_mount,
                "every build dir on the same mount must collapse to one mount root"
            );
            let caps = fs_caps_raw(&src, &dst);
            if let Some(first) = first_caps {
                assert_eq!(caps, first);
            } else {
                first_caps = Some(caps);
            }
        }

        let probes_delta = PROBE_COUNT.load(Ordering::Relaxed) - probes_before;
        assert!(
            probes_under(tmp.path()) <= 1,
            "expected at most 1 probe under tmp across 5,000 dirs, got {}",
            probes_under(tmp.path())
        );
        assert!(
            probes_delta <= 1,
            "expected at most 1 probe across 5,000 distinct build dirs on one mount, got {probes_delta}"
        );
        assert!(
            max_probes_for_any_volume_pair() <= 1,
            "max_probes_for_any_volume_pair must stay <= 1, got {}",
            max_probes_for_any_volume_pair()
        );
    }
}
