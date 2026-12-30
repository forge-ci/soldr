//! Shared compiler capacity for cache misses and resident compiler processes.
use crate::adaptive_admission::{
    capacity::{Capacity, Demand, Permit, WaiterTicket},
    codegen_cost, compile_cost, metadata_only, Target,
};
use crate::amalgamation::ExclusivePolicy;
use crate::host_slot_pool::{AdmissionPriority, HostSlotPermit, HostSlotPool, PollOutcome};
use std::future::Future;
use std::pin::Pin;
use std::sync::Arc;

use zccache::embedded::{
    HostAdmissionClassifier, HostAdmissionError, HostAdmissionPermit, HostCompilerRequest,
};

/// The daemon-owned capacity shared by cache-miss compilers and resident work.
#[derive(Debug)]
pub(crate) struct ResidentCompileAdmission {
    capacity: Arc<Capacity>,
    /// soldr#4332: optional host-wide compile slot pool shared across all
    /// daemons for the same user/host so isolated roots cannot oversubscribe.
    host_pool: Option<Arc<HostSlotPool>>,
    /// soldr#4452: exclusive resource gate restricted to real C/C++
    /// amalgamations under memory pressure, with emergency off switch.
    exclusive_policy: ExclusivePolicy,
    /// soldr#3152 shadow mode: where each admitted Rust compile's estimated
    /// peak memory is logged. `None` disables the log.
    estimate_log: Option<std::path::PathBuf>,
    /// soldr#3152 step 4: each unit's remembered peak, logged in shadow mode.
    unit_history: Option<crate::daemon::unit_memory_history::UnitMemoryHistory>,
}

/// Combined daemon-local + host-wide compiler permit; both release on drop.
#[derive(Debug)]
pub(crate) struct CompileAdmissionGuard {
    pub(crate) permit: Permit,
    _host_slot: Option<HostSlotPermit>,
}

impl CompileAdmissionGuard {
    #[cfg(test)]
    pub(crate) fn units(&self) -> usize {
        self.permit.units
    }
}

impl ResidentCompileAdmission {
    #[cfg(test)]
    pub(crate) fn new(max: usize) -> Self {
        Self::with_target(Target {
            floor: max,
            ceiling: max,
            memory: Default::default(),
            logical_cpus: 16,
        })
    }

    pub(crate) fn with_target(target: Target) -> Self {
        let capacity = Arc::new(Capacity::new(target));
        Capacity::start_sampling(&capacity);
        Self {
            capacity,
            host_pool: None,
            exclusive_policy: ExclusivePolicy::default(),
            estimate_log: None,
            unit_history: None,
        }
    }

    /// Construct the daemon's live compile admission policy with host-wide
    /// slot pooling (soldr#4332), memory-gated exclusive policy (soldr#4452),
    /// opt-in shadow memory logging (soldr#5768 T6-6), and unit history wired
    /// from `paths`.
    pub(crate) fn for_daemon(
        target: Target,
        paths: &crate::core::SoldrPaths,
        unit_history: crate::daemon::unit_memory_history::UnitMemoryHistory,
    ) -> Self {
        let mut admission = Self::with_target(target)
            .with_host_pool_from_env()
            .with_exclusive_policy(ExclusivePolicy::from_env_and_config(paths))
            .with_unit_history(unit_history);
        if crate::memory_estimate::estimate_log_enabled() {
            admission =
                admission.with_estimate_log(crate::memory_estimate::estimate_log_path(paths));
        }
        admission
    }

    /// Override the exclusive-gate policy (soldr#4452).
    #[must_use]
    pub(crate) fn with_exclusive_policy(mut self, policy: ExclusivePolicy) -> Self {
        self.exclusive_policy = policy;
        self
    }

    /// Attach the default host-wide slot pool (soldr#4332), unless disabled via
    /// `SOLDR_HOST_SLOT_POOL=off`.
    #[must_use]
    pub(crate) fn with_host_pool_from_env(mut self) -> Self {
        self.host_pool = HostSlotPool::from_env().map(Arc::new);
        self
    }

    /// Attach an explicit host-wide slot pool (used by tests).
    #[cfg(test)]
    #[must_use]
    pub(crate) fn with_host_pool(mut self, pool: Arc<HostSlotPool>) -> Self {
        self.host_pool = Some(pool);
        self
    }

