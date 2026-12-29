//! Linux PSI + cgroup `memory.high` -> zccache eviction + mimalloc purge
//! controller (soldr#4704).
//!
//! Runs on a 2-second cadence matching [`crate::daemon::rss_ceiling::RSS_SAMPLE_INTERVAL`].
//! When host/cgroup memory pressure rises (`memory.some >= 2.0`) or effective
//! cgroup/host memory headroom drops below 15%, this controller dynamically
//! lowers the embedded zccache RAM budget via `set_max_memory_bytes()` (shedding
//! cold state while keeping the active compiling repo hot) and triggers a forced
//! mimalloc purge (`purge_all(true)` -> `madvise(MADV_DONTNEED)`). Once pressure
//! subsides with hysteresis (`memory.some < 1.0` and headroom >= 25%), it
//! restores the normal budget.

use std::sync::Arc;
use std::time::Duration;

use soldr_platform::host::pressure::{
    HostPressure, MemoryBoundary, MemoryHeadroom, Pressure, PressureSampler,
};

use crate::adaptive_admission::{
    abundant_unbounded_memory_for, ABUNDANT_MEMORY_PSI_FULL_THRESHOLD,
};
use crate::daemon::maintenance::ShutdownSignal;
use crate::zccache_embedded::{SoldrZccacheService, DEFAULT_ZCCACHE_MAX_MEMORY_BYTES};

/// 2-second sampling cadence matching `rss_ceiling::RSS_SAMPLE_INTERVAL`.
pub const PSI_TICK_INTERVAL: Duration = Duration::from_secs(2);

/// Floor zccache RAM budget under memory pressure (64 MiB), keeping the
/// currently compiling repo's hot entries resident while evicting cold entries.
pub const PRESSURE_ZCCACHE_MIN_MEMORY_BYTES: u64 = 64 * 1024 * 1024;

/// Trigger threshold on Linux PSI `memory.some` avg10 (%).
pub const PSI_MEMORY_SOME_TRIGGER: f64 = 2.0;

/// Relief threshold on Linux PSI `memory.some` avg10 (%) for hysteresis.
pub const PSI_MEMORY_SOME_RELIEF: f64 = 1.0;

/// Trigger threshold on effective available memory ratio (`available / limit`).
pub const HEADROOM_LOW_RATIO: f64 = 0.15;

/// Relief threshold on effective available memory ratio for hysteresis.
pub const HEADROOM_RELIEF_RATIO: f64 = 0.25;

/// Relief threshold on sustained `memory.full` avg10 (%) when the
/// writeback-PSI filter is active on an unbounded host with abundant free RAM.
pub const ABUNDANT_PSI_MEMORY_FULL_RELIEF: f64 = 1.0;

/// Normalized inputs extracted from [`HostPressure`] or [`MemoryHeadroom`]
/// (pure so unit tests can inject synthetic PSI / cgroup headroom without
/// touching `/proc`).
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct PsiMemorySample {
    /// Memory PSI (`None` when `/proc/pressure/memory` is unavailable).
    pub memory_psi: Option<Pressure>,
    pub available_bytes: Option<u64>,
    pub effective_limit_bytes: Option<u64>,
    pub memory_boundary: MemoryBoundary,
}

impl PsiMemorySample {
    #[must_use]
    pub fn from_host_pressure(sample: &HostPressure) -> Self {
        Self {
            memory_psi: sample.memory,
            available_bytes: sample.available_bytes,
            effective_limit_bytes: sample.effective_memory_limit_bytes,
            memory_boundary: sample.memory_boundary,
        }
    }

    /// Construct a fallback sample directly from immediate memory headroom and
    /// optional memory PSI when full CPU+PSI sampling is unavailable
    /// (soldr#5833, Adv-6.10).
    #[must_use]
    pub fn from_headroom(headroom: MemoryHeadroom, memory_psi: Option<Pressure>) -> Self {
        Self {
            memory_psi,
            available_bytes: headroom.available_bytes,
            effective_limit_bytes: headroom.effective_memory_limit_bytes,
            memory_boundary: headroom.memory_boundary,
        }
    }

    #[must_use]
    pub fn available_ratio(&self) -> Option<f64> {
        let avail = self.available_bytes?;
        let limit = self.effective_limit_bytes.filter(|&limit| limit > 0)?;
        Some((avail as f64) / (limit as f64))
    }
}

