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
//! Those per-root files only coordinate processes that share a soldr root,
//! and a `target/` belongs to the host. Every user and cleaner here therefore
//! takes the host-wide [`super::artifact_lease`] as well (soldr#5326). The
//! per-root files stay while older soldr versions, which know nothing else,
//! are supported.
//!
//! Deliberately stored under `<root>/target-leases/` rather than
//! `<root>/build-leases/` because `build_active::any_active` treats every
//! locked file in `build-leases/` as a host-wide active build.

use crate::cache_lib::artifact_lease::{
    ArtifactExclusive, ArtifactUse, DeleteHooks, DeleteOutcome, KeepReason, LeaseDirectory,
    Recheck, Unprotected,
};
use crate::cache_lib::build_active::{
    any_active, lease_is_held, undeclared_build, MaintenanceLease,
};
use crate::cache_lib::cargo_lock::{lock_is_held, CargoLockGuard, CargoLockProbe};
use crate::cache_lib::path_safety::is_link_or_reparse;
use crate::cache_lib::target_registry::strip_verbatim_prefix;
use crate::core::SoldrPaths;
use crate::platform::host::facts::{os, HostOs};
use crate::platform::sync::Mutex;
use kernal_api::hash::Sha256Hasher;
use kernal_api::platform::fs::{
    lock_shared_owned_for, try_lock_exclusive_owned, try_lock_shared_owned, OwnedFileLock,
};
use std::cell::RefCell;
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

fn host_waiters_dir(books: &LeaseDirectory) -> PathBuf {
    books.path().join("waiters")
}

struct TargetWaiterGuard {
    file: File,
    path: PathBuf,
}

impl TargetWaiterGuard {
    fn register(dir: &Path, key: &str) -> Option<Self> {
        fs::create_dir_all(dir).ok()?;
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
        || LeaseDirectory::host()
            .is_ok_and(|books| target_has_waiting_build_in_dir(&host_waiters_dir(&books), &key))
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
#[must_use = "the target is only protected while the lease is held"]
pub struct TargetBuildLease {
    _lock: OwnedFileLock,
    lock_path: PathBuf,
    host: Option<ArtifactUse>,
}

impl TargetBuildLease {
    /// Acquire the shared per-target build lease for `target_dir`.
    ///
    /// Fast path is non-blocking when no GC pass holds this target's lock.
    /// When a GC pass is currently pruning this target, this advertises a
    /// per-target waiter sentinel (so GC aborts at the next entry boundary)
    /// and waits in short slices until GC drops the exclusive lock.
    pub fn acquire(paths: &SoldrPaths, target_dir: &Path) -> io::Result<Self> {
        let mut lease = Self::acquire_in_root(paths, target_dir)?;
        // A build may go on without the host-wide lease because Cargo's lock
        // is a second signal: every target deleter probes it. It covers the
        // compile only, not the test programs Cargo runs afterwards.
        match Self::acquire_host(target_dir) {
            Ok(host) => lease.host = Some(host),
            Err(unprotected) => kernal_api::log::tracing::warn!(
                %unprotected,
                "building with only Cargo's lock to protect the target"
            ),
        }
        Ok(lease)
    }

    fn acquire_host(target_dir: &Path) -> Result<ArtifactUse, Box<dyn std::error::Error>> {
        let books = LeaseDirectory::host()?;
        let host: Result<ArtifactUse, Unprotected> =
            books.acquire_use_announcing(target_dir, || {
                TargetWaiterGuard::register(
                    &host_waiters_dir(&books),
                    &target_lease_key(target_dir),
                )
            });
        Ok(host?)
    }

    fn acquire_in_root(paths: &SoldrPaths, target_dir: &Path) -> io::Result<Self> {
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
                    host: None,
                });
            }
            Err(error) if is_retryable(&error) => {}
            Err(error) => return Err(error),
        }

        let _waiter = TargetWaiterGuard::register(&target_waiters_dir(paths), &key);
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
                        host: None,
                    });
                }
                Err(error) if is_retryable(&error) => continue,
                Err(error) => return Err(error),
            }
        }
    }

    /// The per-root lock file.
    pub fn lock_path(&self) -> &Path {
        &self.lock_path
    }

    /// The host-wide lock file, unless it could not be taken.
    pub fn host_lock_path(&self) -> Option<&Path> {
        self.host.as_ref().map(ArtifactUse::lock_path)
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
    /// The host-wide books cannot be read, so the target counts as in use.
    HostLeaseUnreadable(String),
}

impl TargetBusyReason {
    pub fn as_code(&self) -> &'static str {
        match self {
            Self::BuildWaiting => "build_waiting",
            Self::TargetLeaseHeld => "target_lease_held",
            Self::CargoLockHeld(_) => "cargo_lock_held",
            Self::HostLeaseUnreadable(_) => "host_lease_unreadable",
        }
    }
}

