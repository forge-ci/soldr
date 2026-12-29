//! Capability probing and per-volume-pair materialization policy (#1039).

use super::*;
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
#[cfg(target_os = "linux")]
static MOUNT_NON_REFLINK: OnceLock<dashmap::DashMap<NormalizedPath, bool>> = OnceLock::new();
static CAPS_INSERT_LOCK: OnceLock<Mutex<()>> = OnceLock::new();
static PROBE_COUNT: AtomicU64 = AtomicU64::new(0);

fn cache() -> &'static dashmap::DashMap<VolumePair, VolumeCaps> {
    CAPS.get_or_init(dashmap::DashMap::new)
}

fn mount_roots() -> &'static dashmap::DashMap<u128, NormalizedPath> {
    MOUNT_ROOTS.get_or_init(dashmap::DashMap::new)
}

/// Resolve the mountpoint / volume root for an existing directory `path`
/// whose volume identity is `volume`.
///
/// Fast path: check `MOUNT_ROOTS[volume]` and verify `path` lies under that
/// cached mount root (zero extra syscalls across 40k+ build directories on
/// the same mount, while remaining safe if a loop device recycles `st_dev`
/// at a different mount point).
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
    let normalized = NormalizedPath::from(abs_path);
    if let Some(cached) = mount_roots().get(&volume) {
        if normalized.as_path().starts_with(cached.as_path()) {
            return cached.clone();
        }
    }
    let mut current = abs_path;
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
    mount_roots().insert(volume, root.clone());
    root
}

/// Return whether `std::fs::copy` (`copy_file_range`) between `src` and `dst`
/// might silently reflink on this volume, without running any filesystem write
/// probes (so `ZCCACHE_MODE=COPY` honors its zero-probe contract while still
/// using kernel `copy_file_range` on ext4/tmpfs/cross-volume copies, MAT-07).
pub(in crate::daemon::server) fn copy_may_reflink_without_probing(
    src: &Path,
    dst: &Path,
) -> bool {
    let Some(src_volume) = crate::platform::fs::volume::volume_identity_u128(src) else {
        return true;
    };
    let Some(dst_probe) = existing_path(dst.parent().unwrap_or(dst)) else {
        return true;
    };
    let Some(dst_volume) = crate::platform::fs::volume::volume_identity_u128(&dst_probe) else {
        return true;
    };
    if src_volume != dst_volume {
        return false;
    }
    let mount_root = mount_root_for(&dst_probe, dst_volume);
    let key = VolumePair(src_volume, dst_volume, mount_root.clone());
    if let Some(caps) = cache().get(&key) {
        return caps.reflink;
    }
    !mount_fstype_forbids_reflink(&mount_root)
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
        "ext2" | "ext3" | "ext4" | "tmpfs" | "ramfs" | "vfat" | "msdos" | "exfat" | "squashfs"
    )
}

#[cfg(target_os = "linux")]
fn linux_mount_fstype_for_root(mount_root: &NormalizedPath) -> Option<String> {
    let raw = std::fs::read_to_string("/proc/self/mountinfo").ok()?;
    let target = mount_root.as_path().to_string_lossy();
    let mut matched: Option<String> = None;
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
        if mount_point == target {
            // Later mountinfo lines shadow earlier mounts at the same mountpoint.
            matched = Some(fstype.to_string());
        }
    }
    matched
}

#[cfg(target_os = "linux")]
fn unescape_mountinfo_path(raw: &str) -> String {
    if !raw.contains('\\') {
        return raw.to_string();
    }
    raw.replace("\\040", " ")
        .replace("\\011", "\t")
        .replace("\\012", "\n")
        .replace("\\134", "\\")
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
pub(in crate::daemon::server) fn fs_caps_raw(src: &Path, dst: &Path) -> VolumeCaps {
    let Some(src_volume) = crate::platform::fs::volume::volume_identity_u128(src) else {
        return VolumeCaps::copy_only();
    };
    let Some(dst_probe) = existing_path(dst.parent().unwrap_or(dst)) else {
        return VolumeCaps::copy_only();
    };
    let Some(dst_volume) = crate::platform::fs::volume::volume_identity_u128(&dst_probe) else {
        return VolumeCaps::copy_only();
    };
    if src_volume != dst_volume {
        return VolumeCaps::copy_only();
    }
    let mount_root = mount_root_for(&dst_probe, dst_volume);
    let key = VolumePair(src_volume, dst_volume, mount_root);
    if let Some(caps) = cache().get(&key) {
        return *caps;
    }
    // Serialize the one-time probe per mount root so concurrent startup
    // deliveries do not race into duplicate probe_caps calls on the same mount.
    let _insert_guard = CAPS_INSERT_LOCK
        .get_or_init(|| Mutex::new(()))
        .lock_for(zccache_core::sync::STATE_TIMEOUT)
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    if let Some(caps) = cache().get(&key) {
        return *caps;
    }
    let caps = probe_caps(src, dst);
    #[cfg(test)]
    record_probe(&key, &dst_probe);
    if cache().len() >= CAPS_CACHE_LIMIT {
        cache().clear();
    }
    cache().insert(key, caps);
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

fn probe_caps(src: &Path, dst: &Path) -> VolumeCaps {
    PROBE_COUNT.fetch_add(1, Ordering::Relaxed);
    let Some(parent) = dst.parent() else {
        return VolumeCaps::copy_only();
    };
    if std::fs::create_dir_all(parent).is_err() {
        return VolumeCaps::copy_only();
    }
    let Ok((reflink_name, reflink_probe)) = OutputDestination::fresh_temporary(parent) else {
        return VolumeCaps::copy_only();
    };
    let Ok((hardlink_name, hardlink_probe)) = OutputDestination::fresh_temporary(parent) else {
        return VolumeCaps::copy_only();
    };
    if reflink_probe.unlink().is_err() || hardlink_probe.unlink().is_err() {
        return VolumeCaps::copy_only();
    }
    let reflink = kernal_api::platform::fs::reflink_file(src, &reflink_name).is_ok();
    let _ = reflink_probe.unlink();
    let hardlink = std::fs::hard_link(src, &hardlink_name).is_ok();
    let _ = hardlink_probe.unlink();
    VolumeCaps {
        reflink,
        hardlink,
        readonly_enforced: hardlink,
        file_id: if crate::platform::fs::volume::file_id_width() > 64 {
            FileIdWidth::Bits128
        } else {
            FileIdWidth::Bits64
        },
        hardlink_limit: ZCCACHE_HARDLINK_LIMIT,
    }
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
            // Note: we don't even have to create all 5,000 leaf dirs unless we
            // test distinct existing parents; create 500 distinct parents plus
            // 4,500 distinct leaf parents under build/ so existing_path yields
            // 5,000 distinct dst.parent() paths!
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