    pub(crate) fn adaptive_status(
        &self,
    ) -> Option<crate::core::wire::proto::WireAdaptiveAdmission> {
        self.capacity.status()
    }

    /// Log a shadow-mode memory estimate for every compile this classifies
    /// (soldr#3152). Admission decisions are unchanged.
    /// Include each unit's remembered peak in the shadow estimate rows.
    #[must_use]
    pub(crate) fn with_unit_history(
        mut self,
        history: crate::daemon::unit_memory_history::UnitMemoryHistory,
    ) -> Self {
        self.unit_history = Some(history);
        self
    }

    #[must_use]
    pub(crate) fn with_estimate_log(mut self, log: std::path::PathBuf) -> Self {
        self.estimate_log = Some(log);
        self
    }

    #[cfg(test)]
    pub(crate) async fn acquire_compiler(
        &self,
    ) -> Result<CompileAdmissionGuard, HostAdmissionError> {
        self.acquire_compiler_with_priority(false).await
    }

    #[cfg(test)]
    pub(crate) async fn acquire_compiler_with_priority(
        &self,
        lint: bool,
    ) -> Result<CompileAdmissionGuard, HostAdmissionError> {
        let priority = if lint {
            AdmissionPriority::High
        } else {
            AdmissionPriority::Normal
        };
        self.acquire_weighted(1, false, 2, priority, None, lint)
            .await
    }

    /// Reserve whole slots while leaving at least one floor slot for compilers.
    pub(crate) async fn acquire_resident(
        &self,
        permits: u32,
        lint: bool,
    ) -> Result<(u32, Option<ResidentPermit>), ResidentCapacityError> {
        let max = self.capacity.target.floor;
        if permits == 0 {
            return Err(ResidentCapacityError::Zero);
        }
        if permits == 1 && max == 1 {
            // Rank the launch, then release the slot so a resident process
            // can start a nested compiler on a one-slot daemon (soldr#4218).
            let units = self.capacity.units_per_slot();
            drop(
                self.capacity
                    .acquire_for_session_with_priority(units, false, None, lint)
                    .await,
            );
            return Ok((0, None));
        }
        if permits as usize >= max {
            return Err(ResidentCapacityError::ExhaustsCompilerCapacity {
                requested: permits,
                max,
            });
        }
        let permit = self
            .capacity
            .acquire_for_session_with_priority(
                permits as usize * self.capacity.units_per_slot(),
                true,
                None,
                lint,
            )
            .await;
        Ok((permits, Some(ResidentPermit { _permit: permit })))
    }

    /// The unit's share of the available memory, in units of the whole
    /// ceiling. [`Demand`] turns it into units of the limit in force, so the
    /// share stays the same as the CPU budget grows (soldr#5284). Metadata is
    /// discounted only if it fits within half a slot's share.
    fn weight_for_args(&self, weighable: bool, args: &[String]) -> u32 {
        if !weighable {
            return 1;
        }
        let memory_units = u32::try_from(self.capacity.ceiling_units()).unwrap_or(u32::MAX);
        let unit_key = crate::memory_estimate::unit_key(args);
        let remembered = match (self.unit_history.as_ref(), unit_key.as_deref()) {
            // soldr#3686: right after a restart, wait (bounded) for the warm
            // load so the trusted history is not answered from an empty map.
            (Some(history), Some(key)) => history
                .lookup_after_load(key, crate::daemon::unit_memory_history::ADMISSION_LOAD_WAIT),
            _ => None,
        };
        if crate::history_admission::is_trusted(remembered) {
            if crate::history_admission::worth_probing(remembered) {
                let available = soldr_platform::host::resources::effective_available_memory_bytes();
                crate::history_admission::history_weight(remembered, available, memory_units)
                    .unwrap_or(memory_units)
            } else {
                1
            }
        } else if crate::amalgamation::cold_start_requires_full_width(args) {
            let available = soldr_platform::host::resources::effective_available_memory_bytes();
            crate::history_admission::cold_start_weight(available, memory_units)
        } else {
            1
        }
    }

