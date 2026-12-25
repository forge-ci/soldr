//! Per-root daemon ownership: the single `root-owner.lock` one daemon holds for
//! its whole lifetime across all generations on a `SOLDR_CACHE_DIR`
//! (soldr#3374/#3456/#4339), plus the stop-then-relaunch acquisition grace window.
//! Split out of `lifecycle/mod.rs` for the per-file LOC ratchet.

use crate::core::SoldrPaths;
use crate::daemon::other_generations::{recorded_generation_owners, GenerationOwner};
use kernal_api::log::tracing;
use std::fs::{self, OpenOptions};
use std::time::{Duration, Instant};

const ROOT_OWNER_LOCK_NAME: &str = "root-owner.lock";

/// The one spelling of this `SOLDR_CACHE_DIR`'s root-owner lock path
/// (soldr#4339). One daemon owns a root at a time across all generations;
/// route claims remain per generation under `generations/<service>/`.
pub(crate) fn root_owner_lock_path(paths: &SoldrPaths) -> std::path::PathBuf {
    crate::cache_lib::soldr_daemon_dir(paths).join(ROOT_OWNER_LOCK_NAME)
}

/// Observed state of `root-owner.lock` from a non-blocking probe.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RootLockStatus {
    /// `root-owner.lock` exists and is currently held by another process.
    Held,
    /// `root-owner.lock` exists on disk and is unlocked (no live daemon holds it).
    Unlocked,
    /// `root-owner.lock` does not exist on disk.
    Absent,
    /// `root-owner.lock` exists but could not be opened or probed.
    Unreadable,
}

impl RootLockStatus {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Held => "held",
            Self::Unlocked => "unlocked",
            Self::Absent => "absent",
            Self::Unreadable => "unreadable",
        }
    }
}

/// Exclusive ownership of one `SOLDR_CACHE_DIR` root across all daemon
/// generations (soldr#4339). Only one daemon is live per root at a time;
/// a second generation fails loudly with the holder's identity and recovery
/// steps instead of spawning duplicate slots on the same cache directory.
pub struct RootOwnershipGuard {
    root: crate::core::SoldrRoot,
    _lock: kernal_api::platform::fs::OwnedFileLock,
}

impl RootOwnershipGuard {
    /// The [`crate::core::SoldrRoot`] exclusively owned by this guard.
    #[must_use]
    pub fn root(&self) -> &crate::core::SoldrRoot {
        &self.root
    }

    pub fn try_acquire(paths: &SoldrPaths) -> std::io::Result<Option<Self>> {
        Self::try_acquire_in(
            paths.soldr_root(),
            &crate::cache_lib::soldr_daemon_dir(paths),
        )
    }

    /// Alias for [`Self::try_acquire`]: since soldr#4339 the per-root lock and
    /// the legacy global lock are the same single file under `soldr-daemon/`.
    pub fn try_acquire_legacy_root(paths: &SoldrPaths) -> std::io::Result<Option<Self>> {
        Self::try_acquire(paths)
    }