/// Decision emitted by [`PsiMemoryController::evaluate`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PsiMemoryAction {
    /// No budget change needed.
    Hold,
    /// Lower zccache budget to `new_budget_bytes` and purge mimalloc pages.
    ShrinkAndPurge { new_budget_bytes: u64 },
    /// Pressure subsided; restore zccache budget to `new_budget_bytes`.
    Restore { new_budget_bytes: u64 },
}

/// Pure hysteresis state machine governing dynamic zccache memory bounds.
#[derive(Debug, Clone)]
pub struct PsiMemoryController {
    base_budget_bytes: u64,
    min_budget_bytes: u64,
    current_budget_bytes: u64,
    under_pressure: bool,
    purge_count: u64,
}

impl PsiMemoryController {
    #[must_use]
    pub fn new(base_budget_bytes: u64) -> Self {
        let min_budget_bytes = PRESSURE_ZCCACHE_MIN_MEMORY_BYTES.min(base_budget_bytes);
        Self {
            base_budget_bytes,
            min_budget_bytes,
            current_budget_bytes: base_budget_bytes,
            under_pressure: false,
            purge_count: 0,
        }
    }

    #[must_use]
    pub fn current_budget_bytes(&self) -> u64 {
        self.current_budget_bytes
    }

    #[must_use]
    pub fn under_pressure(&self) -> bool {
        self.under_pressure
    }

    #[must_use]
    pub fn purge_count(&self) -> u64 {
        self.purge_count
    }

    /// Evaluate one PSI + cgroup headroom sample and return the required action.
    ///
    /// Applies the shared writeback-PSI filter (soldr#5833, Adv-6.11): when no
    /// binding cgroup memory cap applies and `MemAvailable >= 25%` of host RAM,
    /// dirty-page writeback `memory.some` spikes do NOT thrash zccache RAM or
    /// trigger `MADV_DONTNEED` storms — only sustained `memory.full >= 5%` does.
    /// When PSI is absent (`memory_psi == None`, Adv-6.10), memory headroom
    /// protection (`< 15%`) remains fully active.
    pub fn evaluate(&mut self, sample: PsiMemorySample) -> PsiMemoryAction {
        let ratio = sample.available_ratio();
        let abundant_unbounded = abundant_unbounded_memory_for(
            sample.memory_boundary,
            sample.available_bytes,
            sample.effective_limit_bytes,
        );
        let psi_high = match sample.memory_psi {
            Some(psi) if abundant_unbounded => psi.full >= ABUNDANT_MEMORY_PSI_FULL_THRESHOLD,
            Some(psi) => psi.some >= PSI_MEMORY_SOME_TRIGGER,
            None => false,
        };
        let headroom_low = ratio.is_some_and(|r| r < HEADROOM_LOW_RATIO);

        if psi_high || headroom_low {
            self.under_pressure = true;
            let next_budget = (self.current_budget_bytes / 2).max(self.min_budget_bytes);
            self.current_budget_bytes = next_budget;
            self.purge_count = self.purge_count.saturating_add(1);
            return PsiMemoryAction::ShrinkAndPurge {
                new_budget_bytes: next_budget,
            };
        }

        let psi_clear = match sample.memory_psi {
            Some(psi) if abundant_unbounded => psi.full < ABUNDANT_PSI_MEMORY_FULL_RELIEF,
            Some(psi) => psi.some < PSI_MEMORY_SOME_RELIEF,
            None => true,
        };
        let headroom_clear = ratio.is_none_or(|r| r >= HEADROOM_RELIEF_RATIO);
        if self.under_pressure && psi_clear && headroom_clear {
            self.under_pressure = false;
            self.current_budget_bytes = self.base_budget_bytes;
            return PsiMemoryAction::Restore {
                new_budget_bytes: self.base_budget_bytes,
            };
        }

        PsiMemoryAction::Hold
    }
}

/// Apply one evaluated [`PsiMemoryAction`] against injectable budget/purge
/// hooks (separated so tests can verify both the real mimalloc purge and
/// deterministic action transitions).
pub fn apply_action(
    action: PsiMemoryAction,
    set_budget: impl FnMut(u64),
    purge_allocator: impl FnMut(),
) {
    apply_action_with_kv(action, set_budget, || None, purge_allocator);
}