    async fn acquire_weighted(
        &self,
        weight: u32,
        metadata: bool,
        codegen: usize,
        priority: AdmissionPriority,
        session: Option<&str>,
        lint: bool,
    ) -> Result<CompileAdmissionGuard, HostAdmissionError> {
        let codegen = crate::adaptive_admission::cap_codegen_at_low_limit(
            codegen,
            self.capacity.current_limit(),
            self.capacity.units_per_slot(),
        );
        let cpu = compile_cost(metadata, self.capacity.target.adaptive(), codegen);
        let demand = Demand::compile(cpu, weight);
        let units = self.capacity.units_for(demand);
        crate::admission_progress::queued(units.div_ceil(self.capacity.units_per_slot()) as u32);
        let host_pool = self.host_pool.as_ref();
        let (mut permit, host_slot) = acquire_budget_then_host_with_wait(
            &self.capacity,
            demand,
            session,
            lint,
            |limit| match host_pool {
                None => Some(None),
                Some(pool) => match pool.poll_slot(limit, priority) {
                    PollOutcome::Acquired(permit) => Some(Some(permit)),
                    PollOutcome::Saturated | PollOutcome::Unavailable => None,
                },
            },
            |limit, backoff| async move {
                match host_pool {
                    Some(pool) => pool.wait_for_retry(limit, priority, backoff).await,
                    None => kernal_api::rt::tokio::time::sleep(backoff).await,
                }
            },
            HostSlotPool::poll_interval(priority),
        )
        .await;
        permit.request = crate::admission_progress::acquired(
            permit.units,
            self.capacity.units_per_slot(),
            permit.full_width,
        );
        Ok(CompileAdmissionGuard {
            permit,
            _host_slot: host_slot,
        })
    }

    #[cfg(test)]
    fn available_permits(&self) -> usize {
        self.capacity.available_permits()
    }

    fn evaluate_exclusive(
        &self,
        request: &HostCompilerRequest<'_>,
        available_bytes: Option<u64>,
    ) -> bool {
        let gate_enabled = self.exclusive_policy.enabled
            && crate::amalgamation::exclusive_gate_enabled(
                request.env_value(crate::amalgamation::EXCLUSIVE_GATE_ENV_VAR),
            );
        let is_c_amalgamation = crate::amalgamation::is_c_amalgamation_request(
            request.family(),
            request.args(),
            request.source(),
        );
        let exclusive = crate::amalgamation::needs_exclusive(
            is_c_amalgamation,
            available_bytes,
            self.exclusive_policy.below_available_bytes,
            gate_enabled,
        );
        if let Some(log) = &self.estimate_log {
            crate::memory_estimate::shadow_with_history(
                log,
                request.family() == zccache::compiler::CompilerFamily::Rustc,
                request.args(),
                exclusive,
                self.unit_history.as_ref(),
            );
        }
        exclusive
    }
}

impl HostAdmissionClassifier for ResidentCompileAdmission {
    fn requires_exclusive(
        &self,
        request: &HostCompilerRequest<'_>,
    ) -> Result<bool, HostAdmissionError> {
        Ok(self.evaluate_exclusive(
            request,
            soldr_platform::host::resources::effective_available_memory_bytes(),
        ))
    }

    fn decide_exclusive(
        &self,
        request: &HostCompilerRequest<'_>,
        _built_in: bool,
    ) -> Result<Option<bool>, HostAdmissionError> {
        // soldr#4452: override zccache's unconditional built-in predicate so
        // Rust crates (including zccache/zccache_cli_core/zccache_daemon_core)
        // are NEVER exclusive, and real C/C++ amalgamations take the exclusive
        // gate only when effective available memory is below the configured
        // floor and SOLDR_EXCLUSIVE_GATE is not off.
        Ok(Some(self.evaluate_exclusive(
            request,
            soldr_platform::host::resources::effective_available_memory_bytes(),
        )))
    }

