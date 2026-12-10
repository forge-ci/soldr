//! Per-target non-blocking lease coordination between builds and GC
//! (soldr#4489 Spec §0, soldr#3809).
//!
//! Unlike the host-wide `root-maintenance.lock` in [`super::build_active`],
//! these leases are keyed per canonical `target/` directory under
//! `<root>/target-leases/<sha256>.lock`:
//!
//! - Builds acquire a **shared** lock on their own target dir so concurrent or
//!   nested Cargo invocations against the same `target/` never block each
//!   other. If GC momentarily holds the exclusive lock on that target, the
//!   build posts a per-target waiter sentinel so GC yields between entries.
//! - GC takes a **non-blocking** exclusive try-lock on the specific target dir
//!   paired with [`super::cargo_lock::probe`]. If either is held (or a build is
//!   waiting on that target), GC skips that target immediately and never waits.
//!
//! Deliberately stored under `<root>/target-leases/` rather than
//! `<root>/build-leases/` because `build_active::any_active` treats every
//! locked file in `build-leases/` as a host-wide active build.

use crate::cache_lib::cargo_lock::{lock_is_held, CargoLockGuard, CargoLockProbe};
use crate::cache_lib::path_safety::is_link_or_reparse;
use crate::cache_lib::target_registry::strip_verbatim_prefix;
use crate::core::SoldrPaths;
use kernal_api::hash::Sha256Hasher;
use kernal_api::platform::fs::{
    lock_shared_owned_for, try_lock_exclusive_owned, try_lock_shared_owned, OwnedFileLock,
};
use std::fmt;
use std::fs::{self, File, OpenOptions};
use std::io;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::Duration;

static TARGET_WAITER_SEQ: AtomicU64 = AtomicU64::new(0);

/// Short polling slice while a build waits for an in-flight per-target GC pass
/// to yield after seeing the waiter sentinel.
const TARGET_BUILD_WAIT_SLICE: Duration = Duration::from_millis(50);

fn target_leases_dir(paths: &SoldrPaths) -> PathBuf {
    paths.root.join("target-leases")
}

fn target_waiters_dir(paths: &SoldrPaths) -> PathBuf {
    target_leases_dir(paths).join("waiters")
}

/// Stable lowercase SHA-256 key for `target_dir` after best-effort
/// canonicalization and Windows verbatim-prefix normalization.
pub fn target_lease_key(target_dir: &Path) -> String {
    let canonical = fs::canonicalize(target_dir).unwrap_or_else(|_| target_dir.to_path_buf());
    let raw = canonical.to_string_lossy();
    let normalized = strip_verbatim_prefix(&raw);
    Sha256Hasher::digest(normalized.as_bytes()).to_hex()
}

fn target_lock_path_for_key(paths: &SoldrPaths, key: &str) -> PathBuf {
    target_leases_dir(paths).join(format!("{key}.lock"))
}

/// Lock file path for `target_dir` under `<root>/target-leases/`.
pub fn target_lease_lock_path(paths: &SoldrPaths, target_dir: &Path) -> PathBuf {
    target_lock_path_for_key(paths, &target_lease_key(target_dir))
}

struct TargetWaiterGuard {
    file: File,
    path: PathBuf,
}

impl TargetWaiterGuard {
    fn register(paths: &SoldrPaths, key: &str) -> Option<Self> {
        let dir = target_waiters_dir(paths);
        fs::create_dir_all(&dir).ok()?;
        let seq = TARGET_WAITER_SEQ.fetch_add(1, Ordering::Relaxed);
        let path = dir.join(format!("{key}-{}-{seq:016x}.wait", std::process::id()));
        let file = OpenOptions::new()
            .create(true)
            .read(true)
            .write(true)
            .truncate(false)
            .open(&path)
            .ok()?;
        if kernal_api::fs_try_lock_exclusive(&file).is_err() {
            let _ = fs::remove_file(&path);
            return None;
        }
        Some(Self { file, path })
    }
}

