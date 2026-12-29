//! Cache-to-target delivery capability probe and reflink outcome taxonomy
//! (soldr#3440, soldr#4382, soldr#5828, zccache#1792).
//!
//! zccache's own `AUTO` delivery mode now means reflink, else an
//! independent copy — it never hardlinks (zccache#1791). For Cargo `target/`
//! delivery, use [`probe_target_delivery_capability`] which returns
//! [`TargetDeliveryCapability`] (`Reflink` or `Copy` — `Link` is
//! unrepresentable at compile time, obeying #4382), probes the nearest
//! existing ancestor without creating `target_dir`, fast-paths known
//! non-reflink volumes, and uses `O_EXCL` + an atomic sequence counter so
//! concurrent probes never collide.

use crate::platform::fs::volume::{self, FsTopology};
use kernal_api::platform::fs::reflink_file;
use std::fs::OpenOptions;
use std::io::{self, Write as _};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};

/// Monotonic per-process sequence counter ensuring concurrent probes in the
/// same process and nanosecond never collide on probe filenames (soldr#5828).
static PROBE_SEQ: AtomicU64 = AtomicU64::new(0);

/// Exhaustive classification of a single copy-on-write reflink attempt
/// (soldr#5828, ADV1-06, ST-02).
///
/// Distinguishes filesystem-wide or cross-filesystem inability (which may
/// disable reflinks for the rest of a walk) from single-file `FS_NOCOW_FL`
/// (`EINVAL`) mismatches and transient I/O errors (which must NEVER poison
/// sibling files on the same CoW volume).
#[derive(Debug)]
pub enum ReflinkOutcome {
    /// Copy-on-write extent clone succeeded.
    Cloned,
    /// Filesystem does not support reflinks (`EOPNOTSUPP` / `ENOSYS` / `ENOTTY`).
    UnsupportedFilesystem,
    /// Source and destination reside on different filesystems (`EXDEV`).
    CrossFilesystem,
    /// Single-file incompatibility such as btrfs `FS_NOCOW_FL` (`chattr +C`),
    /// inline extent, or unaligned extent (`EINVAL`). Must NOT disable reflinks
    /// for sibling files on the same volume.
    NocowMismatch,
    /// Transient or unrelated I/O failure (`EEXIST`, `EMFILE`, `EINTR`,
    /// `ENOSPC`, `EACCES`, `EROFS`, ...). Must NOT disable reflinks for sibling
    /// files.
    TransientError(io::Error),
}

/// Classify a `reflink_file` OS error into an exhaustive [`ReflinkOutcome`].
#[must_use]
pub fn classify_reflink_error(err: io::Error) -> ReflinkOutcome {
    #[cfg(unix)]
    if let Some(code) = err.raw_os_error() {
        match code {
            libc::EOPNOTSUPP | libc::ENOSYS | libc::ENOTTY => {
                return ReflinkOutcome::UnsupportedFilesystem;
            }
            libc::EXDEV => return ReflinkOutcome::CrossFilesystem,
            libc::EINVAL => return ReflinkOutcome::NocowMismatch,
            _ => {}
        }
    }
    match err.kind() {
        io::ErrorKind::Unsupported => ReflinkOutcome::UnsupportedFilesystem,
        io::ErrorKind::CrossesDevices => ReflinkOutcome::CrossFilesystem,
        _ => ReflinkOutcome::TransientError(err),
    }
}

/// Attempt a single copy-on-write clone from `src` to `dst` and classify the
/// result into [`ReflinkOutcome`].
#[must_use]
pub fn try_reflink_file(src: &Path, dst: &Path) -> ReflinkOutcome {
    match reflink_file(src, dst) {
        Ok(()) => ReflinkOutcome::Cloned,
        Err(err) => classify_reflink_error(err),
    }
}

/// Strongly typed cache directory argument for [`probe_target_delivery_capability`]
/// so cache and target paths cannot be swapped at call sites (ST-04).
#[derive(Debug, Clone, Copy)]
pub struct CacheProbeDir<'a>(&'a Path);

impl<'a> CacheProbeDir<'a> {
    /// Wrap a cache directory path for target delivery probing.
    #[must_use]
    pub const fn new(path: &'a Path) -> Self {
        Self(path)
    }

    /// Return the wrapped cache directory path.
    #[must_use]
    pub const fn as_path(self) -> &'a Path {
        self.0
    }
}

/// Strongly typed Cargo target directory argument for
/// [`probe_target_delivery_capability`] so cache and target paths cannot be
/// swapped at call sites (ST-04).
#[derive(Debug, Clone, Copy)]
pub struct TargetProbeDir<'a>(&'a Path);