    fn acquire<'a>(
        &'a self,
        request: HostCompilerRequest<'a>,
    ) -> Pin<Box<dyn Future<Output = Result<HostAdmissionPermit, HostAdmissionError>> + Send + 'a>>
    {
        let rust =
            request.family() == zccache::compiler::CompilerFamily::Rustc && !request.is_exclusive();
        let args = request.args();
        let weight = self.weight_for_args(rust, args);
        let metadata = rust && metadata_only(args);
        let target = self.capacity.target;
        let codegen = if target.adaptive() && rust && !metadata {
            codegen_cost(args, target.logical_cpus)
        } else {
            2
        };
        let lint = request.host_admission_class() == Some(crate::core::lint_priority::HOST_CLASS);
        let mut priority = AdmissionPriority::resolve(
            request.env_value(crate::host_slot_pool::ADMISSION_PRIORITY_ENV_VAR),
        );
        if lint && priority == AdmissionPriority::Normal {
            priority = AdmissionPriority::High;
        }
        let session = request
            .env_value(crate::core::EnvKey::SoldrBuildSessionId.name())
            .map(str::to_owned);
        Box::pin(async move {
            let mut guard = self
                .acquire_weighted(
                    weight,
                    metadata,
                    codegen,
                    priority,
                    session.as_deref(),
                    lint,
                )
                .await?;
            if rust
                && request.env_value(crate::core::EnvKey::ZccacheFrontendJobs.name())
                    == Some("adaptive")
            {
                let key = crate::memory_estimate::unit_key(args);
                let history = key
                    .as_deref()
                    .and_then(|key| self.unit_history.as_ref()?.lookup(key));
                return Ok(HostAdmissionPermit::with_frontend_budget(move || {
                    crate::frontend_budget::select(&mut guard, key.as_deref(), history)
                }));
            }
            Ok(HostAdmissionPermit::new(guard))
        })
    }
}

/// A resident lease's slots; releases them (and their accounting) on drop.
#[derive(Debug)]
pub struct ResidentPermit {
    _permit: Permit,
}

#[derive(Debug, thiserror::Error)]
pub(crate) enum ResidentCapacityError {
    #[error("resident capacity requires at least one permit")]
    Zero,
    #[error(
        "resident capacity reservation of {requested} permits would leave no compiler slot (maximum capacity is {max})"
    )]
    ExhaustsCompilerCapacity { requested: u32, max: usize },
}

/// Take the daemon-local budget, then a host slot, without ever parking
/// budget behind the host pool (soldr#4858).
///
/// The budget permit is an RAII guard, so it is returned on every exit path:
/// completion, error, panic, and the future being dropped by cancellation or
/// a timeout. While the host pool is saturated the permit is dropped before
/// waiting and re-queued afterwards, so "compile budget in use" only counts
/// requests that can actually start, and a request waiting on other daemons
/// cannot pin the whole (possibly 1-slot) local budget.
async fn acquire_budget_then_host_with_wait<H, W, WFut>(
    capacity: &Arc<Capacity>,
    demand: impl Into<Demand>,
    session: Option<&str>,
    lint: bool,
    mut poll_host: impl FnMut(usize) -> Option<H>,
    mut wait_retry: W,
    (min_poll, max_poll): (std::time::Duration, std::time::Duration),
) -> (Permit, H)
where
    W: FnMut(usize, std::time::Duration) -> WFut,
    WFut: Future<Output = ()>,
{
    let demand = demand.into();
    let mut backoff = min_poll;
    // soldr#5833 (Adv-6.9): preserve original `enqueued_at` and accumulated
    // `backfills_bypassed` across host-slot retries so contention on the host
    // pool never resets fairness age promotion or heavy reservation progress.
    let mut ticket = WaiterTicket::new();
    loop {
        let permit = capacity
            .acquire_compile_with_ticket(demand, session, lint, &mut ticket)
            .await;
        let limit = capacity.current_limit();
        if let Some(host) = poll_host(limit) {
            return (permit, host);
        }
        drop(permit);
        wait_retry(limit, backoff).await;
        backoff = (backoff * 2).min(max_poll);
    }
}

#[cfg(test)]
async fn acquire_budget_then_host<H>(
    capacity: &Arc<Capacity>,
    demand: impl Into<Demand>,
    session: Option<&str>,
    lint: bool,
    poll_host: impl FnMut(usize) -> Option<H>,
    poll_bounds: (std::time::Duration, std::time::Duration),
) -> (Permit, H) {
    acquire_budget_then_host_with_wait(
        capacity,
        demand,
        session,
        lint,
        poll_host,
        |_, backoff| kernal_api::rt::tokio::time::sleep(backoff),
        poll_bounds,
    )
    .await
}

#[cfg(test)]
mod tests {
    use super::*;

    // soldr#4858: budget release on every exit path of the host-wait step,
    // driven by a paused (fake) clock.
    mod budget_release {
        use super::*;
        use std::sync::atomic::{AtomicBool, Ordering};
        use std::time::Duration;