impl Drop for TargetWaiterGuard {
    fn drop(&mut self) {
        let _ = kernal_api::fs_unlock(&self.file);
        let _ = fs::remove_file(&self.path);
    }
}

/// Return whether any build is waiting to acquire the per-target lease for
/// `target_dir`. Cleans up stale unlocked waiter sentinels for that target.
pub fn target_has_waiting_build(paths: &SoldrPaths, target_dir: &Path) -> bool {
    let key = target_lease_key(target_dir);
    target_has_waiting_build_in_dir(&target_waiters_dir(paths), &key)
}

fn target_has_waiting_build_in_dir(dir: &Path, key: &str) -> bool {
    let entries = match fs::read_dir(dir) {
        Ok(entries) => entries,
        Err(_) => return false,
    };
    let prefix = format!("{key}-");
    for entry in entries.flatten() {
        let Ok(file_type) = entry.file_type() else {
            continue;
        };
        if !file_type.is_file() {
            continue;
        }
        let path = entry.path();
        let Some(name) = path.file_name().and_then(|n| n.to_str()) else {
            continue;
        };
        if !name.starts_with(&prefix) {
            continue;
        }
        let file = match OpenOptions::new().read(true).write(true).open(&path) {
            Ok(file) => file,
            Err(error) if lock_is_held(&error) => return true,
            Err(_) => continue,
        };
        match kernal_api::fs_try_lock_exclusive(&file) {
            Ok(()) => {
                let _ = kernal_api::fs_unlock(&file);
                let _ = fs::remove_file(&path);
            }
            Err(error) if lock_is_held(&error) => return true,
            Err(_) => {}
        }
    }
    false
}

/// Shared per-target lease held by an active build session on one `target/`
/// directory. Concurrent builds on the same target share the lock; GC takes
/// the exclusive side non-blockingly and yields immediately if a build waits.
pub struct TargetBuildLease {
    _lock: OwnedFileLock,
    lock_path: PathBuf,
}

impl TargetBuildLease {
    /// Acquire the shared per-target build lease for `target_dir`.
    ///
    /// Fast path is non-blocking when no GC pass holds this target's lock.
    /// When a GC pass is currently pruning this target, this advertises a
    /// per-target waiter sentinel (so GC aborts at the next entry boundary)
    /// and waits in short slices until GC drops the exclusive lock.
    pub fn acquire(paths: &SoldrPaths, target_dir: &Path) -> io::Result<Self> {
        let dir = target_leases_dir(paths);
        fs::create_dir_all(&dir)?;
        let key = target_lease_key(target_dir);
        let lock_path = target_lock_path_for_key(paths, &key);

        let file = OpenOptions::new()
            .create(true)
            .read(true)
            .write(true)
            .truncate(false)
            .open(&lock_path)?;
        match try_lock_shared_owned(file) {
            Ok(lock) => {
                return Ok(Self {
                    _lock: lock,
                    lock_path,
                });
            }
            Err(error) if is_retryable(&error) => {}
            Err(error) => return Err(error),
        }

        let _waiter = TargetWaiterGuard::register(paths, &key);
        loop {
            let file = OpenOptions::new()
                .create(true)
                .read(true)
                .write(true)
                .truncate(false)
                .open(&lock_path)?;
            match lock_shared_owned_for(file, TARGET_BUILD_WAIT_SLICE) {
                Ok(lock) => {
                    return Ok(Self {
                        _lock: lock,
                        lock_path,
                    });
                }
                Err(error) if is_retryable(&error) => continue,
                Err(error) => return Err(error),
            }
        }
    }

    pub fn lock_path(&self) -> &Path {
        &self.lock_path
    }
}

fn is_retryable(error: &io::Error) -> bool {
    error.kind() == io::ErrorKind::TimedOut || lock_is_held(error)
}

/// Why [`try_lock_target_for_gc`] skipped a target directory without waiting.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum TargetBusyReason {
    /// A build is actively waiting on this target's lease.
    BuildWaiting,
    /// Another build or GC worker holds this target's per-target lease.
    TargetLeaseHeld,
    /// Cargo holds a `.cargo-lock` inside this target directory.
    CargoLockHeld(PathBuf),
}