impl<'a> TargetProbeDir<'a> {
    /// Wrap a Cargo target directory path for delivery probing.
    #[must_use]
    pub const fn new(path: &'a Path) -> Self {
        Self(path)
    }

    /// Return the wrapped target directory path.
    #[must_use]
    pub const fn as_path(self) -> &'a Path {
        self.0
    }
}

/// Target-safe materialization capability for Cargo `target/` delivery
/// (soldr#4382, soldr#5828, ST-04).
///
/// `Link` is intentionally absent so hardlinking into `target/` is
/// unrepresentable at compile time.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TargetDeliveryCapability {
    /// The `(cache_dir, target_dir)` pair supports a copy-on-write clone.
    Reflink,
    /// An independent copy must be used (either reflinks are unsupported /
    /// cross-filesystem, or probing could not confirm reflink support).
    Copy,
}

/// Explicit outcome of a delivery capability probe so I/O failures are
/// observable rather than silently erased into `Copy` (ST-04).
#[derive(Debug)]
pub enum ProbeOutcome<T> {
    /// Probe completed cleanly (or fast-pathed via filesystem topology).
    Probed(T),
    /// Probe encountered an I/O error and fell back conservatively to
    /// `fallback`.
    ProbeFailed {
        /// Conservative fallback capability returned when probing failed.
        fallback: T,
        /// Underlying I/O error encountered during the probe.
        error: io::Error,
    },
}

impl<T: Copy> ProbeOutcome<T> {
    /// Extract either the probed capability or the conservative fallback.
    #[must_use]
    pub fn capability(&self) -> T {
        match self {
            Self::Probed(cap) => *cap,
            Self::ProbeFailed { fallback, .. } => *fallback,
        }
    }
}

/// Which materialization mechanism a `(cache_dir, target_dir)` pair
/// supports, in the order zccache's old `AUTO` tried them.
///
/// For Cargo `target/` delivery prefer [`TargetDeliveryCapability`] via
/// [`probe_target_delivery_capability`], which omits `Link` altogether.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DeliveryCapability {
    /// The pair supports a copy-on-write clone.
    Reflink,
    /// The pair does not reflink but does support a hardlink.
    Link,
    /// Neither a reflink nor a hardlink is possible (e.g. cross-volume);
    /// an independent copy is the only option. Also the safe fallback when
    /// the probe itself could not run (permission error, missing
    /// directory that could not be created, ...).
    Copy,
}

/// Probe whether a cache hit can move from `cache_dir` into a Cargo
/// `target_dir` by copy-on-write reflink or independent copy — never by
/// hardlink (soldr#4382, soldr#5828).
///
/// Never creates `target_dir` or `cache_dir` as a side effect: when either
/// path does not yet exist, probes its nearest existing ancestor directory so
/// clean-checkout invariants and `btrfs subvolume create`/`snapshot` at
/// `target_dir` are never disrupted.
pub fn probe_target_delivery_capability(
    cache_dir: CacheProbeDir<'_>,
    target_dir: TargetProbeDir<'_>,
) -> ProbeOutcome<TargetDeliveryCapability> {
    match probe_target_delivery_inner(cache_dir.as_path(), target_dir.as_path()) {
        Ok(capability) => ProbeOutcome::Probed(capability),
        Err(error) => ProbeOutcome::ProbeFailed {
            fallback: TargetDeliveryCapability::Copy,
            error,
        },
    }
}

/// Probe whether a cache hit can move from `cache_dir` to `target_dir` by
/// reflink, hardlink, or only by copy.
///
/// Probes the nearest existing ancestor of `cache_dir` and `target_dir`
/// without creating `target_dir` as a side effect, and removes every scratch
/// probe file it creates regardless of the outcome.
pub fn probe_delivery_capability(cache_dir: &Path, target_dir: &Path) -> DeliveryCapability {
    probe_delivery_capability_inner(cache_dir, target_dir).unwrap_or(DeliveryCapability::Copy)
}

/// Resolve the nearest existing directory for `path` without mutating the
/// filesystem.
fn nearest_existing_dir(path: &Path) -> io::Result<PathBuf> {
    let abs = if path.is_absolute() {
        path.to_path_buf()
    } else {
        std::env::current_dir()?.join(path)
    };
    abs.ancestors()
        .find(|candidate| candidate.is_dir())
        .map(Path::to_path_buf)
        .ok_or_else(|| {
            io::Error::new(
                io::ErrorKind::NotFound,
                format!("no existing ancestor directory for {}", path.display()),
            )
        })
}

