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
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::Duration;

use kernal_api::platform::fs::OwnedFileLock;

/// Disable the cross-daemon host compile slot pool when set to an explicit off
/// value (`0`, `false`, `no`, `off`). Enabled by default.
pub const HOST_SLOT_POOL_ENV_VAR: &str = "SOLDR_HOST_SLOT_POOL";

/// Override the host-wide slot-lock directory (useful for isolated tests or
/// container-scoped pools).
pub const HOST_SLOT_POOL_DIR_ENV_VAR: &str = "SOLDR_HOST_SLOT_POOL_DIR";

/// Optional explicit cap on concurrent compilers across *all* soldr daemons on
/// this host. When unset, each daemon uses its own live adaptive/configured
/// slot limit as the shared slot-index bound.
pub const HOST_MAX_PARALLEL_COMPILES_ENV_VAR: &str = "SOLDR_HOST_MAX_PARALLEL_COMPILES";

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

/// Shared host-wide slot pool backed by OS file locks in one per-user dir.
#[derive(Debug)]
pub(crate) struct HostSlotPool {
    dir: PathBuf,
    explicit_cap: Option<usize>,
    probe_cursor: AtomicUsize,
}

/// Held host-wide compiler slot; releases the OS file lock immediately on drop.
#[derive(Debug)]
pub(crate) struct HostSlotPermit {
    _lock: Option<OwnedFileLock>,
    slot_index: Option<usize>,
}

impl HostSlotPermit {
    #[cfg(test)]
    pub(crate) fn slot_index(&self) -> Option<usize> {
        self.slot_index
    }
}

impl HostSlotPool {
    /// Construct a pool at an explicit directory and optional explicit cap.
    pub(crate) fn new(dir: PathBuf, explicit_cap: Option<usize>) -> Self {
        Self {
            dir,
            explicit_cap: explicit_cap.filter(|cap| *cap > 0),
            probe_cursor: AtomicUsize::new(0),
        }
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
        fs::create_dir_all(&self.dir)?;
        let start = self.probe_cursor.fetch_add(1, Ordering::Relaxed) % slots;
        for offset in 0..slots {
            let idx = (start + offset) % slots;
            let path = slot_file_path(&self.dir, idx);
            let file = OpenOptions::new()
                .create(true)
                .read(true)
                .write(true)
                .truncate(false)
                .open(&path)?;
            match kernal_api::platform::fs::try_lock_exclusive_owned(file) {
                Ok(lock) => {
                    return Ok(Some(HostSlotPermit {
                        _lock: Some(lock),
                        slot_index: Some(idx),
                    }));
                }
                Err(error) if crate::cache_lib::cargo_lock::lock_is_held(&error) => continue,
                Err(error) => return Err(error),
            }
        }
        Ok(None)
    }

    /// Wait asynchronously for a host slot, re-evaluating `daemon_limit_fn` on
    /// every poll so adaptive limit changes take effect immediately.
    ///
    /// Degrades gracefully (returns an unbacked permit after logging a warning)
    /// if the pool directory cannot be accessed, so a read-only temp dir or
    /// container restriction never breaks builds.
    /// One non-blocking attempt for a host slot. `None` means every slot is
    /// busy; a pool that cannot be opened yields an unbacked permit so builds
    /// proceed on daemon-local admission alone.
    pub(crate) fn poll_slot(
        &self,
        daemon_limit: usize,
        priority: AdmissionPriority,
    ) -> Option<HostSlotPermit> {
        match self.try_acquire(self.effective_slots(daemon_limit, priority)) {
            Ok(permit) => permit,
            Err(error) => {
                kernal_api::log::tracing::warn!(
                    dir = %self.dir.display(),
                    %error,
                    "host slot pool unavailable; proceeding with daemon-local admission"
                );
                Some(HostSlotPermit {
                    _lock: None,
                    slot_index: None,
                })
            }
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
        let (min_ms, max_ms) = priority.poll_bounds();
        let mut backoff_ms = min_ms;
        loop {
            let slots = self.effective_slots(daemon_limit_fn(), priority);
            match self.try_acquire(slots) {
                Ok(Some(permit)) => return permit,
                Ok(None) => {
                    kernal_api::rt::tokio::time::sleep(Duration::from_millis(backoff_ms)).await;
                    backoff_ms = (backoff_ms * 2).min(max_ms);
                }
                Err(error) => {
                    kernal_api::log::tracing::warn!(
                        dir = %self.dir.display(),
                        %error,
                        "host slot pool unavailable; proceeding with daemon-local admission"
                    );
                    return HostSlotPermit {
                        _lock: None,
                        slot_index: None,
                    };
                }
            }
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
}