    /// Non-blocking probe for the current state of `root-owner.lock`.
    pub fn lock_status(paths: &SoldrPaths) -> RootLockStatus {
        let lock_path = root_owner_lock_path(paths);
        let file = match OpenOptions::new().read(true).write(true).open(&lock_path) {
            Ok(file) => file,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
                return RootLockStatus::Absent;
            }
            Err(error) if crate::cache_lib::cargo_lock::lock_is_held(&error) => {
                return RootLockStatus::Held;
            }
            Err(_) => return RootLockStatus::Unreadable,
        };
        match kernal_api::platform::fs::try_lock_exclusive_owned(file) {
            Ok(_lock) => RootLockStatus::Unlocked,
            Err(error) if crate::cache_lib::cargo_lock::lock_is_held(&error) => {
                RootLockStatus::Held
            }
            Err(_) => RootLockStatus::Unreadable,
        }
    }

    /// Non-mutating lock probe for read-only diagnostics (soldr#5134).
    ///
    /// Never calls `create_dir_all` or `OpenOptions::create(true)`: if
    /// `root-owner.lock` does not exist on disk, returns `Ok(false)`.
    pub fn is_lock_held_if_present(paths: &SoldrPaths) -> std::io::Result<bool> {
        let lock_path = root_owner_lock_path(paths);
        let file = match OpenOptions::new().read(true).write(true).open(&lock_path) {
            Ok(file) => file,
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => return Ok(false),
            Err(error) => return Err(error),
        };
        match kernal_api::platform::fs::try_lock_exclusive_owned(file) {
            Ok(_lock) => Ok(false),
            Err(error) if crate::cache_lib::cargo_lock::lock_is_held(&error) => Ok(true),
            Err(error) => Err(error),
        }
    }

    fn try_acquire_in(
        root: crate::core::SoldrRoot,
        dir: &std::path::Path,
    ) -> std::io::Result<Option<Self>> {
        fs::create_dir_all(dir)?;
        let file = OpenOptions::new()
            .create(true)
            .read(true)
            .write(true)
            .truncate(false)
            .open(dir.join(ROOT_OWNER_LOCK_NAME))?;
        match kernal_api::platform::fs::try_lock_exclusive_owned(file) {
            Ok(lock) => Ok(Some(Self { root, _lock: lock })),
            Err(error) if crate::cache_lib::cargo_lock::lock_is_held(&error) => Ok(None),
            Err(error) => Err(error),
        }
    }

    /// [`Self::try_acquire`] with a bounded grace window for a lock still
    /// held by an exiting daemon.
    ///
    /// `soldr daemon stop` acknowledges before the stopped daemon's process
    /// fully exits, and the root-owner lock is only released when its handle
    /// closes at exit. A daemon launched into that window — the broker
    /// relaunches on the very next compile — used to fail its single
    /// acquisition attempt and die with "root ownership is busy", failing the
    /// whole build (observed as the Windows
    /// `cargo_test_recovers_after_daemon_stop_without_herd_spawning` CI
    /// failure).
    ///
    /// The retry is deliberately conditional: `is_serving` reports whether a
    /// live daemon currently serves this root. While one does, the busy lock
    /// means a healthy owner and the caller gets `AlreadyServing` immediately
    /// — a redundant spawn must keep backing off fast (issue #1814). Only a
    /// busy lock with *nobody serving* is the exit-in-progress window worth
    /// waiting out.
    pub fn acquire_with_grace(
        paths: &SoldrPaths,
        budget: Duration,
        poll: Duration,
        is_serving: impl FnMut() -> Option<u32>,
    ) -> std::io::Result<RootAcquireOutcome> {
        Self::acquire_with(paths, budget, poll, is_serving, || {
            recorded_generation_owners(paths)
                .into_iter()
                .find(crate::daemon::other_generations::owner_is_live)
        })
    }

    pub(super) fn acquire_with(
        paths: &SoldrPaths,
        budget: Duration,
        poll: Duration,
        mut is_serving: impl FnMut() -> Option<u32>,
        mut live_owner: impl FnMut() -> Option<GenerationOwner>,
    ) -> std::io::Result<RootAcquireOutcome> {
        let deadline = Instant::now() + budget;
        let mut announced = false;
        // Held until this returns, so no offline writer overtakes us.
        let mut waiting = None;
        loop {
            if let Some(guard) = Self::try_acquire(paths)? {
                return Ok(Self::acquired(paths, guard));
            }
            if waiting.is_none() {
                waiting = super::root_offline::announce_waiting(paths);
            }
            let serving = is_serving();
            // A command-line holder is no daemon: whatever a route claim says
            // (a recycled PID can make either check below lie), wait for it.
            if !super::root_offline::offline_holder_present(paths) {
                if let Some(pid) = serving {
                    return Ok(RootAcquireOutcome::AlreadyServing(pid));
                }
                if let Some(owner) = live_owner() {
                    // It may have released between the attempt and the probe.
                    if let Some(guard) = Self::try_acquire(paths)? {
                        return Ok(Self::acquired(paths, guard));
                    }
                    crate::daemon::test_point::reached("second_probe");
                    // Or a command may have taken over while we were looking.
                    if !super::root_offline::offline_holder_present(paths) {
                        // That command may have released just before the probe.
                        if let Some(guard) = Self::try_acquire(paths)? {
                            return Ok(Self::acquired(paths, guard));
                        }
                        return Ok(RootAcquireOutcome::HeldByOtherGeneration(owner));
                    }
                }
            }
            if Instant::now() >= deadline {
                return Ok(RootAcquireOutcome::TimedOut);
            }
            if !announced {
                announced = true;
                let pid = std::process::id();
                let lock = root_owner_lock_path(paths);
                let message = format!(
                    "root ownership is busy with no daemon serving; lock={} pid={pid} \
                     waiting up to {budget:?} for the holder to release it",
                    lock.display()
                );
                eprintln!("soldr-daemon: {message}");
                tracing::info!("{message}");
            }
            std::thread::sleep(poll);
        }
    }

    fn acquired(paths: &SoldrPaths, guard: Self) -> RootAcquireOutcome {
        let own = crate::daemon::generation_key::current_generation_key();
        crate::daemon::other_generations::prune_foreign_generation_claims(paths, own.as_deref());
        RootAcquireOutcome::Acquired(guard)
    }
}

/// Result of [`RootOwnershipGuard::acquire_with_grace`].
pub enum RootAcquireOutcome {
    /// This process now owns the root.
    Acquired(RootOwnershipGuard),
    /// A live daemon of this generation already serves this root.
    AlreadyServing(u32),
    /// A live daemon of another generation holds this root's lock (soldr#4339).
    HeldByOtherGeneration(GenerationOwner),
    /// The lock stayed busy with nobody serving for the whole budget.
    TimedOut,
}