impl TargetBusyReason {
    pub fn as_code(&self) -> &'static str {
        match self {
            Self::BuildWaiting => "build_waiting",
            Self::TargetLeaseHeld => "target_lease_held",
            Self::CargoLockHeld(_) => "cargo_lock_held",
        }
    }
}

impl fmt::Display for TargetBusyReason {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::BuildWaiting => write!(f, "build_waiting"),
            Self::TargetLeaseHeld => write!(f, "target_lease_held"),
            Self::CargoLockHeld(path) => write!(f, "cargo_lock_held({})", path.display()),
        }
    }
}

/// Result of attempting a non-blocking per-target GC lock.
pub enum TargetGcLockOutcome {
    Acquired(TargetGcLease),
    Busy(TargetBusyReason),
}

/// Exclusive per-target GC lease holding both the target lease file and any
/// discovered `.cargo-lock` sentinels inside `target_dir`.
pub struct TargetGcLease {
    waiters_dir: PathBuf,
    key: String,
    _target_lock: OwnedFileLock,
    _cargo_locks: Option<CargoLockGuard>,
}

impl TargetGcLease {
    /// True if a build has registered a waiter sentinel for THIS target dir,
    /// signaling that GC should abort this target cleanly and release the lock.
    pub fn build_is_waiting(&self) -> bool {
        target_has_waiting_build_in_dir(&self.waiters_dir, &self.key)
    }
}