impl fmt::Display for TargetBusyReason {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::BuildWaiting => write!(f, "build_waiting"),
            Self::TargetLeaseHeld => write!(f, "target_lease_held"),
            Self::CargoLockHeld(path) => write!(f, "cargo_lock_held({})", path.display()),
            Self::HostLeaseUnreadable(why) => write!(f, "host_lease_unreadable({why})"),
        }
    }
}

/// Result of attempting a non-blocking per-target GC lock.
pub enum TargetGcLockOutcome {
    Acquired(TargetGcLease),
    Busy(TargetBusyReason),
}

/// Exclusive per-target GC lease holding the host-wide lease, this root's
/// lease file and any discovered `.cargo-lock` sentinels inside `target_dir`.
pub struct TargetGcLease {
    host_waiters_dir: PathBuf,
    root: TargetDeletionGuard,
    _host: ArtifactExclusive,
}

impl TargetGcLease {
    /// True if a build has registered a waiter sentinel for THIS target dir,
    /// signaling that GC should abort this target cleanly and release the lock.
    pub fn build_is_waiting(&self) -> bool {
        target_has_waiting_build_in_dir(&self.root.waiters_dir, &self.root.key)
            || target_has_waiting_build_in_dir(&self.host_waiters_dir, &self.root.key)
    }
}

/// This root's lease on a target and Cargo's locks inside it: what a deletion
/// must hold besides the host-wide lease.
struct TargetDeletionGuard {
    waiters_dir: PathBuf,
    key: String,
    _target_lock: OwnedFileLock,
    _cargo_locks: Option<CargoLockGuard>,
}

/// How other builds in the soldr root count against removing a `target/` that
/// none of them has leased.
pub enum BuildsInRoot<'a> {
    /// Any build lease held in the root keeps the target. Takes the root's
    /// maintenance lease for the rename.
    AnyKeeps,
    /// The caller holds the maintenance lease, so no build holds one. It is
    /// released right after the rename, before the slow removal.
    Owned(MaintenanceLease),
    /// As [`Self::Owned`], for a caller that keeps the lease.
    Held(&'a MaintenanceLease),
    /// Stale and pressure GC (soldr#4227, soldr#4489): a build that holds
    /// target leases does not defer them, its own target being leased. Any
    /// other held build lease (an older soldr) keeps every target.
    UndeclaredKeeps,
}

/// [`delete_target`] for callers that speak `io::Result`: a kept target is an
/// error that says why, and one that is already gone is success.
pub fn remove_target(
    paths: &SoldrPaths,
    target_dir: &Path,
    builds: BuildsInRoot<'_>,
) -> io::Result<()> {
    match delete_target(paths, target_dir, builds, |_| Ok(None)) {
        DeleteOutcome::Kept(reason) => Err(io::Error::other(format!("target kept: {reason}"))),
        DeleteOutcome::Deleted
        | DeleteOutcome::DeletedWithLeftover { .. }
        | DeleteOutcome::Missing => Ok(()),
    }
}

/// Remove a `target/` if nothing is using it: the one way to do so.
///
/// Under the host-wide lease it takes this root's target lease and Cargo's own
/// locks, then asks `keep_because` for the caller's reasons (too young,
/// pinned). Last, `builds` says what other builds in this root mean; see
/// [`BuildsInRoot`].
///
/// All of it is held across the rename, except Cargo's lock files on Windows,
/// which would make the rename fail; a running Cargo's own open handle still
/// does.
pub fn delete_target(
    paths: &SoldrPaths,
    target_dir: &Path,
    builds: BuildsInRoot<'_>,
    keep_because: impl FnOnce(&Path) -> io::Result<Option<String>>,
) -> DeleteOutcome {
    let close_cargo_locks = os() == HostOs::Windows;
    delete_target_closing(
        paths,
        target_dir,
        builds,
        close_cargo_locks,
        || (),
        keep_because,
    )
}