/// Apply one evaluated [`PsiMemoryAction`] with per-repo Fjall shard eviction
/// (`FjallMetadataStore::evict_coldest_repo_shard`) alongside
/// `set_max_memory_bytes()` and `mimalloc_pprof::purge_all(true)`.
pub fn apply_action_with_kv(
    action: PsiMemoryAction,
    mut set_budget: impl FnMut(u64),
    mut evict_coldest_kv_shard: impl FnMut() -> Option<String>,
    mut purge_allocator: impl FnMut(),
) -> Option<String> {
    match action {
        PsiMemoryAction::Hold => None,
        PsiMemoryAction::ShrinkAndPurge { new_budget_bytes } => {
            set_budget(new_budget_bytes);
            let evicted = evict_coldest_kv_shard();
            purge_allocator();
            evicted
        }
        PsiMemoryAction::Restore { new_budget_bytes } => {
            set_budget(new_budget_bytes);
            None
        }
    }
}

/// Trigger mimalloc's forced collection + OS page purge (`madvise(MADV_DONTNEED)`
/// on Linux) through the vendored `zccache::mimalloc_pprof` binding.
pub fn purge_mimalloc_pages() {
    let _report = zccache::mimalloc_pprof::purge_all(true);
}

fn sample_for_guard(sampler: &mut PressureSampler) -> Option<PsiMemorySample> {
    if let Some(pressure) = sampler.sample() {
        return Some(PsiMemorySample::from_host_pressure(&pressure));
    }
    // soldr#5833 (Adv-6.10): even if full CPU+PSI sampling is unavailable,
    // still evaluate immediate memory headroom so low-RAM / cgroup-OOM
    // conditions always shed cache RAM.
    let headroom = PressureSampler::sample_memory_headroom();
    let memory_psi = PressureSampler::sample_memory_pressure();
    if headroom.available_bytes.is_none() && memory_psi.is_none() {
        return None;
    }
    Some(PsiMemorySample::from_headroom(headroom, memory_psi))
}

fn evaluate_and_apply_tick(
    controller: &mut PsiMemoryController,
    compile_service: &SoldrZccacheService,
    sample: PsiMemorySample,
) {
    let action = controller.evaluate(sample);
    if action != PsiMemoryAction::Hold {
        kernal_api::log::tracing::info!(
            ?action,
            psi_memory_some = sample.memory_psi.map(|p| p.some),
            psi_memory_full = sample.memory_psi.map(|p| p.full),
            available_ratio = sample.available_ratio(),
            cgroup_capped = sample.memory_boundary.is_cgroup_capped(),
            "psi_memory_guard adjusting zccache RAM budget (soldr#4704)"
        );
    }
    let evicted = apply_action_with_kv(
        action,
        |budget| compile_service.set_max_memory_bytes(budget),
        || compile_service.evict_coldest_kv_shard(None),
        purge_mimalloc_pages,
    );
    if let Some(repo) = evicted {
        kernal_api::log::tracing::info!(
            evicted_repo = %repo,
            "psi_memory_guard evicted coldest Fjall repo shard (soldr#4705)"
        );
    }
}

