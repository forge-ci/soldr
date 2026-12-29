//! Host-wide cross-daemon compile slot pool (soldr#4332).
//!
//! Each isolated `SOLDR_CACHE_DIR` (for example `~/.cache/soldr-local-gate/<hash>/home`)
//! runs its own `soldr-daemon` with its own cache store. Without a shared host
//! budget, N concurrent daemons each admit up to `floor` compilers, driving load
//! to N × cores. This pool coordinates all daemons for the same user/host via
//! OS-enforced exclusive file locks (`slot-NNN.lock`): a crashed or killed
//! daemon releases its slot automatically on fd close, and isolated roots keep
//! their own caches while sharing one CPU budget.

use std::fs::{self, OpenOptions};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};

use crate::platform::sync::Mutex;
use kernal_api::platform::fs::OwnedFileLock;
use kernal_api::rt::tokio::sync::Notify;

/// Admission priority class (`high`/`interactive`/`gate`, `normal`, or
/// `background`/`low`). Background callers leave reserved headroom for
/// interactive and gate builds under contention.
pub const ADMISSION_PRIORITY_ENV_VAR: &str = "SOLDR_ADMISSION_PRIORITY";

const NORMAL_POLL_MS: u64 = 15;
const NORMAL_MAX_POLL_MS: u64 = 60;
const BACKGROUND_POLL_MS: u64 = 40;
const BACKGROUND_MAX_POLL_MS: u64 = 120;

/// Scheduling priority on the shared host slot pool (soldr#4332).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub(crate) enum AdmissionPriority {
    High,
    #[default]
    Normal,
    Background,
}

impl AdmissionPriority {
    /// Parse a priority value. Unrecognised or empty values default to `Normal`.
    pub(crate) fn parse(raw: Option<&str>) -> Self {
        let Some(raw) = raw else {
            return Self::Normal;
        };
        match raw.trim().to_ascii_lowercase().as_str() {
            "high" | "interactive" | "gate" => Self::High,
            "background" | "low" | "bg" => Self::Background,
            _ => Self::Normal,
        }
    }

    /// Resolve priority from request env first, then process env.
    pub(crate) fn resolve(request_env: Option<&str>) -> Self {
        if request_env.is_some_and(|v| !v.trim().is_empty()) {
            return Self::parse(request_env);
        }
        Self::parse(
            soldr_core::core::EnvKey::SoldrAdmissionPriority
                .var()
                .ok()
                .as_deref(),
        )
    }

    /// Maximum slot count visible to this priority class out of `host_cap`.
    /// Background callers yield the top quarter of slots to interactive/gate
    /// builds when `host_cap >= 2`, while always retaining at least 1 slot so
    /// background work cannot starve indefinitely.
    pub(crate) fn effective_cap(self, host_cap: usize) -> usize {
        let host_cap = host_cap.max(1);
        match self {
            Self::High | Self::Normal => host_cap,
            Self::Background => ((host_cap * 3) / 4).max(1),
        }
    }

    fn poll_bounds(self) -> (u64, u64) {
        match self {
            Self::High => (NORMAL_POLL_MS, NORMAL_MAX_POLL_MS),
            Self::Normal => (NORMAL_POLL_MS, NORMAL_MAX_POLL_MS),
            Self::Background => (BACKGROUND_POLL_MS, BACKGROUND_MAX_POLL_MS),
        }
    }
}

/// Maximum time a sole-daemon waiter sleeps on `slot_released` before
/// re-checking adaptive limit growth (zero filesystem syscalls while saturated).
const OWN_SATURATED_RECHECK: Duration = Duration::from_millis(250);

#[derive(Debug, Default)]
struct PollCache {
    last_full_sweep: Option<(Instant, usize, u64)>,
}

