//! Build-safe TTL eviction for non-PEP517 `<soldr-root>/cargo-target/*` trees
//! (soldr#4746).
//!
//! `pep517_gc` owns `<root>/cargo-target/pep517/*`. Other Cargo target buckets
//! under `<root>/cargo-target/` — such as `cargo-target/zccache/rust-lint`,
//! `cargo-target/zccache/test-compile`, or direct 1-level buckets like
//! `cargo-target/<bucket>/debug/` — previously had no eviction path and grew
//! unboundedly.
//!
//! Every candidate directory is gated independently with:
//! 1. Recent-activity mtime check (default 3 days / [`DEFAULT_MAX_AGE`]).
//! 2. Non-blocking OS lock probe via [`crate::cache_lib::cargo_lock::probe`].
//!
//! Because locking is per-target and non-blocking, this collector is safe to
//! run while builds hold the host-wide root lease.

use crate::cache_lib::cargo_lock::{self, CargoLockProbe};
use crate::cache_lib::path_safety::{is_link_or_reparse, validate_owned_directory};
use crate::cache_lib::target_registry::{directory_size, looks_like_cargo_target};
use crate::core::SoldrPaths;
use std::fs;
use std::io;
use std::path::{Path, PathBuf};
use std::time::{Duration, SystemTime};

/// Default staleness TTL for general `<root>/cargo-target/*` trees (72h / 3 days,
/// matching the shared soldr#3079 / #4489 staleness gate).
pub const DEFAULT_MAX_AGE: Duration = crate::cache_lib::gc_policy::STALENESS_GATE;

/// Subdirectory owned by [`crate::cache_lib::pep517_gc`]; skipped here to avoid
/// double-counting or competing policies.
const PEP517_BUCKET: &str = "pep517";

#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct CargoTargetGcReport {
    pub candidates: usize,
    pub removed: usize,
    pub retained: usize,
    pub failed: usize,
    pub empty_buckets_removed: usize,
    pub bytes_reclaimed: u64,
}

pub fn cargo_target_root(paths: &SoldrPaths) -> PathBuf {
    paths.root.join("cargo-target")
}

/// Sweep with [`DEFAULT_MAX_AGE`] (3 days).
pub fn sweep_default(paths: &SoldrPaths, now: SystemTime) -> CargoTargetGcReport {
    sweep(paths, now, DEFAULT_MAX_AGE)
}

/// Sweep all non-`pep517` target directories under `<root>/cargo-target/`
/// idle for at least `max_age`.
pub fn sweep(paths: &SoldrPaths, now: SystemTime, max_age: Duration) -> CargoTargetGcReport {
    let root = cargo_target_root(paths);
    let root_meta = match fs::symlink_metadata(&root) {
        Ok(meta) => meta,
        Err(error) if error.kind() == io::ErrorKind::NotFound => {
            return CargoTargetGcReport::default();
        }
        Err(_) => {
            return CargoTargetGcReport {
                retained: 1,
                failed: 1,
                ..CargoTargetGcReport::default()
            };
        }
    };
    if !root_meta.is_dir()
        || is_link_or_reparse(&root_meta)
        || validate_owned_directory(&paths.root, &root).is_err()
    {
        return CargoTargetGcReport {
            retained: 1,
            failed: 1,
            ..CargoTargetGcReport::default()
        };
    }

    let Ok(entries) = fs::read_dir(&root) else {
        return CargoTargetGcReport {
            retained: 1,
            failed: 1,
            ..CargoTargetGcReport::default()
        };
    };
    let mut buckets: Vec<PathBuf> = Vec::new();
    let mut report = CargoTargetGcReport::default();
    for entry in entries {
        let Ok(entry) = entry else {
            report.failed += 1;
            continue;
        };
        let Some(name) = entry.file_name().to_str().map(str::to_string) else {
            continue;
        };
        if name == PEP517_BUCKET || name.starts_with('.') {
            continue;
        }
        let path = entry.path();
        let Ok(meta) = fs::symlink_metadata(&path) else {
            report.failed += 1;
            continue;
        };
        if !meta.is_dir() {
            continue;
        }
        if is_link_or_reparse(&meta) {
            report.retained += 1;
            continue;
        }
        buckets.push(path);
    }
    buckets.sort();

    for bucket in buckets {
        sweep_bucket(&bucket, now, max_age, &mut report);
    }
    report
}