/// [`delete_target`] with the Windows step as a flag, and a hook that runs
/// just before the rename.
pub(crate) fn delete_target_closing(
    paths: &SoldrPaths,
    target_dir: &Path,
    builds: BuildsInRoot<'_>,
    close_cargo_locks: bool,
    before_rename: impl Fn(),
    keep_because: impl FnOnce(&Path) -> io::Result<Option<String>>,
) -> DeleteOutcome {
    let cargo_locks = RefCell::new(None);
    let release = || {
        if close_cargo_locks {
            cargo_locks.borrow_mut().take();
        }
        before_rename();
    };
    let books = match LeaseDirectory::host() {
        Ok(books) => books,
        Err(error) => return DeleteOutcome::Kept(KeepReason::Unknown(error.to_string())),
    };
    let hooks = DeleteHooks {
        before_rename: Some(&release),
        ..DeleteHooks::default()
    };
    books.delete_artifact_hooked(target_dir, &hooks, |resolved| {
        let mut guard = match lock_target_in_root(paths, resolved)? {
            Ok(guard) => guard,
            Err(reason) => return Ok(Recheck::Keep(reason.to_string())),
        };
        if let Some(why) = keep_because(resolved)? {
            return Ok(Recheck::Keep(why));
        }
        let quiet = match lock_root_against_builds(paths, builds)? {
            Ok(quiet) => quiet,
            Err(why) => return Ok(Recheck::Keep(why)),
        };
        *cargo_locks.borrow_mut() = guard._cargo_locks.take();
        Ok(Recheck::Delete((guard, quiet)))
    })
}

/// Held while a whole soldr root is moved away.
#[must_use]
pub struct RootDeletionLease {
    _root: ArtifactExclusive,
}

/// The leases below a soldr root that its own build lease folder does not show:
/// the host-wide lease builds take on the root they use, and the root's target
/// leases (a build takes those first). Every deletion of a root asks this, and
/// holds the result over the rename. `Err` is why the root is kept.
pub fn lock_root_for_deletion(paths: &SoldrPaths) -> Result<RootDeletionLease, &'static str> {
    let books = LeaseDirectory::host().map_err(|_| "host_lease_unreadable")?;
    let root = books
        .try_exclusive(&paths.root)
        .map_err(|_| "host_lease_unreadable")?
        .ok_or("root_leased")?;
    let entries = match fs::read_dir(paths.root.join("target-leases")) {
        Ok(entries) => entries,
        Err(error) if error.kind() == io::ErrorKind::NotFound => {
            return Ok(RootDeletionLease { _root: root })
        }
        Err(_) => return Err("target_lease_unreadable"),
    };
    for entry in entries {
        let entry = entry.map_err(|_| "target_lease_unreadable")?;
        if entry.file_type().is_ok_and(|kind| kind.is_file()) && lease_is_held(&entry.path()) {
            return Err("target_lease_held");
        }
    }
    Ok(RootDeletionLease { _root: root })
}

/// The start of [`DeleteOutcome::Kept`]'s reason when a build that declares no
/// target lease keeps a target from stale or pressure GC.
pub const UNDECLARED_BUILD_REASON: &str = "build_lease_without_target_leases";

/// What must be held across the rename against other builds, or why the target
/// is kept. A maintenance lease keeps new builds of any soldr version waiting.
fn lock_root_against_builds(
    paths: &SoldrPaths,
    builds: BuildsInRoot<'_>,
) -> io::Result<Result<RootQuiet, String>> {
    let busy = || "build_lease_active: a build or maintenance pass holds this root".to_string();
    match builds {
        BuildsInRoot::UndeclaredKeeps => {
            return Ok(match undeclared_build(paths) {
                None => Ok(RootQuiet::default()),
                Some(build) => Err(format!(
                    "{UNDECLARED_BUILD_REASON}: {} held for {}s",
                    build.lease.display(),
                    build.held_for.map_or(0, |age| age.as_secs())
                )),
            });
        }
        BuildsInRoot::Owned(lease) if lease.is_for(paths) => {
            return Ok(Ok(RootQuiet {
                _lease: Some(lease),
                shared: None,
            }));
        }
        BuildsInRoot::Held(lease) if lease.is_for(paths) => {
            return Ok(Ok(RootQuiet::default()));
        }
        // A lease on another root says nothing about this one.
        BuildsInRoot::AnyKeeps | BuildsInRoot::Owned(_) | BuildsInRoot::Held(_) => {}
    }
    share_maintenance(paths).map(|shared| shared.ok_or_else(busy))
}

/// The maintenance leases this process's deletions share, with their users.
static SHARED: Mutex<Vec<(MaintenanceLease, usize)>> = Mutex::new(Vec::new());

/// The lease is exclusive, so parallel deletions of one process use one
/// between them. The lock is held for the bookkeeping only, never across a
/// deletion, which may run for minutes (soldr#3836).
fn share_maintenance(paths: &SoldrPaths) -> io::Result<Option<RootQuiet>> {
    let mut shared = SHARED.lock();
    if let Some((_, users)) = shared.iter_mut().find(|(lease, _)| lease.is_for(paths)) {
        *users += 1;
    } else {
        if any_active(paths)? {
            return Ok(None);
        }
        let lease = MaintenanceLease::try_acquire_with_reason(paths, "target deletion")?;
        let Some(lease) = lease else {
            return Ok(None);
        };
        shared.push((lease, 1));
    }
    Ok(Some(RootQuiet {
        _lease: None,
        shared: Some(paths.clone()),
    }))
}