/// Shared coordination state between [`HostSlotPool`] and its live
/// [`HostSlotPermit`]s (soldr#5768 T6-10, soldr#5833 Adv-6.7 / Adv-6.8).
#[derive(Debug, Default)]
struct PoolCoord {
    /// Number of OS-locked host slots currently held by THIS daemon process.
    own_held: AtomicUsize,
    /// Monotonic counter bumped every time one of THIS daemon's permits drops.
    release_epoch: AtomicU64,
    /// Wakes one `High`/`Normal` waiter when a permit drops, isolated from
    /// `Background` waiters so a background waiter capped below `own_held`
    /// cannot steal a wakeup meant for an interactive waiter (Adv-6.8).
    high_normal_released: Notify,
    /// Wakes one `Background` waiter when a permit drops.
    background_released: Notify,
    /// Serializes external filesystem sweeps so at most one waiter probes
    /// `slot-NNN.lock` files per `min_poll` window when saturated across
    /// daemons, while allowing concurrent burst acquisitions on an idle pool
    /// to complete sequentially in microseconds without backoff drops (Adv-6.7).
    poll_gate: Mutex<PollCache>,
    /// Total `open`+`flock` probes attempted against `slot-NNN.lock` files.
    probe_attempts: AtomicU64,
}

/// Shared host-wide slot pool backed by OS file locks in one per-user dir.
#[derive(Debug)]
pub(crate) struct HostSlotPool {
    dir: PathBuf,
    explicit_cap: Option<usize>,
    probe_cursor: AtomicUsize,
    dir_ready: AtomicBool,
    coord: Arc<PoolCoord>,
}

#[derive(Debug)]
struct SlotReleaseGuard {
    coord: Arc<PoolCoord>,
}

impl Drop for SlotReleaseGuard {
    fn drop(&mut self) {
        self.coord.own_held.fetch_sub(1, Ordering::AcqRel);
        self.coord.release_epoch.fetch_add(1, Ordering::Release);
        // Notify both priority channels so a Background waiter capped at 3/4
        // capacity can never swallow a wakeup needed by a High/Normal waiter.
        self.coord.high_normal_released.notify_one();
        self.coord.background_released.notify_one();
    }
}

/// Held host-wide compiler slot backed by an OS-enforced exclusive file lock
/// (soldr#5833, Adv-6.8).
///
/// The non-optional [`OwnedFileLock`] makes an unbacked permit unrepresentable
/// at compile time: OS errors such as `EMFILE` or `ENOSPC` fail closed via
/// [`PollOutcome::Unavailable`] rather than bypassing the host cap.
/// Field drop order is strictly declaration order, so `_lock` releases the OS
/// file lock BEFORE `_release` decrements `own_held` and notifies waiters.
#[derive(Debug)]
pub(crate) struct HostSlotPermit {
    _lock: OwnedFileLock,
    _release: SlotReleaseGuard,
    #[cfg(test)]
    slot_index: usize,
}

/// Typed outcome of a single non-blocking [`HostSlotPool::poll_slot`] probe
/// (soldr#5833, Adv-6.7 / Adv-6.8).
#[derive(Debug)]
pub(crate) enum PollOutcome {
    /// Acquired an OS-locked host slot.
    Acquired(HostSlotPermit),
    /// All visible host slots are currently held.
    Saturated,
    /// Pool lock directory or lock file failed with an OS error (e.g. `EMFILE`,
    /// `ENOSPC`); callers must fail closed and retry instead of fabricating an
    /// unbacked permit.
    Unavailable,
}

impl HostSlotPermit {
    #[cfg(test)]
    pub(crate) fn slot_index(&self) -> Option<usize> {
        Some(self.slot_index)
    }
}

impl HostSlotPool {
    /// Construct a pool at an explicit directory and optional explicit cap.
    pub(crate) fn new(dir: PathBuf, explicit_cap: Option<usize>) -> Self {
        Self {
            dir,
            explicit_cap: explicit_cap.filter(|cap| *cap > 0),
            probe_cursor: AtomicUsize::new(0),
            dir_ready: AtomicBool::new(false),
            coord: Arc::new(PoolCoord::default()),
        }
    }