/// Non-blockingly lock `target_dir` for GC: checks per-target waiters, takes an
/// exclusive try-lock on `<root>/target-leases/<sha256>.lock`, and probes
/// Cargo's `.cargo-lock` sentinels inside `target_dir`.
///
/// Never waits. If any build or GC holds the target, returns
/// `Ok(TargetGcLockOutcome::Busy(_))` immediately.
pub fn try_lock_target_for_gc(
    paths: &SoldrPaths,
    target_dir: &Path,
) -> io::Result<TargetGcLockOutcome> {
    let key = target_lease_key(target_dir);
    let waiters_dir = target_waiters_dir(paths);
    if target_has_waiting_build_in_dir(&waiters_dir, &key) {
        return Ok(TargetGcLockOutcome::Busy(TargetBusyReason::BuildWaiting));
    }

    let dir = target_leases_dir(paths);
    fs::create_dir_all(&dir)?;
    let lock_path = target_lock_path_for_key(paths, &key);
    let file = OpenOptions::new()
        .create(true)
        .read(true)
        .write(true)
        .truncate(false)
        .open(&lock_path)?;
    let target_lock = match try_lock_exclusive_owned(file) {
        Ok(lock) => lock,
        Err(error) if lock_is_held(&error) => {
            return Ok(TargetGcLockOutcome::Busy(TargetBusyReason::TargetLeaseHeld));
        }
        Err(error) => return Err(error),
    };

    let cargo_locks = match fs::symlink_metadata(target_dir) {
        Ok(meta) if meta.is_dir() && !is_link_or_reparse(&meta) => {
            match crate::cache_lib::cargo_lock::probe(target_dir)? {
                CargoLockProbe::Idle(guard) => Some(guard),
                CargoLockProbe::Active(lock_path) => {
                    return Ok(TargetGcLockOutcome::Busy(TargetBusyReason::CargoLockHeld(
                        lock_path,
                    )));
                }
            }
        }
        _ => None,
    };

    Ok(TargetGcLockOutcome::Acquired(TargetGcLease {
        waiters_dir,
        key,
        _target_lock: target_lock,
        _cargo_locks: cargo_locks,
    }))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::Instant;

    #[test]
    fn active_build_in_target_a_does_not_block_gc_in_target_b() {
        let temp = kernal_api::fs::TemporaryDirectory::new().unwrap();
        let paths = SoldrPaths::with_root(temp.path().join("soldr"));
        let target_a = temp.path().join("checkout-a").join("target");
        let target_b = temp.path().join("checkout-b").join("target");
        fs::create_dir_all(&target_a).unwrap();
        fs::create_dir_all(&target_b).unwrap();

        let _build_a = TargetBuildLease::acquire(&paths, &target_a).unwrap();
        // Concurrent build on target A shares the lock without blocking.
        let _build_a_nested = TargetBuildLease::acquire(&paths, &target_a).unwrap();

        // GC on target A skips immediately without waiting.
        assert!(matches!(
            try_lock_target_for_gc(&paths, &target_a).unwrap(),
            TargetGcLockOutcome::Busy(TargetBusyReason::TargetLeaseHeld)
        ));

        // GC on idle target B succeeds immediately!
        let gc_b = match try_lock_target_for_gc(&paths, &target_b).unwrap() {
            TargetGcLockOutcome::Acquired(lease) => lease,
            TargetGcLockOutcome::Busy(reason) => {
                panic!("idle target B should be lockable for GC, got busy: {reason}");
            }
        };
        assert!(!gc_b.build_is_waiting());
    }

    #[test]
    fn gc_yields_immediately_when_build_starts_on_same_target() {
        let temp = kernal_api::fs::TemporaryDirectory::new().unwrap();
        let paths = SoldrPaths::with_root(temp.path().join("soldr"));
        let target = temp.path().join("checkout").join("target");
        fs::create_dir_all(&target).unwrap();

        let gc_lease = match try_lock_target_for_gc(&paths, &target).unwrap() {
            TargetGcLockOutcome::Acquired(lease) => lease,
            TargetGcLockOutcome::Busy(reason) => panic!("unexpected busy: {reason}"),
        };

        let waiter_paths = paths.clone();
        let waiter_target = target.clone();
        let started = Instant::now();
        let handle = std::thread::spawn(move || {
            let lease = TargetBuildLease::acquire(&waiter_paths, &waiter_target).unwrap();
            drop(lease);
        });

        // Wait for the build to register its per-target waiter sentinel.
        let deadline = Instant::now() + Duration::from_secs(5);
        while !gc_lease.build_is_waiting() {
            assert!(Instant::now() < deadline, "waiter sentinel never appeared");
            std::thread::sleep(Duration::from_millis(5));
        }

        // GC yields and drops its lease; the build proceeds right away.
        drop(gc_lease);
        handle.join().unwrap();
        assert!(
            started.elapsed() < Duration::from_secs(5),
            "build must proceed promptly once GC yields"
        );
        assert!(!target_has_waiting_build(&paths, &target));
    }

    #[test]
    fn held_cargo_lock_marks_target_busy_for_gc() {
        let temp = kernal_api::fs::TemporaryDirectory::new().unwrap();
        let paths = SoldrPaths::with_root(temp.path().join("soldr"));
        let target = temp.path().join("checkout").join("target");
        fs::create_dir_all(&target).unwrap();
        let cargo_lock = target.join(".cargo-lock");
        let file = OpenOptions::new()
            .create(true)
            .read(true)
            .write(true)
            .truncate(false)
            .open(&cargo_lock)
            .unwrap();
        let _held = try_lock_exclusive_owned(file).unwrap();

        assert!(matches!(
            try_lock_target_for_gc(&paths, &target).unwrap(),
            TargetGcLockOutcome::Busy(TargetBusyReason::CargoLockHeld(path)) if path == cargo_lock
        ));
    }

    #[test]
    fn target_lease_does_not_trigger_host_wide_build_active() {
        let temp = kernal_api::fs::TemporaryDirectory::new().unwrap();
        let paths = SoldrPaths::with_root(temp.path().join("soldr"));
        let target = temp.path().join("checkout").join("target");
        fs::create_dir_all(&target).unwrap();

        let _lease = TargetBuildLease::acquire(&paths, &target).unwrap();
        assert!(
            !crate::cache_lib::build_active::any_active(&paths).unwrap(),
            "per-target leases must stay isolated from host-wide build-leases/"
        );
    }
}