fn sweep_bucket(
    bucket: &Path,
    now: SystemTime,
    max_age: Duration,
    report: &mut CargoTargetGcReport,
) {
    if is_direct_target_dir(bucket) {
        sweep_candidate(bucket, now, max_age, report);
        return;
    }

    let Ok(entries) = fs::read_dir(bucket) else {
        report.retained += 1;
        report.failed += 1;
        return;
    };
    let mut child_dirs = Vec::new();
    for entry in entries {
        let Ok(entry) = entry else {
            report.failed += 1;
            continue;
        };
        let Some(name) = entry.file_name().to_str().map(str::to_string) else {
            continue;
        };
        if name.starts_with('.') {
            continue;
        }
        let path = entry.path();
        let Ok(meta) = fs::symlink_metadata(&path) else {
            report.failed += 1;
            continue;
        };
        if !meta.is_dir() {
            continue;
        }
        if is_link_or_reparse(&meta) {
            report.retained += 1;
            continue;
        }
        child_dirs.push(path);
    }

    // Flat 1-level bucket with no child subdirectories (e.g., loose files or
    // an empty leftover bucket dir): evaluate the bucket itself as a candidate.
    if child_dirs.is_empty() {
        sweep_candidate(bucket, now, max_age, report);
        return;
    }

    child_dirs.sort();
    let removed_before = report.removed;
    for child in child_dirs {
        sweep_candidate(&child, now, max_age, report);
    }
    // Remove the parent bucket once all children have been evicted and the
    // bucket directory is completely empty.
    if report.removed > removed_before && fs::remove_dir(bucket).is_ok() {
        report.empty_buckets_removed += 1;
    }
}

fn is_direct_target_dir(dir: &Path) -> bool {
    looks_like_cargo_target(dir) || cargo_lock::dir_has_any_cargo_lock(dir)
}

fn sweep_candidate(
    candidate: &Path,
    now: SystemTime,
    max_age: Duration,
    report: &mut CargoTargetGcReport,
) {
    let Ok(latest) = latest_tree_mtime(candidate) else {
        report.retained += 1;
        report.failed += 1;
        return;
    };
    let age = now.duration_since(latest).unwrap_or_default();
    if age < max_age {
        return;
    }
    report.candidates += 1;
    let cargo_locks = match cargo_lock::probe(candidate) {
        Ok(CargoLockProbe::Idle(guard)) => guard,
        Ok(CargoLockProbe::Active(_)) => {
            report.retained += 1;
            return;
        }
        Err(_) => {
            report.retained += 1;
            report.failed += 1;
            return;
        }
    };
    let bytes = directory_size(candidate);
    match crate::cache_lib::artifact_lease::remove_dir_all_with_lease(
        candidate,
        &cargo_locks.deletion_proof(),
    ) {
        Ok(()) => {
            report.removed += 1;
            report.bytes_reclaimed = report.bytes_reclaimed.saturating_add(bytes);
        }
        Err(error) if error.kind() == io::ErrorKind::NotFound => {}
        Err(_) => {
            report.retained += 1;
            report.failed += 1;
        }
    }
}

fn latest_tree_mtime(root: &Path) -> io::Result<SystemTime> {
    let root_meta = fs::symlink_metadata(root)?;
    if is_link_or_reparse(&root_meta) {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            format!("linked cargo-target entry retained: {}", root.display()),
        ));
    }
    let mut latest = root_meta.modified()?;
    if !root_meta.is_dir() {
        return Ok(latest);
    }
    let mut pending = vec![root.to_path_buf()];
    while let Some(dir) = pending.pop() {
        for entry in fs::read_dir(&dir)? {
            let entry = entry?;
            let path = entry.path();
            let meta = fs::symlink_metadata(&path)?;
            if let Ok(mtime) = meta.modified() {
                latest = latest.max(mtime);
            }
            // Never traverse symlinks/junctions inside a target dir (such as
            // `<target>/dylint/libraries` links into `~/.soldr/dylint/libraries`).
            if meta.is_dir() && !is_link_or_reparse(&meta) {
                pending.push(path);
            }
        }
    }
    Ok(latest)
}