/// Long-running daemon task polling Linux PSI + cgroup headroom every 2s.
/// Exits immediately on non-Linux hosts where `PressureSampler` is unsupported.
pub async fn run_loop(compile_service: Arc<SoldrZccacheService>, shutdown: Arc<ShutdownSignal>) {
    if !PressureSampler::supported() {
        return;
    }
    let mut sampler = PressureSampler::primed();
    let mut controller = PsiMemoryController::new(DEFAULT_ZCCACHE_MAX_MEMORY_BYTES);
    let mut interval = kernal_api::rt::tokio::time::interval(PSI_TICK_INTERVAL);
    interval.set_missed_tick_behavior(kernal_api::rt::tokio::time::MissedTickBehavior::Skip);
    interval.tick().await;

    loop {
        kernal_api::rt::tokio::select! {
            _ = shutdown.wait() => break,
            _ = interval.tick() => {}
        }
        if shutdown.is_requested() {
            break;
        }
        if let Some(sample) = sample_for_guard(&mut sampler) {
            evaluate_and_apply_tick(&mut controller, &compile_service, sample);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const GIB: u64 = 1024 * 1024 * 1024;
    const MIB: u64 = 1024 * 1024;

    #[test]
    fn psi_and_headroom_breach_shrinks_budget_triggers_purge_and_restores_on_relief() {
        let base = 384 * MIB;
        let mut controller = PsiMemoryController::new(base);
        let mut applied_budgets = Vec::new();
        let mut purges = 0_u32;

        let cgroup_16g = MemoryBoundary::CgroupCapped {
            limit_bytes: 16 * GIB,
            headroom_bytes: Some(8 * GIB),
        };
        let cgroup_1g = MemoryBoundary::CgroupCapped {
            limit_bytes: GIB,
            headroom_bytes: Some(100 * MIB),
        };

        // Healthy baseline -> Hold.
        let action = controller.evaluate(PsiMemorySample {
            memory_psi: Some(Pressure {
                some: 0.2,
                full: 0.0,
            }),
            available_bytes: Some(8 * GIB),
            effective_limit_bytes: Some(16 * GIB),
            memory_boundary: cgroup_16g,
        });
        assert_eq!(action, PsiMemoryAction::Hold);
        assert_eq!(controller.current_budget_bytes(), base);

        // Synthetic cgroup PSI breach (memory.some >= 2.0) -> shrink to 192 MiB + purge.
        let action = controller.evaluate(PsiMemorySample {
            memory_psi: Some(Pressure {
                some: 2.5,
                full: 0.0,
            }),
            available_bytes: Some(8 * GIB),
            effective_limit_bytes: Some(16 * GIB),
            memory_boundary: cgroup_16g,
        });
        assert_eq!(
            action,
            PsiMemoryAction::ShrinkAndPurge {
                new_budget_bytes: 192 * MIB
            }
        );
        apply_action(action, |b| applied_budgets.push(b), || purges += 1);
        assert_eq!(applied_budgets, vec![192 * MIB]);
        assert_eq!(purges, 1);

        // Synthetic cgroup headroom breach (< 15%) -> further shrink to 96 MiB + purge.
        let action = controller.evaluate(PsiMemorySample {
            memory_psi: Some(Pressure {
                some: 0.5,
                full: 0.0,
            }),
            available_bytes: Some(100 * MIB),
            effective_limit_bytes: Some(GIB),
            memory_boundary: cgroup_1g,
        });
        assert_eq!(
            action,
            PsiMemoryAction::ShrinkAndPurge {
                new_budget_bytes: 96 * MIB
            }
        );
        apply_action(action, |b| applied_budgets.push(b), || purges += 1);
        assert_eq!(purges, 2);

        // Hysteresis band (headroom 20% < 25% relief) -> Hold (no flapping).
        let action = controller.evaluate(PsiMemorySample {
            memory_psi: Some(Pressure {
                some: 0.4,
                full: 0.0,
            }),
            available_bytes: Some(200 * MIB),
            effective_limit_bytes: Some(GIB),
            memory_boundary: cgroup_1g,
        });
        assert_eq!(action, PsiMemoryAction::Hold);
        assert!(controller.under_pressure());

        // Full relief (PSI < 1.0 and headroom >= 25%) -> Restore to 384 MiB.
        let action = controller.evaluate(PsiMemorySample {
            memory_psi: Some(Pressure {
                some: 0.1,
                full: 0.0,
            }),
            available_bytes: Some(512 * MIB),
            effective_limit_bytes: Some(GIB),
            memory_boundary: cgroup_1g,
        });
        assert_eq!(
            action,
            PsiMemoryAction::Restore {
                new_budget_bytes: base
            }
        );
        apply_action(action, |b| applied_budgets.push(b), || purges += 1);
        assert_eq!(applied_budgets, vec![192 * MIB, 96 * MIB, base]);
        assert_eq!(purges, 2, "restore must not trigger extra purge");
        assert!(!controller.under_pressure());

        // Verify the real mimalloc purge call executes cleanly without panic.
        purge_mimalloc_pages();
    }

    #[test]
    fn psi_pressure_evicts_coldest_fjall_repo_shard_while_keeping_active_repo_hot() {
        let tmp = kernal_api::fs::TemporaryDirectory::new().expect("tempdir");
        let store =
            zccache::core::kv_store::FjallMetadataStore::open_default(&tmp.path().join("kv"))
                .expect("open Fjall KV store");
        store
            .put_depgraph_entry("github.com/forge-ci/cold-repo", b"k1", b"cold-val")
            .unwrap();
        store
            .put_depgraph_entry("github.com/forge-ci/active-repo", b"k2", b"hot-val")
            .unwrap();
        assert!(store.is_repo_resident("github.com/forge-ci/cold-repo"));
        assert!(store.is_repo_resident("github.com/forge-ci/active-repo"));

        let mut controller = PsiMemoryController::new(384 * MIB);
        let action = controller.evaluate(PsiMemorySample {
            memory_psi: Some(Pressure {
                some: 3.5,
                full: 0.0,
            }),
            available_bytes: Some(100 * MIB),
            effective_limit_bytes: Some(GIB),
            memory_boundary: MemoryBoundary::CgroupCapped {
                limit_bytes: GIB,
                headroom_bytes: Some(100 * MIB),
            },
        });
        let mut new_budget = None;
        let mut purged = false;
        let evicted = apply_action_with_kv(
            action,
            |b| new_budget = Some(b),
            || store.evict_coldest_repo_shard(Some("github.com/forge-ci/active-repo")),
            || purged = true,
        );
        assert_eq!(new_budget, Some(192 * MIB));
        assert!(purged);
        assert_eq!(evicted.as_deref(), Some("github.com/forge-ci/cold-repo"));
        assert!(
            !store.is_repo_resident("github.com/forge-ci/cold-repo"),
            "cold repo shard must be evicted from daemon RAM under PSI pressure"
        );
        assert!(
            store.is_repo_resident("github.com/forge-ci/active-repo"),
            "active compiling repo shard must stay resident in daemon RAM"
        );
    }

    /// RED -> GREEN for soldr#5833 (Adv-6.11): on an unbounded host with 200 GiB
    /// free of 256 GiB, dirty-page writeback spiking `memory.some` to 12%
    /// (`memory.full = 1.5% < 5%`) must NOT thrash zccache RAM or trigger
    /// `MADV_DONTNEED`, whereas severe `memory.full >= 5%` still shrinks.
    #[test]
    fn writeback_psi_filter_prevents_unbounded_host_ram_thrashing() {
        let base = 384 * MIB;
        let mut controller = PsiMemoryController::new(base);
        let writeback_action = controller.evaluate(PsiMemorySample {
            memory_psi: Some(Pressure {
                some: 12.0,
                full: 1.5,
            }),
            available_bytes: Some(200 * GIB),
            effective_limit_bytes: Some(256 * GIB),
            memory_boundary: MemoryBoundary::UnboundedHost,
        });
        assert_eq!(
            writeback_action,
            PsiMemoryAction::Hold,
            "writeback-only memory.some spike on an unbounded 200 GiB-free host must Hold"
        );
        assert_eq!(controller.current_budget_bytes(), base);
        assert_eq!(controller.purge_count(), 0);

        // Severe sustained full stall (>= 5%) still shrinks and purges.
        let severe_action = controller.evaluate(PsiMemorySample {
            memory_psi: Some(Pressure {
                some: 15.0,
                full: 5.5,
            }),
            available_bytes: Some(200 * GIB),
            effective_limit_bytes: Some(256 * GIB),
            memory_boundary: MemoryBoundary::UnboundedHost,
        });
        assert_eq!(
            severe_action,
            PsiMemoryAction::ShrinkAndPurge {
                new_budget_bytes: 192 * MIB
            }
        );
    }

    /// RED -> GREEN for soldr#5833 (Adv-6.10): when `/proc/pressure/memory` is
    /// absent (`memory_psi: None`), low memory headroom (< 15%) still triggers
    /// `ShrinkAndPurge` and restores once headroom recovers (>= 25%).
    #[test]
    fn missing_psi_still_enforces_memory_headroom_shrink_and_restore() {
        let base = 384 * MIB;
        let mut controller = PsiMemoryController::new(base);
        let low = controller.evaluate(PsiMemorySample {
            memory_psi: None,
            available_bytes: Some(100 * MIB),
            effective_limit_bytes: Some(GIB),
            memory_boundary: MemoryBoundary::UnboundedHost,
        });
        assert_eq!(
            low,
            PsiMemoryAction::ShrinkAndPurge {
                new_budget_bytes: 192 * MIB
            }
        );
        let recovered = controller.evaluate(PsiMemorySample {
            memory_psi: None,
            available_bytes: Some(512 * MIB),
            effective_limit_bytes: Some(GIB),
            memory_boundary: MemoryBoundary::UnboundedHost,
        });
        assert_eq!(
            recovered,
            PsiMemoryAction::Restore {
                new_budget_bytes: base
            }
        );
    }
}