    #[cfg(test)]
    pub(crate) fn probe_attempts(&self) -> u64 {
        self.coord.probe_attempts.load(Ordering::Relaxed)
    }

    fn ensure_dir_ready(&self) -> std::io::Result<()> {
        if self.dir_ready.load(Ordering::Acquire) {
            return Ok(());
        }
        fs::create_dir_all(&self.dir)?;
        self.dir_ready.store(true, Ordering::Release);
        Ok(())
    }

    /// Construct the default host pool from process environment, returning
    /// `None` only when `SOLDR_HOST_SLOT_POOL` is explicitly set to an off
    /// value (`0`, `false`, `no`, `off`).
    pub(crate) fn from_env() -> Option<Self> {
        if soldr_core::core::EnvKey::SoldrHostSlotPool
            .var()
            .ok()
            .is_some_and(|raw| crate::core::is_off_value(&raw))
        {
            return None;
        }
        let dir = resolve_pool_dir();
        let explicit_cap = soldr_core::core::EnvKey::SoldrHostMaxParallelCompiles
            .var()
            .ok()
            .and_then(|raw| raw.trim().parse::<usize>().ok())
            .filter(|cap| *cap > 0);
        Some(Self::new(dir, explicit_cap))
    }

    /// Effective slot count for a caller whose daemon currently budgets
    /// `daemon_limit` slots.
    pub(crate) fn effective_slots(
        &self,
        daemon_limit: usize,
        priority: AdmissionPriority,
    ) -> usize {
        let base = match self.explicit_cap {
            Some(cap) => cap.min(daemon_limit.max(1)),
            None => daemon_limit.max(1),
        };
        priority.effective_cap(base)
    }