#[cfg(test)]
mod tests {
    use super::*;
    use kernal_api::fs::{set_file_mtime, FileTime};
    use std::fs::OpenOptions;

    const DAY: Duration = Duration::from_secs(24 * 60 * 60);

    fn age_tree(path: &Path, when: SystemTime) {
        let mut stack = vec![path.to_path_buf()];
        let mut all = Vec::new();
        while let Some(current) = stack.pop() {
            all.push(current.clone());
            if fs::symlink_metadata(&current).is_ok_and(|m| m.is_dir() && !is_link_or_reparse(&m)) {
                for entry in fs::read_dir(&current).unwrap() {
                    stack.push(entry.unwrap().path());
                }
            }
        }
        let stamp = FileTime::from_system_time(when);
        for item in all.iter().rev() {
            set_file_mtime(item, stamp).unwrap();
        }
    }

    fn make_target(dir: &Path, payload: &[u8], when: SystemTime) {
        fs::create_dir_all(dir.join("debug").join("deps")).unwrap();
        fs::write(dir.join("CACHEDIR.TAG"), b"Signature: 8a477f597d28d172").unwrap();
        fs::write(dir.join("debug").join("deps").join("lib.rlib"), payload).unwrap();
        age_tree(dir, when);
    }

    #[test]
    fn nested_zccache_targets_evicted_when_stale_while_recent_and_pep517_untouched() {
        let tmp = kernal_api::fs::TemporaryDirectory::new().unwrap();
        let paths = SoldrPaths::with_root(tmp.path().join("owned"));
        let sibling = SoldrPaths::with_root(tmp.path().join("sibling"));
        let now = SystemTime::UNIX_EPOCH + 100 * DAY;

        let stale_lint = cargo_target_root(&paths).join("zccache").join("rust-lint");
        let fresh_test = cargo_target_root(&paths)
            .join("zccache")
            .join("test-compile");
        let stale_pep517 = cargo_target_root(&paths).join("pep517").join("proj-1");
        let sibling_lint = cargo_target_root(&sibling)
            .join("zccache")
            .join("rust-lint");

        make_target(&stale_lint, &[b'a'; 2048], now - 4 * DAY);
        make_target(&fresh_test, &[b'b'; 1024], now - 1 * DAY);
        make_target(&stale_pep517, &[b'p'; 1024], now - 10 * DAY);
        make_target(&sibling_lint, &[b's'; 512], now - 10 * DAY);

        let report = sweep_default(&paths, now);
        assert_eq!(report.removed, 1, "{report:?}");
        assert_eq!(report.failed, 0, "{report:?}");
        assert!(report.bytes_reclaimed >= 2048, "{report:?}");
        assert!(
            !stale_lint.exists(),
            "stale >3d rust-lint should be evicted"
        );
        assert!(fresh_test.is_dir(), "fresh <3d test-compile must survive");
        assert!(
            stale_pep517.is_dir(),
            "cargo-target/pep517 must be left to pep517_gc"
        );
        assert!(sibling_lint.is_dir(), "sibling root must be untouched");
    }