        fn capacity() -> Arc<Capacity> {
            Arc::new(Capacity::new(Target {
                floor: 1,
                ceiling: 2,
                memory: Default::default(),
                logical_cpus: 4,
            }))
        }

        const POLL: (Duration, Duration) = (Duration::from_millis(10), Duration::from_millis(80));

        fn held(capacity: &Capacity) -> u32 {
            capacity.status().map_or(0, |s| s.held_units)
        }

        #[kernal_api::rt::tokio::test(crate = "kernal_api::rt::tokio", start_paused = true)]
        async fn host_busy_does_not_pin_budget_and_success_releases_it() {
            let capacity = capacity();
            let free = Arc::new(AtomicBool::new(false));
            let probe = free.clone();
            let task = kernal_api::rt::tokio::spawn({
                let capacity = capacity.clone();
                async move {
                    let (permit, ()) = acquire_budget_then_host(
                        &capacity,
                        2,
                        None,
                        false,
                        |_| probe.load(Ordering::SeqCst).then_some(()),
                        POLL,
                    )
                    .await;
                    drop(permit);
                }
            });
            // Host pool saturated: the request waits on the clock while the
            // local budget stays at zero.
            for _ in 0..5 {
                kernal_api::rt::tokio::time::sleep(Duration::from_millis(500)).await;
                assert_eq!(held(&capacity), 0, "budget pinned behind host pool");
            }
            assert!(!task.is_finished());
            free.store(true, Ordering::SeqCst);
            kernal_api::rt::tokio::time::sleep(Duration::from_secs(1)).await;
            task.await.unwrap();
            assert_eq!(held(&capacity), 0);
        }

        #[kernal_api::rt::tokio::test(crate = "kernal_api::rt::tokio", start_paused = true)]
        async fn cancel_and_timeout_release_budget_at_every_await_point() {
            let capacity = capacity();
            // Timeout while the host pool never frees up.
            let timed_out = kernal_api::rt::tokio::time::timeout(
                Duration::from_secs(30),
                acquire_budget_then_host(&capacity, 2, None, false, |_| None::<()>, POLL),
            )
            .await;
            assert!(timed_out.is_err());
            assert_eq!(held(&capacity), 0);

            // Cancel (abort) while queued behind a running holder.
            let holder = capacity.acquire(2, false).await;
            assert_eq!(held(&capacity), 2);
            let queued = kernal_api::rt::tokio::spawn({
                let capacity = capacity.clone();
                async move {
                    acquire_budget_then_host(&capacity, 2, None, false, |_| Some(()), POLL)
                        .await
                        .0
                }
            });
            kernal_api::rt::tokio::time::sleep(Duration::from_secs(5)).await;
            assert_eq!(held(&capacity), 2);
            queued.abort();
            assert!(queued.await.unwrap_err().is_cancelled());
            assert_eq!(held(&capacity), 2);
            drop(holder);
            assert_eq!(held(&capacity), 0);

            // Panic after the permit is taken (guard unwinds).
            let panicked = kernal_api::rt::tokio::spawn({
                let capacity = capacity.clone();
                async move {
                    let _guard =
                        acquire_budget_then_host(&capacity, 2, None, false, |_| Some(()), POLL)
                            .await;
                    panic!("compile failed");
                }
            })
            .await;
            assert!(panicked.is_err());
            assert_eq!(held(&capacity), 0);

            // Normal completion and a held-then-errored request both end at 0,
            // and a queued request is admitted as soon as the holder drops.
            let first =
                acquire_budget_then_host(&capacity, 2, None, false, |_| Some(()), POLL).await;
            let next = kernal_api::rt::tokio::spawn({
                let capacity = capacity.clone();
                async move {
                    acquire_budget_then_host(&capacity, 2, None, false, |_| Some(()), POLL)
                        .await
                        .0
                }
            });
            kernal_api::rt::tokio::time::sleep(Duration::from_secs(1)).await;
            assert!(!next.is_finished());
            drop(first);
            drop(next.await.unwrap());
            assert_eq!(held(&capacity), 0);
        }
    }

    #[kernal_api::rt::tokio::test(crate = "kernal_api::rt::tokio")]
    async fn no_reservation_allows_full_compiler_concurrency() {
        let admission = ResidentCompileAdmission::new(4);
        let mut compilers = Vec::new();
        for expected_available in (0..4).rev() {
            compilers.push(admission.acquire_compiler().await.expect("compiler permit"));
            assert_eq!(admission.available_permits(), expected_available);
        }
        assert_eq!(compilers.len(), 4);
    }