    /// Non-blocking single sweep over `0..slots` starting from a rotating cursor.
    pub(crate) fn try_acquire(&self, slots: usize) -> std::io::Result<Option<HostSlotPermit>> {
        let slots = slots.max(1);
        // Fast atomic path (soldr#5768, T6-10): when this daemon alone already
        // holds `>= slots` host permits, skip all `open`+`flock` syscalls.
        if self.coord.own_held.load(Ordering::Acquire) >= slots {
            return Ok(None);
        }
        self.ensure_dir_ready()?;
        let start = self.probe_cursor.fetch_add(1, Ordering::Relaxed) % slots;
        for offset in 0..slots {
            let idx = (start + offset) % slots;
            let path = slot_file_path(&self.dir, idx);
            self.coord.probe_attempts.fetch_add(1, Ordering::Relaxed);
            let file = match OpenOptions::new()
                .create(true)
                .read(true)
                .write(true)
                .truncate(false)
                .open(&path)
            {
                Ok(file) => file,
                Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
                    // Self-heal if the pool dir was deleted externally.
                    self.dir_ready.store(false, Ordering::Release);
                    self.ensure_dir_ready()?;
                    OpenOptions::new()
                        .create(true)
                        .read(true)
                        .write(true)
                        .truncate(false)
                        .open(&path)?
                }
                Err(error) => return Err(error),
            };
            match kernal_api::platform::fs::try_lock_exclusive_owned(file) {
                Ok(lock) => {
                    self.coord.own_held.fetch_add(1, Ordering::AcqRel);
                    return Ok(Some(HostSlotPermit {
                        _lock: lock,
                        _release: SlotReleaseGuard {
                            coord: Arc::clone(&self.coord),
                        },
                        #[cfg(test)]
                        slot_index: idx,
                    }));
                }
                Err(error) if crate::cache_lib::cargo_lock::lock_is_held(&error) => continue,
                Err(error) => return Err(error),
            }
        }
        Ok(None)
    }

    /// One non-blocking attempt for a host slot (soldr#5768 T6-10, soldr#5833
    /// Adv-6.7 / Adv-6.8).
    ///
    /// - Fast atomic path: if this daemon already holds `>= effective_slots`
    ///   permits, returns [`PollOutcome::Saturated`] with zero syscalls.
    /// - Acquires `poll_gate` (blocking, microseconds) instead of `try_lock()`,
    ///   so a 64-way burst on an idle host acquires all 64 slots immediately
    ///   instead of dropping `Capacity` permits into 15–60 ms backoff loops.
    /// - When externally saturated, caches `last_full_sweep` for `min_poll` so
    ///   subsequent waiters observe saturation in nanoseconds with zero
    ///   `open`/`flock` syscalls.
    /// - On OS errors (`EMFILE`, `ENOSPC`, unwritable dir), fails closed with
    ///   [`PollOutcome::Unavailable`] rather than emitting an unbacked permit.
    pub(crate) fn poll_slot(
        &self,
        daemon_limit: usize,
        priority: AdmissionPriority,
    ) -> PollOutcome {
        let slots = self.effective_slots(daemon_limit, priority);
        if self.coord.own_held.load(Ordering::Acquire) >= slots {
            return PollOutcome::Saturated;
        }
        let mut cache = self.coord.poll_gate.lock();
        if self.coord.own_held.load(Ordering::Acquire) >= slots {
            return PollOutcome::Saturated;
        }
        let epoch = self.coord.release_epoch.load(Ordering::Acquire);
        let min_poll = Self::poll_interval(priority).0;
        if let Some((at, last_slots, last_epoch)) = cache.last_full_sweep {
            if last_epoch == epoch && last_slots >= slots && at.elapsed() < min_poll {
                return PollOutcome::Saturated;
            }
        }
        match self.try_acquire(slots) {
            Ok(Some(permit)) => {
                cache.last_full_sweep = None;
                PollOutcome::Acquired(permit)
            }
            Ok(None) => {
                cache.last_full_sweep = Some((Instant::now(), slots, epoch));
                PollOutcome::Saturated
            }
            Err(error) => {
                kernal_api::log::tracing::warn!(
                    dir = %self.dir.display(),
                    %error,
                    "host slot pool unavailable; failing closed and retrying"
                );
                PollOutcome::Unavailable
            }
        }
    }

    /// Event-driven wait between busy host-slot probes (soldr#5768 T6-10,
    /// soldr#5833 Adv-6.8).
    ///
    /// Registers on the priority-isolated release channel BEFORE re-checking
    /// `own_held`, so releasing one of this daemon's permits wakes a waiting
    /// `High`/`Normal` caller immediately without being intercepted by a
    /// `Background` waiter capped below `own_held`.
    pub(crate) async fn wait_for_retry(
        &self,
        daemon_limit: usize,
        priority: AdmissionPriority,
        backoff: Duration,
    ) {
        let slots = self.effective_slots(daemon_limit, priority);
        let epoch_before = self.coord.release_epoch.load(Ordering::Acquire);
        let notify = match priority {
            AdmissionPriority::High | AdmissionPriority::Normal => &self.coord.high_normal_released,
            AdmissionPriority::Background => &self.coord.background_released,
        };
        let notified = notify.notified();
        kernal_api::rt::tokio::pin!(notified);
        notified.as_mut().enable();
        let own_held = self.coord.own_held.load(Ordering::Acquire);
        if self.coord.release_epoch.load(Ordering::Acquire) != epoch_before && own_held < slots {
            return;
        }
        let wait_duration = if own_held >= slots {
            OWN_SATURATED_RECHECK
        } else {
            backoff
        };
        kernal_api::rt::tokio::select! {
            _ = notified => {}
            _ = kernal_api::rt::tokio::time::sleep(wait_duration) => {}
        }
    }

    /// Poll interval bounds (min, max) for retrying a busy pool.
    pub(crate) fn poll_interval(priority: AdmissionPriority) -> (Duration, Duration) {
        let (min_ms, max_ms) = priority.poll_bounds();
        (Duration::from_millis(min_ms), Duration::from_millis(max_ms))
    }

    #[cfg(test)]
    pub(crate) async fn acquire(
        &self,
        daemon_limit_fn: impl Fn() -> usize,
        priority: AdmissionPriority,
    ) -> HostSlotPermit {
        let (min_poll, max_poll) = Self::poll_interval(priority);
        let mut backoff = min_poll;
        loop {
            let limit = daemon_limit_fn();
            if let PollOutcome::Acquired(permit) = self.poll_slot(limit, priority) {
                return permit;
            }
            self.wait_for_retry(limit, priority, backoff).await;
            backoff = (backoff * 2).min(max_poll);
        }
    }
}