#[derive(Default)]
struct RootQuiet {
    _lease: Option<MaintenanceLease>,
    shared: Option<SoldrPaths>,
}

impl Drop for RootQuiet {
    fn drop(&mut self) {
        let Some(paths) = self.shared.take() else {
            return;
        };
        let mut shared = SHARED.lock();
        if let Some(at) = shared.iter().position(|(lease, _)| lease.is_for(&paths)) {
            shared[at].1 -= 1;
            if shared[at].1 == 0 {
                shared.swap_remove(at);
            }
        }
    }
}

fn lock_target_in_root(
    paths: &SoldrPaths,
    target_dir: &Path,
) -> io::Result<Result<TargetDeletionGuard, TargetBusyReason>> {
    let key = target_lease_key(target_dir);
    let waiters_dir = target_waiters_dir(paths);
    if target_has_waiting_build_in_dir(&waiters_dir, &key) {
        return Ok(Err(TargetBusyReason::BuildWaiting));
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
        Err(error) if lock_is_held(&error) => return Ok(Err(TargetBusyReason::TargetLeaseHeld)),
        Err(error) => return Err(error),
    };

    let cargo_locks = match fs::symlink_metadata(target_dir) {
        Ok(meta) if meta.is_dir() && !is_link_or_reparse(&meta) => {
            match crate::cache_lib::cargo_lock::probe(target_dir)? {
                CargoLockProbe::Idle(guard) => Some(guard),
                CargoLockProbe::Active(lock_path) => {
                    return Ok(Err(TargetBusyReason::CargoLockHeld(lock_path)));
                }
            }
        }
        _ => None,
    };

    Ok(Ok(TargetDeletionGuard {
        waiters_dir,
        key,
        _target_lock: target_lock,
        _cargo_locks: cargo_locks,
    }))
}

/// Non-blockingly lock `target_dir` for GC: checks per-target waiters, takes an
/// exclusive try-lock on `<root>/target-leases/<sha256>.lock` and on the
/// host-wide lease, and probes Cargo's `.cargo-lock` sentinels inside
/// `target_dir`.
///
/// Never waits. If any build or GC holds the target, or the host-wide books
/// cannot be read, returns `Ok(TargetGcLockOutcome::Busy(_))` immediately.
pub fn try_lock_target_for_gc(
    paths: &SoldrPaths,
    target_dir: &Path,
) -> io::Result<TargetGcLockOutcome> {
    let root = match lock_target_in_root(paths, target_dir)? {
        Ok(root) => root,
        Err(reason) => return Ok(TargetGcLockOutcome::Busy(reason)),
    };
    let host = LeaseDirectory::host().and_then(|books| {
        if target_has_waiting_build_in_dir(&host_waiters_dir(&books), &root.key) {
            return Ok(Err(TargetBusyReason::BuildWaiting));
        }
        Ok(match books.try_exclusive(target_dir)? {
            Some(lease) => Ok((host_waiters_dir(&books), lease)),
            None => Err(TargetBusyReason::TargetLeaseHeld),
        })
    });
    Ok(match host {
        Ok(Ok((host_waiters_dir, lease))) => TargetGcLockOutcome::Acquired(TargetGcLease {
            host_waiters_dir,
            root,
            _host: lease,
        }),
        Ok(Err(reason)) => TargetGcLockOutcome::Busy(reason),
        Err(error) => {
            kernal_api::log::tracing::warn!(
                target = %target_dir.display(),
                %error,
                "host-wide target lease unreadable; keeping the target"
            );
            TargetGcLockOutcome::Busy(TargetBusyReason::HostLeaseUnreadable(error.to_string()))
        }
    })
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
        // The build that made it: without any user ever, GC keeps everything.
        drop(TargetBuildLease::acquire(&paths, &target).unwrap());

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

    #[test]
    fn overlapping_deletions_share_one_maintenance_lease_until_the_last_ends() {
        let temp = kernal_api::fs::TemporaryDirectory::new().unwrap();
        let paths = SoldrPaths::with_root(temp.path().join("soldr"));
        let quiet = || {
            lock_root_against_builds(&paths, BuildsInRoot::AnyKeeps)
                .unwrap()
                .ok()
        };
        let free = || MaintenanceLease::try_acquire(&paths).unwrap().is_some();

        let first = quiet().expect("idle root");
        let second = quiet().expect("a second deletion does not wait for the first");
        drop(first);
        assert!(!free(), "released while a deletion was still running");
        drop(second);
        assert!(free());
    }
}