    #[kernal_api::rt::tokio::test(crate = "kernal_api::rt::tokio")]
    async fn resident_reservation_reduces_and_release_restores_compiler_capacity() {
        let admission = ResidentCompileAdmission::new(5);
        let resident = admission
            .acquire_resident(2, false)
            .await
            .expect("resident reservation");
        assert_eq!(admission.available_permits(), 3);

        let mut compilers = Vec::new();
        for expected_available in (0..3).rev() {
            compilers.push(admission.acquire_compiler().await.expect("compiler permit"));
            assert_eq!(admission.available_permits(), expected_available);
        }

        drop(compilers);
        assert_eq!(admission.available_permits(), 3);
        drop(resident);
        assert_eq!(admission.available_permits(), 5);
    }

    #[kernal_api::rt::tokio::test(crate = "kernal_api::rt::tokio")]
    async fn lint_overtakes_queued_ordinary_work_without_preempting_a_running_compile() {
        use std::task::{Context, Poll, Waker};

        let admission = ResidentCompileAdmission::new(1);
        let running = admission.acquire_compiler().await.expect("running");
        let mut ordinary = std::pin::pin!(admission.acquire_compiler());
        let mut lint = std::pin::pin!(admission.acquire_compiler_with_priority(true));
        let mut context = Context::from_waker(Waker::noop());
        assert!(ordinary.as_mut().poll(&mut context).is_pending());
        assert!(lint.as_mut().poll(&mut context).is_pending());

        drop(running);
        assert!(ordinary.as_mut().poll(&mut context).is_pending());
        let Poll::Ready(Ok(lint_permit)) = lint.as_mut().poll(&mut context) else {
            panic!("lint should receive the first available slot");
        };
        drop(lint_permit);
        assert!(matches!(
            ordinary.as_mut().poll(&mut context),
            Poll::Ready(Ok(_))
        ));
    }

    #[kernal_api::rt::tokio::test(crate = "kernal_api::rt::tokio")]
    async fn dropping_queued_lint_returns_the_next_slot_to_ordinary_work() {
        use std::task::{Context, Poll, Waker};

        let admission = ResidentCompileAdmission::new(1);
        let running = admission.acquire_compiler().await.expect("running");
        let mut lint = Box::pin(admission.acquire_compiler_with_priority(true));
        let mut ordinary = std::pin::pin!(admission.acquire_compiler());
        let mut context = Context::from_waker(Waker::noop());
        assert!(lint.as_mut().poll(&mut context).is_pending());
        assert!(ordinary.as_mut().poll(&mut context).is_pending());

        drop(running);
        drop(lint);
        assert!(matches!(
            ordinary.as_mut().poll(&mut context),
            Poll::Ready(Ok(_))
        ));
    }

    #[kernal_api::rt::tokio::test(crate = "kernal_api::rt::tokio")]
    async fn resident_reservation_rejects_zero_and_the_last_compiler_slot() {
        let admission = ResidentCompileAdmission::new(4);
        assert!(matches!(
            admission.acquire_resident(0, false).await,
            Err(ResidentCapacityError::Zero)
        ));
        assert!(matches!(
            admission.acquire_resident(4, false).await,
            Err(ResidentCapacityError::ExhaustsCompilerCapacity { .. })
        ));
        assert!(matches!(
            admission.acquire_resident(5, false).await,
            Err(ResidentCapacityError::ExhaustsCompilerCapacity { .. })
        ));
        assert_eq!(admission.available_permits(), 4);
    }

    #[kernal_api::rt::tokio::test(crate = "kernal_api::rt::tokio")]
    async fn a_weighted_unit_holds_k_slots_and_leaves_the_rest_running() {
        // soldr#4331: a heavy unit takes 3 of 10 slots, not the whole daemon.
        let admission = ResidentCompileAdmission::new(10);
        let heavy = admission
            .acquire_weighted(3, false, 2, AdmissionPriority::Normal, None, false)
            .await
            .expect("weighted permit");
        assert_eq!(admission.available_permits(), 7);
        let mut light = Vec::new();
        for _ in 0..7 {
            light.push(admission.acquire_compiler().await.expect("light permit"));
        }
        assert_eq!(admission.available_permits(), 0);
        drop(heavy);
        assert_eq!(admission.available_permits(), 3);
    }