    #[test]
    fn active_cargo_lock_protects_stale_target_while_unlocked_is_evicted() {
        let tmp = kernal_api::fs::TemporaryDirectory::new().unwrap();
        let paths = SoldrPaths::with_root(tmp.path().join("owned"));
        let now = SystemTime::UNIX_EPOCH + 100 * DAY;

        let locked_dir = cargo_target_root(&paths).join("zccache").join("locked-run");
        let unlocked_dir = cargo_target_root(&paths).join("zccache").join("idle-run");
        make_target(&locked_dir, &[b'l'; 1024], now - 5 * DAY);
        make_target(&unlocked_dir, &[b'u'; 1024], now - 5 * DAY);

        // Create and lock `.cargo-lock` inside `locked_dir`.
        let lock_path = locked_dir.join(cargo_lock::CargoLockKind::TargetLock.file_name());
        fs::write(&lock_path, b"").unwrap();
        // Unlocked stale `.cargo-lock` inside `unlocked_dir`.
        fs::write(
            unlocked_dir.join(cargo_lock::CargoLockKind::TargetLock.file_name()),
            b"",
        )
        .unwrap();
        age_tree(&locked_dir, now - 5 * DAY);
        age_tree(&unlocked_dir, now - 5 * DAY);

        let lock_file = OpenOptions::new()
            .read(true)
            .write(true)
            .open(&lock_path)
            .unwrap();
        let _guard = kernal_api::platform::fs::try_lock_exclusive_owned(lock_file).unwrap();

        let report = sweep_default(&paths, now);
        assert_eq!(report.removed, 1, "{report:?}");
        assert_eq!(report.retained, 1, "{report:?}");
        assert_eq!(report.failed, 0, "{report:?}");
        assert!(locked_dir.is_dir(), "actively locked target must survive");
        assert!(
            !unlocked_dir.exists(),
            "unlocked stale target must be evicted"
        );
    }

    #[test]
    fn one_level_bucket_and_empty_two_level_parent_bucket_are_cleaned() {
        let tmp = kernal_api::fs::TemporaryDirectory::new().unwrap();
        let paths = SoldrPaths::with_root(tmp.path().join("owned"));
        let now = SystemTime::UNIX_EPOCH + 100 * DAY;

        // 1-level direct Cargo target bucket.
        let direct = cargo_target_root(&paths).join("standalone");
        make_target(&direct, &[b'd'; 512], now - 6 * DAY);

        // 2-level bucket whose only children are all stale -> parent bucket removed too.
        let parent = cargo_target_root(&paths).join("zccache");
        make_target(&parent.join("a"), &[b'1'; 256], now - 4 * DAY);
        make_target(&parent.join("b"), &[b'2'; 256], now - 4 * DAY);

        let report = sweep_default(&paths, now);
        assert_eq!(report.removed, 3, "{report:?}");
        assert_eq!(report.empty_buckets_removed, 1, "{report:?}");
        assert_eq!(report.failed, 0, "{report:?}");
        assert!(!direct.exists(), "1-level stale bucket should be removed");
        assert!(
            !parent.exists(),
            "empty 2-level parent bucket should be removed once drained"
        );
    }

    #[test]
    fn build_lock_and_artifact_lock_protect_stale_targets_without_target_lock() {
        for kind in [
            cargo_lock::CargoLockKind::BuildLock,
            cargo_lock::CargoLockKind::ArtifactLock,
        ] {
            let tmp = kernal_api::fs::TemporaryDirectory::new().unwrap();
            let paths = SoldrPaths::with_root(tmp.path().join("owned"));
            let now = SystemTime::UNIX_EPOCH + 100 * DAY;

            let split_dir = cargo_target_root(&paths).join("split-build");
            fs::create_dir_all(split_dir.join("debug")).unwrap();
            let lock_path = split_dir.join("debug").join(kind.file_name());
            fs::write(&lock_path, b"").unwrap();
            age_tree(&split_dir, now - 5 * DAY);

            let lock_file = OpenOptions::new()
                .read(true)
                .write(true)
                .open(&lock_path)
                .unwrap();
            let guard = kernal_api::platform::fs::try_lock_exclusive_owned(lock_file).unwrap();

            let report = sweep_default(&paths, now);
            assert_eq!(report.removed, 0, "{kind}: {report:?}");
            assert_eq!(report.retained, 1, "{kind}: {report:?}");
            assert!(split_dir.is_dir(), "held {kind} must protect target");

            drop(guard);
            let after = sweep_default(&paths, now);
            assert_eq!(after.removed, 1, "{kind}: {after:?}");
            assert!(
                !split_dir.exists(),
                "unlocked {kind} target must be evicted"
            );
        }
    }
}