fn slot_file_path(dir: &Path, index: usize) -> PathBuf {
    dir.join(format!("slot-{index:03}.lock"))
}

fn resolve_pool_dir() -> PathBuf {
    if let Some(override_dir) = soldr_core::core::EnvKey::SoldrHostSlotPoolDir.get_os() {
        if !override_dir.is_empty() {
            return PathBuf::from(override_dir);
        }
    }
    if let Some(runtime_dir) = soldr_core::core::EnvKey::XdgRuntimeDir.get_os() {
        if !runtime_dir.is_empty() {
            return PathBuf::from(runtime_dir).join("soldr-host-slots");
        }
    }
    let user = soldr_core::core::EnvKey::User
        .var()
        .or_else(|_| soldr_core::core::EnvKey::Logname.var())
        .or_else(|_| soldr_core::core::EnvKey::Username.var())
        .unwrap_or_else(|_| "default".to_string());
    let clean_user: String = user
        .chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() || c == '-' || c == '_' {
                c
            } else {
                '_'
            }
        })
        .collect();
    std::env::temp_dir().join(format!("soldr-host-slots-{clean_user}"))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::Arc;

    #[test]
    fn priority_classes_reserve_headroom_for_interactive_and_gate_builds() {
        assert_eq!(
            AdmissionPriority::parse(Some("high")),
            AdmissionPriority::High
        );
        assert_eq!(
            AdmissionPriority::parse(Some("interactive")),
            AdmissionPriority::High
        );
        assert_eq!(
            AdmissionPriority::parse(Some("gate")),
            AdmissionPriority::High
        );
        assert_eq!(
            AdmissionPriority::parse(Some("background")),
            AdmissionPriority::Background
        );
        assert_eq!(
            AdmissionPriority::parse(Some("low")),
            AdmissionPriority::Background
        );
        assert_eq!(AdmissionPriority::parse(None), AdmissionPriority::Normal);
        assert_eq!(
            AdmissionPriority::parse(Some("unknown")),
            AdmissionPriority::Normal
        );

        assert_eq!(AdmissionPriority::High.effective_cap(8), 8);
        assert_eq!(AdmissionPriority::Normal.effective_cap(8), 8);
        assert_eq!(AdmissionPriority::Background.effective_cap(8), 6);
        assert_eq!(AdmissionPriority::Background.effective_cap(1), 1);
    }

    #[kernal_api::rt::tokio::test(crate = "kernal_api::rt::tokio")]
    async fn multiple_daemons_share_one_host_cap_and_unblock_on_release() {
        let dir = kernal_api::fs::TemporaryDirectory::new().expect("tempdir");
        // Two independent pools simulate two daemons on distinct SOLDR_CACHE_DIRs.
        let daemon_a = Arc::new(HostSlotPool::new(dir.path().to_path_buf(), Some(3)));
        let daemon_b = Arc::new(HostSlotPool::new(dir.path().to_path_buf(), Some(3)));

        let p1 = daemon_a.try_acquire(3).unwrap().expect("slot 1");
        let p2 = daemon_b.try_acquire(3).unwrap().expect("slot 2");
        let p3 = daemon_a.try_acquire(3).unwrap().expect("slot 3");
        // All 3 host slots are held across the two daemons; neither can take a 4th.
        assert!(daemon_a.try_acquire(3).unwrap().is_none());
        assert!(daemon_b.try_acquire(3).unwrap().is_none());

        // A waiter on daemon B must stay pending until daemon A drops a permit.
        let waiter = {
            let daemon_b = Arc::clone(&daemon_b);
            kernal_api::rt::tokio::spawn(async move {
                daemon_b.acquire(|| 3, AdmissionPriority::Normal).await
            })
        };
        kernal_api::rt::tokio::task::yield_now().await;
        assert!(
            !waiter.is_finished(),
            "waiter must block while all host slots are held"
        );

        let freed_idx = p1.slot_index();
        drop(p1);
        let acquired = kernal_api::rt::tokio::time::timeout(Duration::from_secs(2), waiter)
            .await
            .expect("waiter unblocks after release")
            .expect("task ok");
        assert_eq!(acquired.slot_index(), freed_idx);

        drop((p2, p3, acquired));
    }

    #[test]
    fn background_priority_leaves_slots_available_for_interactive_callers() {
        let dir = kernal_api::fs::TemporaryDirectory::new().expect("tempdir");
        let pool = HostSlotPool::new(dir.path().to_path_buf(), None);
        let bg_cap = pool.effective_slots(4, AdmissionPriority::Background);
        assert_eq!(bg_cap, 3);
        let mut bg_permits = Vec::new();
        for _ in 0..bg_cap {
            bg_permits.push(pool.try_acquire(bg_cap).unwrap().expect("bg slot"));
        }
        assert!(
            pool.try_acquire(bg_cap).unwrap().is_none(),
            "background caller must stop at its reserved ceiling"
        );
        let interactive_cap = pool.effective_slots(4, AdmissionPriority::High);
        assert_eq!(interactive_cap, 4);
        let interactive = pool
            .try_acquire(interactive_cap)
            .unwrap()
            .expect("interactive caller takes the reserved 4th slot");
        assert!(interactive.slot_index().is_some());
        drop((interactive, bg_permits));
    }

    /// RED -> GREEN for soldr#5768 (T6-10): when this daemon alone saturates a
    /// 4-slot pool with 64 concurrent waiters for 250 ms, the atomic own-slot
    /// fast path + internal `Notify` performs ZERO extra `open`/`flock` probes
    /// while full and unblocks immediately in O(1) probes when a slot drops.
    #[kernal_api::rt::tokio::test(crate = "kernal_api::rt::tokio")]
    async fn saturated_own_pool_avoids_flock_polling_storm_with_many_waiters() {
        let dir = kernal_api::fs::TemporaryDirectory::new().expect("tempdir");
        let pool = Arc::new(HostSlotPool::new(dir.path().to_path_buf(), Some(4)));
        let mut held = Vec::new();
        for _ in 0..4 {
            held.push(pool.try_acquire(4).unwrap().expect("initial slot"));
        }
        let probes_before = pool.probe_attempts();

        let mut waiters = Vec::new();
        for _ in 0..64 {
            let pool = Arc::clone(&pool);
            waiters.push(kernal_api::rt::tokio::spawn(async move {
                pool.acquire(|| 4, AdmissionPriority::Normal).await
            }));
        }
        kernal_api::rt::tokio::time::sleep(Duration::from_millis(250)).await;
        let probes_while_saturated = pool.probe_attempts() - probes_before;
        assert_eq!(
            probes_while_saturated, 0,
            "64 waiters on a self-saturated pool must make 0 open/flock syscalls, made {probes_while_saturated}"
        );

        // Dropping 1 permit wakes a waiter immediately via Notify with O(1) probes.
        let freed = held.pop().expect("drop 1 slot");
        drop(freed);
        let deadline = Instant::now() + Duration::from_secs(2);
        let mut completed_idx = None;
        while Instant::now() < deadline {
            if let Some(pos) = waiters.iter().position(|w| w.is_finished()) {
                completed_idx = Some(pos);
                break;
            }
            kernal_api::rt::tokio::time::sleep(Duration::from_millis(5)).await;
        }
        let pos = completed_idx.expect("one waiter must acquire the released slot promptly");
        let acquired = waiters.swap_remove(pos).await.expect("waiter ok");
        let probes_for_one_release = pool.probe_attempts() - probes_before;
        assert!(
            probes_for_one_release <= 8,
            "single release should take O(slots) probes, got {probes_for_one_release}"
        );

        for w in waiters {
            w.abort();
            let _ = w.await;
        }
        drop((acquired, held));
    }

    /// RED -> GREEN for soldr#5768 (T6-10): when an EXTERNAL daemon saturates
    /// all 4 slots, 64 concurrent waiters in this daemon serialize filesystem
    /// polling so at most one poller sweeps per `min_poll` tick instead of an
    /// O(waiters * slots) thundering herd.
    #[kernal_api::rt::tokio::test(crate = "kernal_api::rt::tokio")]
    async fn externally_saturated_pool_serializes_fs_polling_across_many_waiters() {
        let dir = kernal_api::fs::TemporaryDirectory::new().expect("tempdir");
        let daemon_a = Arc::new(HostSlotPool::new(dir.path().to_path_buf(), Some(4)));
        let daemon_b = Arc::new(HostSlotPool::new(dir.path().to_path_buf(), Some(4)));
        let mut held_by_a = Vec::new();
        for _ in 0..4 {
            held_by_a.push(daemon_a.try_acquire(4).unwrap().expect("daemon_a slot"));
        }

        let mut waiters = Vec::new();
        for _ in 0..64 {
            let daemon_b = Arc::clone(&daemon_b);
            waiters.push(kernal_api::rt::tokio::spawn(async move {
                daemon_b.acquire(|| 4, AdmissionPriority::Normal).await
            }));
        }
        kernal_api::rt::tokio::time::sleep(Duration::from_millis(200)).await;
        let probes = daemon_b.probe_attempts();
        // Without serialization: 64 waiters * 4 slots * ~13 ticks > 3,000 probes.
        // With single-poller serialization: ~13 sweeps * 4 slots ~= 52 probes.
        assert!(
            probes <= 200,
            "serialized external polling across 64 waiters must stay bounded <= 200 probes, got {probes}"
        );

        // Releasing a slot on daemon_a still unblocks daemon_b promptly.
        held_by_a.pop();
        let deadline = Instant::now() + Duration::from_secs(2);
        let mut completed_idx = None;
        while Instant::now() < deadline {
            if let Some(pos) = waiters.iter().position(|w| w.is_finished()) {
                completed_idx = Some(pos);
                break;
            }
            kernal_api::rt::tokio::time::sleep(Duration::from_millis(5)).await;
        }
        let pos = completed_idx.expect("daemon_b waiter must acquire slot freed by daemon_a");
        let acquired = waiters.swap_remove(pos).await.expect("waiter ok");
        for w in waiters {
            w.abort();
            let _ = w.await;
        }
        drop((acquired, held_by_a));
    }

    /// RED -> GREEN for soldr#5833 (Adv-6.7): a burst of 32 concurrent callers
    /// on an idle 32-slot host pool must acquire every slot on the FIRST
    /// `poll_slot` call without `try_lock()` dropping callers into 15–60 ms
    /// backoff loops.
    #[test]
    fn burst_ramp_up_on_idle_host_never_returns_saturated_under_gate_contention() {
        let dir = kernal_api::fs::TemporaryDirectory::new().expect("tempdir");
        let pool = Arc::new(HostSlotPool::new(dir.path().to_path_buf(), Some(32)));
        let barrier = Arc::new(crate::platform::wait::Barrier::new(32));
        let mut handles = Vec::with_capacity(32);
        for _ in 0..32 {
            let pool = Arc::clone(&pool);
            let barrier = Arc::clone(&barrier);
            handles.push(std::thread::spawn(move || {
                barrier
                    .wait_for(crate::platform::wait::HELPER_JOIN)
                    .expect("barrier");
                pool.poll_slot(32, AdmissionPriority::Normal)
            }));
        }
        let mut acquired = Vec::with_capacity(32);
        for handle in handles {
            let outcome =
                crate::platform::wait::join_for(handle, crate::platform::wait::HELPER_JOIN)
                    .expect("join");
            match outcome {
                PollOutcome::Acquired(permit) => acquired.push(permit),
                other @ (PollOutcome::Saturated | PollOutcome::Unavailable) => panic!(
                    "idle 32-slot burst must acquire immediately on first poll_slot, got {other:?}"
                ),
            }
        }
        assert_eq!(acquired.len(), 32);
        drop(acquired);
    }

    /// RED -> GREEN for soldr#5833 (Adv-6.8): when `own_held == 8` (cap 8) and
    /// a `Background` waiter (cap 6) is queued ahead of a `High` waiter (cap 8),
    /// releasing 1 permit (`own_held` 8 -> 7) must wake the `High` waiter
    /// immediately rather than losing the wakeup to `Background` and stalling
    /// for `OWN_SATURATED_RECHECK` (250 ms).
    #[kernal_api::rt::tokio::test(crate = "kernal_api::rt::tokio")]
    async fn high_priority_waiter_is_not_starved_by_queued_background_waiter() {
        let dir = kernal_api::fs::TemporaryDirectory::new().expect("tempdir");
        let pool = Arc::new(HostSlotPool::new(dir.path().to_path_buf(), Some(8)));
        let mut held = Vec::new();
        for _ in 0..8 {
            held.push(pool.try_acquire(8).unwrap().expect("initial slot"));
        }

        // Enqueue Background waiter first, then High waiter.
        let bg_waiter = {
            let pool = Arc::clone(&pool);
            kernal_api::rt::tokio::spawn(async move {
                pool.acquire(|| 8, AdmissionPriority::Background).await
            })
        };
        kernal_api::rt::tokio::time::sleep(Duration::from_millis(10)).await;
        let high_waiter = {
            let pool = Arc::clone(&pool);
            kernal_api::rt::tokio::spawn(async move {
                pool.acquire(|| 8, AdmissionPriority::High).await
            })
        };
        kernal_api::rt::tokio::time::sleep(Duration::from_millis(10)).await;

        // Release 1 permit (own_held 8 -> 7): Background cannot fit (cap 6),
        // High MUST wake well below OWN_SATURATED_RECHECK (250 ms).
        let started = Instant::now();
        held.pop();
        let high_permit =
            kernal_api::rt::tokio::time::timeout(Duration::from_millis(150), high_waiter)
                .await
                .expect("High waiter must wake promptly without being blocked by Background waiter")
                .expect("high task ok");
        assert!(
            started.elapsed() < Duration::from_millis(150),
            "High waiter stalled {:?}",
            started.elapsed()
        );
        assert!(
            !bg_waiter.is_finished(),
            "Background waiter must still stay capped at 6 while 8 permits are held"
        );
        bg_waiter.abort();
        let _ = bg_waiter.await;
        drop((high_permit, held));
    }

    /// RED -> GREEN for soldr#5833 (Adv-6.8): OS failures creating/locking the
    /// pool directory must fail closed (`PollOutcome::Unavailable`) rather than
    /// returning an unbacked permit that bypasses cross-daemon host caps.
    #[test]
    fn unavailable_pool_dir_fails_closed_instead_of_emitting_unbacked_permit() {
        let dir = kernal_api::fs::TemporaryDirectory::new().expect("tempdir");
        // Point the pool dir at a regular file so `create_dir_all` fails.
        let blocker = dir.path().join("not-a-dir");
        std::fs::write(&blocker, b"file").expect("create blocker");
        let pool = HostSlotPool::new(blocker, Some(4));
        assert!(
            matches!(
                pool.poll_slot(4, AdmissionPriority::Normal),
                PollOutcome::Unavailable
            ),
            "pool error must return PollOutcome::Unavailable, never an unbacked permit"
        );
    }
}