    const GIB: u64 = 1024 * 1024 * 1024;

    /// An adaptive daemon sitting at its floor, without the host sampler.
    fn adaptive(floor: usize, ceiling: usize) -> ResidentCompileAdmission {
        ResidentCompileAdmission {
            capacity: Arc::new(Capacity::new(Target {
                floor,
                ceiling,
                memory: Default::default(),
                logical_cpus: ceiling / 4,
            })),
            host_pool: None,
            exclusive_policy: ExclusivePolicy::default(),
            estimate_log: None,
            unit_history: None,
        }
    }

    /// The weight `weight_for_args` gives a cold heavy unit when `available`
    /// bytes are free.
    fn cold_weight(admission: &ResidentCompileAdmission, available: u64) -> u32 {
        let units = admission.capacity.ceiling_units();
        crate::history_admission::cold_start_weight(Some(available), units as u32)
    }

    async fn admit(
        admission: &ResidentCompileAdmission,
        weight: u32,
    ) -> Option<CompileAdmissionGuard> {
        use std::task::{Context, Poll, Waker};
        let mut request = std::pin::pin!(admission.acquire_weighted(
            weight,
            false,
            2,
            AdmissionPriority::Normal,
            None,
            false,
        ));
        match request
            .as_mut()
            .poll(&mut Context::from_waker(Waker::noop()))
        {
            Poll::Ready(guard) => Some(guard.expect("admission")),
            Poll::Pending => None,
        }
    }

    #[kernal_api::rt::tokio::test(crate = "kernal_api::rt::tokio")]
    async fn a_cold_heavy_unit_shares_an_80_thread_host() {
        // soldr#5284: 84 slots granted of a 320-slot ceiling, 31 GiB usable.
        // The assumed 9 GiB is under a third of the memory, so it takes under
        // a third of the slots and three such units fit side by side.
        let admission = adaptive(84, 320);
        let weight = cold_weight(&admission, 31 * GIB);
        let heavy = admit(&admission, weight).await.expect("cold heavy unit");
        assert!(
            (48..=50).contains(&heavy.units()),
            "9 of 31 GiB must hold about 29% of 168 units, held {}",
            heavy.units()
        );
        let mut others = Vec::new();
        while let Some(light) = admit(&admission, 1).await {
            others.push(light);
        }
        assert_eq!(others.len(), 59, "ordinary compiles run beside it");
        drop(others);

        let second = admit(&admission, weight).await.expect("18 of 31 GiB");
        let third = admit(&admission, weight).await.expect("27 of 31 GiB");
        assert!(admit(&admission, weight).await.is_none(), "36 of 31 GiB");
        drop((heavy, second, third));
        assert_eq!(admission.available_permits(), 84);
    }

    #[kernal_api::rt::tokio::test(crate = "kernal_api::rt::tokio")]
    async fn a_cold_heavy_unit_still_owns_a_two_slot_runner() {
        // soldr#4331: 7 GiB cannot hold the assumed 9 GiB, let alone company.
        for ceiling in [2, 8] {
            let admission = adaptive(2, ceiling);
            let weight = cold_weight(&admission, 7 * GIB);
            let heavy = admit(&admission, weight).await.expect("cold heavy unit");
            assert_eq!(heavy.units(), 2 * admission.capacity.units_per_slot());
            assert!(admit(&admission, 1).await.is_none());
        }
    }

    #[kernal_api::rt::tokio::test(crate = "kernal_api::rt::tokio")]
    async fn heavy_units_over_the_memory_budget_never_overlap() {
        // 9 + 9 GiB does not fit 16 GiB, whatever the slot count is.
        let admission = adaptive(84, 320);
        let weight = cold_weight(&admission, 16 * GIB);
        let first = admit(&admission, weight).await.expect("first");
        assert!(admit(&admission, weight).await.is_none());
        drop(first);
        assert!(admit(&admission, weight).await.is_some());
    }

    #[kernal_api::rt::tokio::test(crate = "kernal_api::rt::tokio")]
    async fn resident_leases_are_tracked_and_released() {
        let admission = ResidentCompileAdmission::new(10);
        let lease = admission.acquire_resident(4, false).await.expect("lease");
        assert_eq!(admission.capacity.resident_slots(), 4);
        drop(lease);
        assert_eq!(admission.capacity.resident_slots(), 0);
        assert_eq!(admission.available_permits(), 10);
    }