/// Return `Some(false)` when filesystem topologies prove reflink cannot
/// succeed between `src_dir` and `dst_dir` without performing any disk writes.
fn topology_can_short_circuit_no_reflink(src_topo: &FsTopology, dst_topo: &FsTopology) -> bool {
    if src_topo.is_known_non_reflink() || dst_topo.is_known_non_reflink() {
        return true;
    }
    !matches!(src_topo, FsTopology::Unknown)
        && !matches!(dst_topo, FsTopology::Unknown)
        && !src_topo.same_reflink_domain(dst_topo)
}

struct ProbeFileCleanup {
    paths: Vec<PathBuf>,
}

impl ProbeFileCleanup {
    fn new() -> Self {
        Self { paths: Vec::new() }
    }

    fn track(&mut self, path: PathBuf) {
        self.paths.push(path);
    }
}

impl Drop for ProbeFileCleanup {
    fn drop(&mut self) {
        for path in &self.paths {
            let _ = std::fs::remove_file(path);
        }
    }
}

fn unique_probe_stem() -> String {
    let pid = std::process::id();
    let nanos = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_nanos())
        .unwrap_or(0);
    let seq = PROBE_SEQ.fetch_add(1, Ordering::Relaxed);
    format!(".soldr-mode-probe-{pid}-{nanos}-{seq}")
}

fn create_exclusive_probe_source(dir: &Path, stem: &str) -> io::Result<PathBuf> {
    let source = dir.join(format!("{stem}.src"));
    let mut file = OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(&source)?;
    file.write_all(b"soldr zccache delivery-mode probe")?;
    Ok(source)
}

fn probe_target_delivery_inner(
    cache_dir: &Path,
    target_dir: &Path,
) -> io::Result<TargetDeliveryCapability> {
    let probe_cache_dir = nearest_existing_dir(cache_dir)?;
    let probe_target_dir = nearest_existing_dir(target_dir)?;

    let src_topo = volume::topology(&probe_cache_dir);
    let dst_topo = volume::topology(&probe_target_dir);
    if topology_can_short_circuit_no_reflink(&src_topo, &dst_topo) {
        return Ok(TargetDeliveryCapability::Copy);
    }

    let stem = unique_probe_stem();
    let mut cleanup = ProbeFileCleanup::new();
    let source = create_exclusive_probe_source(&probe_cache_dir, &stem)?;
    cleanup.track(source.clone());

    let reflink_dest = probe_target_dir.join(format!("{stem}.reflink"));
    cleanup.track(reflink_dest.clone());

    match try_reflink_file(&source, &reflink_dest) {
        ReflinkOutcome::Cloned => Ok(TargetDeliveryCapability::Reflink),
        ReflinkOutcome::UnsupportedFilesystem
        | ReflinkOutcome::CrossFilesystem
        | ReflinkOutcome::NocowMismatch => Ok(TargetDeliveryCapability::Copy),
        ReflinkOutcome::TransientError(err) => Err(err),
    }
}

fn probe_delivery_capability_inner(
    cache_dir: &Path,
    target_dir: &Path,
) -> io::Result<DeliveryCapability> {
    let probe_cache_dir = nearest_existing_dir(cache_dir)?;
    let probe_target_dir = nearest_existing_dir(target_dir)?;

    let stem = unique_probe_stem();
    let mut cleanup = ProbeFileCleanup::new();
    let source = create_exclusive_probe_source(&probe_cache_dir, &stem)?;
    cleanup.track(source.clone());

    let reflink_dest = probe_target_dir.join(format!("{stem}.reflink"));
    let hardlink_dest = probe_target_dir.join(format!("{stem}.hardlink"));
    cleanup.track(reflink_dest.clone());
    cleanup.track(hardlink_dest.clone());

    let src_topo = volume::topology(&probe_cache_dir);
    let dst_topo = volume::topology(&probe_target_dir);
    let reflink_ok = if topology_can_short_circuit_no_reflink(&src_topo, &dst_topo) {
        false
    } else {
        matches!(
            try_reflink_file(&source, &reflink_dest),
            ReflinkOutcome::Cloned
        )
    };
    let hardlink_ok = !reflink_ok && std::fs::hard_link(&source, &hardlink_dest).is_ok();

    Ok(if reflink_ok {
        DeliveryCapability::Reflink
    } else if hardlink_ok {
        DeliveryCapability::Link
    } else {
        DeliveryCapability::Copy
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::platform::fs::volume::{DeviceId, SpacePoolId};
    use std::sync::{Arc, Barrier};

    fn unique_temp_dir(label: &str) -> PathBuf {
        let nanos = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap()
            .as_nanos();
        let seq = PROBE_SEQ.fetch_add(1, Ordering::Relaxed);
        std::env::temp_dir().join(format!(
            "soldr-{label}-{}-{nanos}-{seq}",
            std::process::id()
        ))
    }

    #[test]
    fn probe_leaves_no_files_behind() {
        let root = kernal_api::fs::TemporaryDirectory::new().unwrap();
        let cache_dir = root.path().join("cache");
        let target_dir = root.path().join("target");
        std::fs::create_dir_all(&cache_dir).unwrap();
        std::fs::create_dir_all(&target_dir).unwrap();
        let _ = probe_delivery_capability(&cache_dir, &target_dir);
        let _ = probe_target_delivery_capability(
            CacheProbeDir::new(&cache_dir),
            TargetProbeDir::new(&target_dir),
        );
        for dir in [&cache_dir, &target_dir] {
            let leftovers: Vec<_> = std::fs::read_dir(dir)
                .map(|entries| entries.filter_map(Result::ok).collect())
                .unwrap_or_default();
            assert!(
                leftovers.is_empty(),
                "delivery probe left files behind in {}: {leftovers:?}",
                dir.display()
            );
        }
    }

    #[test]
    fn probe_does_not_create_missing_target_or_cache_directories() {
        let root = kernal_api::fs::TemporaryDirectory::new().unwrap();
        let cache_dir = root.path().join("uncreated-cache/nested");
        let target_dir = root.path().join("uncreated-target/nested");
        assert!(!cache_dir.exists());
        assert!(!target_dir.exists());

        let _ = probe_delivery_capability(&cache_dir, &target_dir);
        assert!(
            !cache_dir.exists(),
            "probe_delivery_capability must not create missing cache_dir"
        );
        assert!(
            !target_dir.exists(),
            "probe_delivery_capability must not create missing target_dir"
        );

        let outcome = probe_target_delivery_capability(
            CacheProbeDir::new(&cache_dir),
            TargetProbeDir::new(&target_dir),
        );
        assert!(
            matches!(outcome, ProbeOutcome::Probed(_)),
            "probing existing ancestor should succeed: {outcome:?}"
        );
        assert!(!cache_dir.exists());
        assert!(!target_dir.exists());

        let leftovers: Vec<_> = std::fs::read_dir(root.path())
            .unwrap()
            .filter_map(Result::ok)
            .collect();
        assert!(
            leftovers.is_empty(),
            "probing ancestor must leave zero files behind: {leftovers:?}"
        );
    }

    #[test]
    fn probe_on_the_same_directory_is_at_least_link_capable() {
        let dir = unique_temp_dir("delivery-probe-same-dir");
        std::fs::create_dir_all(&dir).unwrap();
        let capability = probe_delivery_capability(&dir, &dir);
        assert_ne!(
            capability,
            DeliveryCapability::Copy,
            "same-directory pair must support at least a hardlink"
        );
        let _ = std::fs::remove_dir(&dir);
    }

    #[test]
    fn probe_is_idempotent_across_repeated_calls() {
        let root = kernal_api::fs::TemporaryDirectory::new().unwrap();
        let cache_dir = root.path().join("cache");
        let target_dir = root.path().join("target");
        std::fs::create_dir_all(&cache_dir).unwrap();
        std::fs::create_dir_all(&target_dir).unwrap();
        let first = probe_delivery_capability(&cache_dir, &target_dir);
        let second = probe_delivery_capability(&cache_dir, &target_dir);
        assert_eq!(first, second, "same volume pair must answer consistently");

        let t1 = probe_target_delivery_capability(
            CacheProbeDir::new(&cache_dir),
            TargetProbeDir::new(&target_dir),
        )
        .capability();
        let t2 = probe_target_delivery_capability(
            CacheProbeDir::new(&cache_dir),
            TargetProbeDir::new(&target_dir),
        )
        .capability();
        assert_eq!(t1, t2);
    }

    #[test]
    fn concurrent_probes_never_collide_or_leave_files_behind() {
        let root = kernal_api::fs::TemporaryDirectory::new().unwrap();
        let cache_dir = root.path().join("cache");
        let target_dir = root.path().join("target");
        std::fs::create_dir_all(&cache_dir).unwrap();
        std::fs::create_dir_all(&target_dir).unwrap();

        let expected = probe_delivery_capability(&cache_dir, &target_dir);
        let expected_target = probe_target_delivery_capability(
            CacheProbeDir::new(&cache_dir),
            TargetProbeDir::new(&target_dir),
        )
        .capability();

        let threads = 16;
        let barrier = Arc::new(Barrier::new(threads));
        let mut handles = Vec::with_capacity(threads);
        for _ in 0..threads {
            let cache = cache_dir.clone();
            let target = target_dir.clone();
            let barrier = Arc::clone(&barrier);
            handles.push(std::thread::spawn(move || {
                barrier.wait();
                for _ in 0..10 {
                    let cap = probe_delivery_capability(&cache, &target);
                    assert_eq!(cap, expected, "concurrent probe must not hit filename race");
                    let tcap = probe_target_delivery_capability(
                        CacheProbeDir::new(&cache),
                        TargetProbeDir::new(&target),
                    );
                    assert!(
                        matches!(tcap, ProbeOutcome::Probed(c) if c == expected_target),
                        "concurrent target probe must succeed consistently: {tcap:?}"
                    );
                }
            }));
        }
        for handle in handles {
            handle.join().expect("probe thread panicked");
        }

        for dir in [&cache_dir, &target_dir] {
            let leftovers: Vec<_> = std::fs::read_dir(dir)
                .unwrap()
                .filter_map(Result::ok)
                .collect();
            assert!(
                leftovers.is_empty(),
                "concurrent probes leaked files in {}: {leftovers:?}",
                dir.display()
            );
        }
    }

    #[test]
    fn classify_reflink_error_distinguishes_nocow_unsupported_exdev_and_transient() {
        #[cfg(unix)]
        {
            assert!(matches!(
                classify_reflink_error(io::Error::from_raw_os_error(libc::EOPNOTSUPP)),
                ReflinkOutcome::UnsupportedFilesystem
            ));
            assert!(matches!(
                classify_reflink_error(io::Error::from_raw_os_error(libc::ENOSYS)),
                ReflinkOutcome::UnsupportedFilesystem
            ));
            assert!(matches!(
                classify_reflink_error(io::Error::from_raw_os_error(libc::EXDEV)),
                ReflinkOutcome::CrossFilesystem
            ));
            assert!(matches!(
                classify_reflink_error(io::Error::from_raw_os_error(libc::EINVAL)),
                ReflinkOutcome::NocowMismatch
            ));
            assert!(matches!(
                classify_reflink_error(io::Error::from_raw_os_error(libc::EMFILE)),
                ReflinkOutcome::TransientError(_)
            ));
            assert!(matches!(
                classify_reflink_error(io::Error::from_raw_os_error(libc::EEXIST)),
                ReflinkOutcome::TransientError(_)
            ));
        }
        assert!(matches!(
            classify_reflink_error(io::Error::from(io::ErrorKind::Unsupported)),
            ReflinkOutcome::UnsupportedFilesystem
        ));
        assert!(matches!(
            classify_reflink_error(io::Error::from(io::ErrorKind::CrossesDevices)),
            ReflinkOutcome::CrossFilesystem
        ));
    }

    #[test]
    fn topology_short_circuit_allows_cross_subvolume_btrfs_and_blocks_ext4_or_cross_fs() {
        let pool = SpacePoolId::FsId(0xfeed_face);
        let btrfs_a = FsTopology::CheckpointingBtrfs {
            pool: pool.clone(),
            dev: DeviceId::new(40),
        };
        let btrfs_b = FsTopology::CheckpointingBtrfs {
            pool,
            dev: DeviceId::new(41),
        };
        let btrfs_other = FsTopology::CheckpointingBtrfs {
            pool: SpacePoolId::FsId(0x9999),
            dev: DeviceId::new(42),
        };
        let ext4 = FsTopology::NonCheckpointing {
            magic: 0xEF53,
            pool: SpacePoolId::FsId(0x1111),
            dev: DeviceId::new(10),
        };

        assert!(
            !topology_can_short_circuit_no_reflink(&btrfs_a, &btrfs_b),
            "sibling btrfs subvolumes on the same pool CAN reflink"
        );
        assert!(
            topology_can_short_circuit_no_reflink(&btrfs_a, &btrfs_other),
            "different btrfs filesystems cannot reflink"
        );
        assert!(
            topology_can_short_circuit_no_reflink(&ext4, &ext4),
            "ext4 never supports reflinks"
        );
        assert!(
            topology_can_short_circuit_no_reflink(&btrfs_a, &ext4),
            "cross-fs btrfs -> ext4 cannot reflink"
        );
    }
}