    #[kernal_api::rt::tokio::test(crate = "kernal_api::rt::tokio")]
    async fn cold_start_heavy_unit_never_exceeds_usable_slots() {
        // The cold-start weight depends on this host's memory; whatever it
        // is, it never exceeds the slots resident leases leave free.
        let admission = ResidentCompileAdmission::new(10);
        let args: Vec<String> = ["--crate-name", "kernal_api", "--crate-type", "lib"]
            .iter()
            .map(|s| (*s).to_string())
            .collect();
        let weight = admission.weight_for_args(true, &args);
        assert!((1..=10).contains(&weight));
        let _lease = admission.acquire_resident(8, false).await.expect("lease");
        assert!(
            admission
                .acquire_weighted(weight, false, 2, AdmissionPriority::Normal, None, false)
                .await
                .unwrap()
                .units()
                <= 2
        );
        assert_eq!(admission.weight_for_args(false, &args), 1);
        let light: Vec<String> = ["--crate-name", "serde", "--crate-type", "lib"]
            .iter()
            .map(|s| (*s).to_string())
            .collect();
        assert_eq!(admission.weight_for_args(true, &light), 1);
    }

    #[kernal_api::rt::tokio::test(crate = "kernal_api::rt::tokio")]
    async fn two_daemons_sharing_host_pool_never_exceed_host_cap() {
        let dir = kernal_api::fs::TemporaryDirectory::new().expect("tempdir");
        let pool_a = Arc::new(HostSlotPool::new(dir.path().to_path_buf(), Some(2)));
        let pool_b = Arc::new(HostSlotPool::new(dir.path().to_path_buf(), Some(2)));
        let daemon_a = Arc::new(ResidentCompileAdmission::new(4).with_host_pool(pool_a));
        let daemon_b = Arc::new(ResidentCompileAdmission::new(4).with_host_pool(pool_b));

        let p1 = daemon_a.acquire_compiler().await.expect("a1");
        let p2 = daemon_b.acquire_compiler().await.expect("b1");

        // Each daemon still has 3 local slots free, yet a 3rd compile across the
        // host must wait on the shared host slot pool (soldr#4332).
        let waiter = {
            let daemon_b = Arc::clone(&daemon_b);
            kernal_api::rt::tokio::spawn(
                async move { daemon_b.acquire_compiler().await.expect("b2") },
            )
        };
        kernal_api::rt::tokio::task::yield_now().await;
        assert!(
            !waiter.is_finished(),
            "third cross-daemon compile must wait while host cap=2 is full"
        );

        drop(p1);
        let p3 = kernal_api::rt::tokio::time::timeout(std::time::Duration::from_secs(2), waiter)
            .await
            .expect("waiter unblocks after daemon A releases host slot")
            .expect("task ok");
        drop((p2, p3));
    }

    /// RED -> GREEN for soldr#5768 (T6-6): by default (without trace opt-in),
    /// `ResidentCompileAdmission::for_daemon` leaves `estimate_log` disabled so
    /// hot-path `decide_exclusive` performs zero `--extern` stat / file writes
    /// and never creates `admission-estimate.jsonl`.
    #[kernal_api::rt::tokio::test(crate = "kernal_api::rt::tokio")]
    async fn for_daemon_disables_admission_estimate_log_by_default() {
        let temp = kernal_api::fs::TemporaryDirectory::new().expect("tempdir");
        let paths = crate::core::SoldrPaths::with_root(temp.path().join("soldr"));
        let history = crate::daemon::unit_memory_history::UnitMemoryHistory::start(
            temp.path().join("unit-memory-kv"),
        );
        let target = Target {
            floor: 4,
            ceiling: 4,
            memory: Default::default(),
            logical_cpus: 4,
        };
        let admission = ResidentCompileAdmission::for_daemon(target, &paths, history);
        if !crate::memory_estimate::estimate_log_enabled() {
            assert!(
                admission.estimate_log.is_none(),
                "admission-estimate.jsonl must be opt-in and disabled by default"
            );
            assert!(
                !crate::memory_estimate::estimate_log_path(&paths).exists(),
                "no admission-estimate.jsonl file should exist by default"
            );
        }
    }
}
