//! Fair-share admission for compiler and resident leases sharing a resizable budget.

use super::{CompileLimit, Target};
use crate::platform::host::pressure::{HostPressure, PressureSampler};
use std::borrow::Cow;
use std::collections::{HashMap, HashSet};
use std::sync::Arc;
use std::time::{Duration, Instant};

use crate::core::wire::proto::WireAdaptiveAdmission;
use crate::platform::sync::Mutex;
use kernal_api::rt::tokio::sync::Notify;

#[derive(Debug)]
struct CompileWaiter {
    id: u64,
    session: String,
    lint: bool,
    notify: Arc<Notify>,
}

#[derive(Debug)]
struct ResidentWaiter {
    id: u64,
    lint: bool,
    notify: Arc<Notify>,
}

/// What one request needs: CPU units, and a share of the memory available
/// when it was weighed.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct Demand {
    cpu: usize,
    /// In units of the whole ceiling (`ceiling * units_per_slot`), so the
    /// share means the same at every limit. Zero when memory does not matter.
    memory: usize,
}

impl Demand {
    /// `weight` is the memory share `history_admission` gave the unit; one
    /// unit is what every compile holds anyway.
    pub(crate) fn compile(cpu: usize, weight: u32) -> Self {
        Self {
            cpu,
            memory: if weight > 1 { weight as usize } else { 0 },
        }
    }

    /// The units this holds while `total` units are granted and the ceiling
    /// is `budget` units.
    ///
    /// soldr#5284: slots come from the current limit, so the memory share is
    /// taken from it too. Charging ceiling units against a lower limit made
    /// 9 GiB of 31 GiB hold every slot of an 84-of-320-slot host.
    fn units(self, total: usize, budget: usize) -> usize {
        self.cpu
            .max(self.memory.saturating_mul(total).div_ceil(budget.max(1)))
    }
}

impl From<usize> for Demand {
    fn from(cpu: usize) -> Self {
        Self { cpu, memory: 0 }
    }
}

#[derive(Debug)]
pub(crate) struct Capacity {
    pub target: Target,
    state: Mutex<State>,
}

#[derive(Debug)]
struct State {
    limit: CompileLimit,
    /// Units held whatever the limit is. Running compiles with a memory share
    /// are in `heavy` instead.
    held: usize,
    /// Each keeps its memory share while the limit moves, so growth cannot
    /// make room for units that together exceed the memory budget.
    heavy: Vec<Demand>,
    running: usize,
    resident: usize,
    reason: Cow<'static, str>,
    changed: Instant,
    quiet_since: Option<Instant>,
    active_by_session: HashMap<String, usize>,
    next_waiter_id: u64,
    compile_waiters: Vec<CompileWaiter>,
    resident_waiters: Vec<ResidentWaiter>,
}

impl State {
    /// Choose the next compile waiter: lint-priority waiters always rank ahead
    /// of ordinary waiters (soldr#4218); within each tier, apply per-session
    /// fair share (soldr#3814) by picking the FIFO head of each distinct
    /// session with the fewest active compile units.
    fn pick_next_waiter_index(&self) -> Option<usize> {
        let pick_tier = |want_lint: bool| -> Option<usize> {
            let mut seen_sessions = HashSet::new();
            let mut best: Option<(usize, usize)> = None;
            for (idx, waiter) in self.compile_waiters.iter().enumerate() {
                if waiter.lint != want_lint {
                    continue;
                }
                if !seen_sessions.insert(waiter.session.as_str()) {
                    continue;
                }
                let active = self
                    .active_by_session
                    .get(&waiter.session)
                    .copied()
                    .unwrap_or(0);
                if best.is_none_or(|(_, best_active)| active < best_active) {
                    best = Some((idx, active));
                }
            }
            best.map(|(idx, _)| idx)
        };
        pick_tier(true).or_else(|| pick_tier(false))
    }

    fn wake_next_compile_waiter(&self) {
        if let Some(idx) = self.pick_next_waiter_index() {
            self.compile_waiters[idx].notify.notify_one();
        }
    }

    fn pick_next_resident_waiter_index(&self) -> Option<usize> {
        self.resident_waiters
            .iter()
            .position(|waiter| waiter.lint)
            .or_else(|| (!self.resident_waiters.is_empty()).then_some(0))
    }

    fn wake_next_resident_waiter(&self) {
        if let Some(idx) = self.pick_next_resident_waiter_index() {
            self.resident_waiters[idx].notify.notify_one();
        }
    }
}

struct CompileWaiterGuard {
    capacity: Arc<Capacity>,
    id: u64,
    armed: bool,
}

impl Drop for CompileWaiterGuard {
    fn drop(&mut self) {
        if !self.armed {
            return;
        }
        let mut state = self.capacity.state.lock();
        state.compile_waiters.retain(|w| w.id != self.id);
        state.wake_next_compile_waiter();
    }
}

struct ResidentWaiterGuard {
    capacity: Arc<Capacity>,
    id: u64,
    armed: bool,
}

impl Drop for ResidentWaiterGuard {
    fn drop(&mut self) {
        if !self.armed {
            return;
        }
        let mut state = self.capacity.state.lock();
        state.resident_waiters.retain(|w| w.id != self.id);
        state.wake_next_resident_waiter();
    }
}

impl Capacity {
    pub(crate) fn new(target: Target) -> Self {
        Self {
            target,
            state: Mutex::new(State {
                limit: CompileLimit::new(target.floor, target),
                held: 0,
                heavy: Vec::new(),
                running: 0,
                resident: 0,
                reason: Cow::Borrowed("startup floor"),
                changed: Instant::now(),
                quiet_since: None,
                active_by_session: HashMap::new(),
                next_waiter_id: 1,
                compile_waiters: Vec::new(),
                resident_waiters: Vec::new(),
            }),
        }
    }

    pub(crate) fn start_sampling(capacity: &Arc<Self>) {
        if !capacity.target.adaptive() {
            return;
        }
        let capacity = Arc::downgrade(capacity);
        kernal_api::rt::tokio::spawn(async move {
            let mut tick = kernal_api::rt::tokio::time::interval(Duration::from_secs(1));
            tick.set_missed_tick_behavior(kernal_api::rt::tokio::time::MissedTickBehavior::Skip);
            let mut sampler = PressureSampler::primed();
            loop {
                tick.tick().await;
                let Some(capacity) = capacity.upgrade() else {
                    return;
                };
                capacity.update(sampler.sample(), Instant::now());
            }
        });
    }

    pub(crate) fn units_per_slot(&self) -> usize {
        if self.target.adaptive() {
            2
        } else {
            1
        }
    }

    pub(crate) fn current_limit(&self) -> usize {
        self.state.lock().limit.slots()
    }

    /// Units of the whole ceiling: the scale of a [`Demand`]'s memory share.
    pub(crate) fn ceiling_units(&self) -> usize {
        self.target.ceiling.saturating_mul(self.units_per_slot())
    }

    /// The units `demand` would hold at the current limit.
    pub(crate) fn units_for(&self, demand: Demand) -> usize {
        demand.units(
            self.current_limit() * self.units_per_slot(),
            self.ceiling_units(),
        )
    }

    fn held_units(&self, state: &State) -> usize {
        let total = state.limit.slots() * self.units_per_slot();
        let budget = self.ceiling_units();
        let heavy = state.heavy.iter().map(|demand| demand.units(total, budget));
        state.held + heavy.sum::<usize>()
    }

    #[cfg(test)]
    pub(crate) async fn acquire(self: &Arc<Self>, requested: usize, resident: bool) -> Permit {
        self.acquire_for_session(requested, resident, None).await
    }

    #[cfg(test)]
    pub(crate) async fn acquire_for_session(
        self: &Arc<Self>,
        requested: usize,
        resident: bool,
        session: Option<&str>,
    ) -> Permit {
        self.acquire_for_session_with_priority(requested, resident, session, false)
            .await
    }

    pub(crate) async fn acquire_for_session_with_priority(
        self: &Arc<Self>,
        demand: impl Into<Demand>,
        resident: bool,
        session: Option<&str>,
        lint: bool,
    ) -> Permit {
        let demand = demand.into();
        // Resident reservations stay on their own queue so a waiting lease
        // cannot block compilers submitted by an existing lease, while still
        // letting lint-priority leases overtake queued ordinary leases.
        if resident {
            let (waiter_id, notify) = {
                let mut state = self.state.lock();
                if state.resident_waiters.is_empty() {
                    if let Some(permit) = self.try_acquire_locked(&mut state, demand, true, "") {
                        return permit;
                    }
                }
                let id = state.next_waiter_id;
                state.next_waiter_id = state.next_waiter_id.wrapping_add(1).max(1);
                let notify = Arc::new(Notify::new());
                state.resident_waiters.push(ResidentWaiter {
                    id,
                    lint,
                    notify: notify.clone(),
                });
                state.wake_next_resident_waiter();
                (id, notify)
            };

            let mut guard = ResidentWaiterGuard {
                capacity: self.clone(),
                id: waiter_id,
                armed: true,
            };
            loop {
                {
                    let mut state = self.state.lock();
                    let is_selected = state
                        .pick_next_resident_waiter_index()
                        .is_some_and(|idx| state.resident_waiters[idx].id == waiter_id);
                    if is_selected {
                        if let Some(permit) = self.try_acquire_locked(&mut state, demand, true, "")
                        {
                            state.resident_waiters.retain(|w| w.id != waiter_id);
                            state.wake_next_resident_waiter();
                            guard.armed = false;
                            return permit;
                        }
                    }
                }
                notify.notified().await;
            }
        }

        let session_key = session.filter(|s| !s.is_empty()).unwrap_or("").to_string();
        let (waiter_id, notify) = {
            let mut state = self.state.lock();
            if state.compile_waiters.is_empty() {
                if let Some(permit) =
                    self.try_acquire_locked(&mut state, demand, false, &session_key)
                {
                    return permit;
                }
            }
            let id = state.next_waiter_id;
            state.next_waiter_id = state.next_waiter_id.wrapping_add(1).max(1);
            let notify = Arc::new(Notify::new());
            state.compile_waiters.push(CompileWaiter {
                id,
                session: session_key.clone(),
                lint,
                notify: notify.clone(),
            });
            state.wake_next_compile_waiter();
            (id, notify)
        };

        let mut guard = CompileWaiterGuard {
            capacity: self.clone(),
            id: waiter_id,
            armed: true,
        };
        loop {
            {
                let mut state = self.state.lock();
                let is_selected = state
                    .pick_next_waiter_index()
                    .is_some_and(|idx| state.compile_waiters[idx].id == waiter_id);
                if is_selected {
                    if let Some(permit) =
                        self.try_acquire_locked(&mut state, demand, false, &session_key)
                    {
                        state.compile_waiters.retain(|w| w.id != waiter_id);
                        state.wake_next_compile_waiter();
                        guard.armed = false;
                        return permit;
                    }
                }
            }
            notify.notified().await;
        }
    }

    fn try_acquire_locked(
        self: &Arc<Self>,
        state: &mut State,
        demand: Demand,
        resident: bool,
        session: &str,
    ) -> Option<Permit> {
        let per_slot = self.units_per_slot();
        let total = state.limit.slots() * per_slot;
        let requested = demand.units(total, self.ceiling_units());
        // Leave room for one compiler alongside resident leases, including
        // when the configured topology floor is a single weighted slot.
        let resident_cap = (self.target.floor * per_slot)
            .saturating_sub(per_slot)
            .max(1);
        let units = if resident {
            if state.resident == 0 {
                requested.min(resident_cap)
            } else if requested > resident_cap.saturating_sub(state.resident) {
                return None;
            } else {
                requested
            }
        } else {
            requested.min(total.saturating_sub(state.resident).max(1))
        };
        if units > total.saturating_sub(self.held_units(state))
            || (!resident && state.running == self.target.ceiling)
        {
            return None;
        }
        let heavy = (!resident && demand.memory > 0).then_some(demand);
        match heavy {
            Some(demand) => state.heavy.push(demand),
            None => state.held += units,
        }
        if resident {
            state.resident += units;
        } else {
            state.running += 1;
            *state
                .active_by_session
                .entry(session.to_string())
                .or_insert(0) += units;
        }
        Some(Permit {
            capacity: self.clone(),
            units,
            held: if heavy.is_some() { 0 } else { units },
            heavy,
            full_width: !resident
                && units > per_slot
                && units == total.saturating_sub(state.resident),
            resident,
            session: if resident {
                String::new()
            } else {
                session.to_string()
            },
            request: None,
        })
    }

    #[cfg(test)]
    fn try_acquire(self: &Arc<Self>, requested: usize, resident: bool) -> Option<Permit> {
        let mut state = self.state.lock();
        self.try_acquire_locked(&mut state, requested.into(), resident, "")
    }

    #[cfg(test)]
    pub(crate) fn resident_slots(&self) -> usize {
        self.state.lock().resident / self.units_per_slot()
    }

    #[cfg(test)]
    pub(crate) fn available_permits(&self) -> usize {
        let state = self.state.lock();
        (state.limit.slots() * self.units_per_slot()).saturating_sub(self.held_units(&state))
            / self.units_per_slot()
    }

    pub(crate) fn status(&self) -> Option<WireAdaptiveAdmission> {
        if !self.target.adaptive() {
            return None;
        }
        let state = self.state.lock();
        Some(WireAdaptiveAdmission {
            limit: state.limit.slots() as u32,
            floor: self.target.floor as u32,
            ceiling: self.target.ceiling as u32,
            reason: state.reason.to_string(),
            held_units: self.held_units(&state) as u32,
            resident_units: state.resident as u32,
            units_per_slot: self.units_per_slot() as u32,
        })
    }

    fn update(&self, signals: Option<HostPressure>, now: Instant) {
        let mut state = self.state.lock();
        let quiet_for = if signals.is_some_and(super::low_pressure) {
            now.duration_since(*state.quiet_since.get_or_insert(now))
        } else {
            state.quiet_since = None;
            Duration::ZERO
        };
        let decision = super::admission(
            self.target,
            signals,
            super::History {
                limit: state.limit,
                dwell: now.duration_since(state.changed),
                quiet_for,
            },
        );
        state.reason = decision.reason;
        if decision.limit != state.limit {
            state.limit = decision.limit;
            state.changed = now;
            state.wake_next_compile_waiter();
            state.wake_next_resident_waiter();
        }
    }
}

#[derive(Debug)]
pub(crate) struct Permit {
    capacity: Arc<Capacity>,
    /// Units granted on admission, plus any frontend workers added since.
    pub units: usize,
    /// The part of `units` counted in `State::held`.
    held: usize,
    /// The entry in `State::heavy`, for a compile with a memory share.
    heavy: Option<Demand>,
    pub full_width: bool,
    resident: bool,
    session: String,
    pub request: Option<u64>,
}

impl Permit {
    /// Charge whole additional workers to the same resizable ledger as crate
    /// and resident slots. Never queue for an optional frontend worker.
    pub(crate) fn reserve_frontend(&mut self, cpus: usize, ceiling: usize, queued: usize) -> usize {
        let mut state = self.capacity.state.lock();
        let per = self.capacity.units_per_slot();
        let free = state
            .limit
            .slots()
            .min(cpus)
            .saturating_mul(per)
            .saturating_sub(self.capacity.held_units(&state))
            / per;
        let width = [8, 4, 2]
            .into_iter()
            .find(|&n| queued == 0 && n <= ceiling && n <= cpus && n <= free + 1)
            .unwrap_or(1);
        let extra = (width - 1) * per;
        state.held += extra;
        if !self.resident && extra > 0 {
            *state
                .active_by_session
                .entry(self.session.clone())
                .or_insert(0) += extra;
        }
        self.units += extra;
        self.held += extra;
        drop(state);
        if let Some(id) = self.request {
            crate::admission_progress::frontend_grant(id, self.units, per);
        }
        width
    }
}

impl Drop for Permit {
    fn drop(&mut self) {
        let mut state = self.capacity.state.lock();
        state.held -= self.held;
        if let Some(demand) = self.heavy {
            if let Some(index) = state.heavy.iter().position(|held| *held == demand) {
                state.heavy.swap_remove(index);
            }
        }
        if self.resident {
            state.resident -= self.units;
        } else {
            state.running -= 1;
            if let Some(active) = state.active_by_session.get_mut(&self.session) {
                *active = active.saturating_sub(self.units);
                if *active == 0 {
                    state.active_by_session.remove(&self.session);
                }
            }
        }
        if let Some(request) = self.request {
            crate::admission_progress::release(request);
        }
        state.wake_next_compile_waiter();
        state.wake_next_resident_waiter();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn workstation() -> Target {
        Target {
            floor: 66,
            ceiling: 512,
            memory: Default::default(),
            logical_cpus: 128,
        }
    }

    fn calm() -> HostPressure {
        use crate::platform::host::pressure::Pressure;

        HostPressure {
            cpu_busy: 10.0,
            cpu: Pressure::default(),
            memory: Pressure::default(),
            io: Pressure::default(),
            cgroup_memory: Some(Pressure::default()),
            available_bytes: Some(206 * super::super::GIB),
            effective_memory_limit_bytes: None,
            available_is_cgroup: false,
            cpu_throttled: None,
        }
    }

    #[test]
    fn quiet_samples_grow_the_limit_without_compiles() {
        let capacity = Capacity::new(workstation());
        let now = Instant::now();
        let calm = calm();
        let pressure = crate::platform::host::pressure::Pressure {
            some: 2.0,
            full: 0.0,
        };
        capacity.update(Some(calm), now);
        capacity.update(
            Some(HostPressure {
                cgroup_memory: Some(pressure),
                ..calm
            }),
            now + Duration::from_secs(4),
        );
        assert_eq!(capacity.status().unwrap().reason, "cgroup memory PSI");
        capacity.update(Some(calm), now + Duration::from_secs(5));
        capacity.update(Some(calm), now + Duration::from_secs(9));
        assert_eq!(capacity.current_limit(), 66);

        capacity.update(Some(calm), now + Duration::from_secs(10));
        let status = capacity.status().unwrap();
        assert_eq!(status.limit, 82);
        assert_eq!(status.held_units, 0);
        assert_eq!(status.reason, "CPU and memory headroom and low PSI");
        capacity.update(Some(calm), now + Duration::from_secs(11));
        assert_eq!(
            capacity.status().unwrap().reason,
            "low-pressure recovery dwell"
        );

        capacity.update(Some(calm), now + Duration::from_secs(15));
        assert_eq!(capacity.current_limit(), 102);
    }

    #[test]
    fn cgroup_psi_cannot_repeat_the_17_to_1_ratchet() {
        let capacity = Capacity::new(workstation());
        let now = Instant::now();
        let cgroup = crate::platform::host::pressure::Pressure {
            some: 4.0,
            full: 0.0,
        };
        let signals = HostPressure {
            cgroup_memory: Some(cgroup),
            ..calm()
        };

        // The two limits observed before this fix are both bounded on entry.
        for previously_observed in [17, 1] {
            let limit = CompileLimit::new(previously_observed, capacity.target);
            assert_eq!(limit.slots(), 66);
        }
        capacity.state.lock().limit = CompileLimit::new(80, capacity.target);
        for seconds in (5..60).step_by(5) {
            capacity.update(Some(signals), now + Duration::from_secs(seconds));
            assert_eq!(capacity.current_limit(), 66);
        }
        assert_eq!(
            capacity.status().unwrap().reason,
            "topology floor (cgroup memory PSI)"
        );
    }

    #[test]
    fn cache_heavy_host_replaces_stale_psi_at_the_memory_ceiling() {
        use crate::platform::host::pressure::Pressure;
        const GIB: u64 = super::super::GIB;

        let capacity = Capacity::new(workstation());
        let now = Instant::now();
        // One pressure-driven decrease from 272 reaches 204 slots.
        capacity.state.lock().limit = CompileLimit::new(272, capacity.target);
        let roomy = HostPressure {
            available_bytes: Some(400 * GIB),
            cgroup_memory: Some(Pressure {
                some: 5.0,
                full: 0.0,
            }),
            ..calm()
        };
        capacity.update(Some(roomy), now + Duration::from_secs(5));
        assert_eq!(capacity.current_limit(), 204);
        assert_eq!(capacity.status().unwrap().reason, "cgroup memory PSI");

        // The workstation snapshot leaves 206 GiB available of 251 GiB total.
        let cache_heavy = HostPressure {
            effective_memory_limit_bytes: Some(251 * GIB),
            ..calm()
        };
        capacity.update(Some(cache_heavy), now + Duration::from_secs(6));
        assert_eq!(capacity.current_limit(), 204);
        assert_eq!(capacity.status().unwrap().reason, "host memory headroom");

        let fresh = Capacity::new(workstation());
        let start = Instant::now();
        for second in (0..=60).step_by(5) {
            fresh.update(Some(cache_heavy), start + Duration::from_secs(second));
            assert!((66..=204).contains(&fresh.current_limit()));
        }
        assert_eq!(fresh.current_limit(), 204);
        assert_eq!(fresh.status().unwrap().reason, "host memory headroom");
    }

    #[test]
    fn restart_keeps_the_floor_with_an_exhausted_memory_budget() {
        let mut target = workstation();
        target.memory.limit_bytes = Some(super::super::GIB);
        let before_restart = Capacity::new(target);
        before_restart.update(Some(calm()), Instant::now());
        assert_eq!(before_restart.current_limit(), 66);

        // A daemon generation creates fresh capacity; limits are not persisted.
        let after_restart = Capacity::new(target);
        assert_eq!(after_restart.current_limit(), 66);
        let mut signals = calm();
        signals.available_bytes = Some(0);
        after_restart.update(Some(signals), Instant::now());
        assert_eq!(after_restart.current_limit(), 66);
    }

    #[kernal_api::rt::tokio::test(crate = "kernal_api::rt::tokio")]
    async fn frontend_budget_is_per_request_and_drops_with_the_compiler() {
        let capacity = Arc::new(Capacity::new(Target {
            floor: 8,
            ceiling: 16,
            memory: Default::default(),
            logical_cpus: 16,
        }));
        let mut small = capacity.acquire(2, false).await;
        assert_eq!(small.reserve_frontend(2, 8, 0), 2);
        let mut wide = capacity.acquire(2, false).await;
        assert_eq!(wide.reserve_frontend(16, 8, 0), 4);
        assert_eq!(capacity.available_permits(), 2);
        drop(small);
        let mut next = capacity.acquire(2, false).await;
        assert_eq!(next.reserve_frontend(2, 8, 0), 1);
        drop(next);
        drop(wide);
        assert_eq!(capacity.available_permits(), 8);
        let mut recovered = capacity.acquire(2, false).await;
        assert_eq!(recovered.reserve_frontend(16, 8, 0), 8);
        drop(recovered);
        assert_eq!(capacity.available_permits(), 8);
    }

    #[kernal_api::rt::tokio::test(crate = "kernal_api::rt::tokio")]
    async fn frontend_budget_declines_extra_workers_when_queued_or_under_pressure() {
        let capacity = Arc::new(Capacity::new(Target {
            floor: 8,
            ceiling: 16,
            memory: Default::default(),
            logical_cpus: 16,
        }));
        for (cpus, memory, queued) in [(8, 8, 1), (8, 1, 0), (1, 8, 0)] {
            let mut permit = capacity.acquire(2, false).await;
            assert_eq!(permit.reserve_frontend(cpus, memory, queued), 1);
        }
        let mut cancelled = Box::pin(async {
            let mut permit = capacity.acquire(2, false).await;
            assert_eq!(permit.reserve_frontend(8, 8, 0), 8);
            std::future::pending::<()>().await;
        });
        assert!(
            std::future::poll_fn(|cx| std::task::Poll::Ready(
                std::future::Future::poll(cancelled.as_mut(), cx).is_pending()
            ))
            .await
        );
        assert_eq!(capacity.available_permits(), 0);
        drop(cancelled);
        assert_eq!(capacity.available_permits(), 8);
    }

    #[kernal_api::rt::tokio::test(crate = "kernal_api::rt::tokio")]
    async fn shrink_drains_active_permits_before_granting_again() {
        let capacity = Arc::new(Capacity::new(Target {
            floor: 2,
            ceiling: 4,
            memory: Default::default(),
            logical_cpus: 16,
        }));
        capacity.state.lock().limit = CompileLimit::new(4, capacity.target);
        let first = capacity.acquire(2, false).await;
        let second = capacity.acquire(2, false).await;
        let third = capacity.acquire(2, false).await;
        capacity.update(None, Instant::now());
        let shrunk = capacity.status().expect("adaptive capacity status");
        assert_eq!(shrunk.limit, 2);
        assert_eq!(shrunk.held_units, 6);
        assert!(capacity.try_acquire(1, false).is_none());
        drop(first);
        assert!(capacity.try_acquire(1, false).is_none());
        drop(second);
        assert!(capacity.try_acquire(1, false).is_some());
        drop(third);
        assert_eq!(capacity.status().unwrap().held_units, 0);
    }

    #[test]
    fn a_memory_share_holds_while_the_limit_moves() {
        // soldr#5284: a unit admitted at 84 slots keeps 60% of the slots when
        // the limit grows to 320, so a second 60% unit still cannot join it.
        let capacity = Arc::new(Capacity::new(Target {
            floor: 84,
            ceiling: 320,
            memory: Default::default(),
            logical_cpus: 80,
        }));
        let admit =
            |demand| capacity.try_acquire_locked(&mut capacity.state.lock(), demand, false, "");
        let held = || capacity.status().unwrap().held_units;
        let sixty_percent = Demand::compile(2, 384);
        let first = admit(sixty_percent).expect("an idle host admits it");
        assert_eq!((first.units, held()), (101, 101));

        capacity.state.lock().limit = CompileLimit::new(320, capacity.target);
        assert_eq!(held(), 384);
        assert!(admit(sixty_percent).is_none());
        let light = admit(2.into()).expect("the other 40% stays usable");
        assert_eq!(held(), 386);

        // A shrink scales it back instead of blocking everything else.
        capacity.state.lock().limit = CompileLimit::new(84, capacity.target);
        assert_eq!(held(), 103);
        drop((first, light));
        assert_eq!(held(), 0);
    }

    #[kernal_api::rt::tokio::test(crate = "kernal_api::rt::tokio")]
    async fn resident_lease_and_compiler_make_progress_at_a_one_slot_floor() {
        let capacity = Arc::new(Capacity::new(Target {
            floor: 1,
            ceiling: 12,
            memory: Default::default(),
            logical_cpus: 3,
        }));
        let signals = HostPressure {
            available_bytes: Some(0),
            effective_memory_limit_bytes: Some(7 * super::super::GIB),
            ..calm()
        };
        capacity.update(Some(signals), Instant::now());
        assert_eq!(capacity.status().unwrap().limit, 1);

        // First resident lease (e.g., rustfmt or nextest requesting 1 slot = 2 units)
        // clamps to 1 unit rather than deadlocking, leaving 1 unit for a compiler.
        let resident =
            kernal_api::rt::tokio::time::timeout(Duration::from_secs(2), capacity.acquire(2, true))
                .await
                .expect("resident lease must not deadlock at 1-slot floor");
        assert_eq!(resident.units, 1);

        // A second resident lease waits while the first holds the 1-slot budget.
        let mut second_resident = std::pin::pin!(capacity.acquire(2, true));
        assert!(
            std::future::poll_fn(|cx| {
                use std::future::Future;
                std::task::Poll::Ready(second_resident.as_mut().poll(cx).is_pending())
            })
            .await
        );

        // A compiler spawned alongside the resident lease still makes progress.
        let compiler = kernal_api::rt::tokio::time::timeout(
            Duration::from_secs(2),
            capacity.acquire(2, false),
        )
        .await
        .expect("compiler must still fit beside the resident lease at 1-slot floor");
        assert_eq!(compiler.units, 1);

        drop((compiler, resident));
        let second = kernal_api::rt::tokio::time::timeout(Duration::from_secs(2), second_resident)
            .await
            .expect("queued resident lease proceeds after the first drops");
        assert_eq!(second.units, 1);
    }

    #[kernal_api::rt::tokio::test(crate = "kernal_api::rt::tokio")]
    async fn fair_share_prevents_one_session_burst_from_starving_another() {
        let capacity = Arc::new(Capacity::new(Target {
            floor: 2,
            ceiling: 2,
            memory: Default::default(),
            logical_cpus: 2,
        }));
        let a1 = capacity.acquire_for_session(1, false, Some("sess-a")).await;
        let a2 = capacity.acquire_for_session(1, false, Some("sess-a")).await;

        let order = Arc::new(Mutex::new(Vec::<&'static str>::new()));
        let a3 = kernal_api::rt::tokio::spawn({
            let capacity = capacity.clone();
            let order = order.clone();
            async move {
                let p = capacity.acquire_for_session(1, false, Some("sess-a")).await;
                order.lock().push("a3");
                p
            }
        });
        let a4 = kernal_api::rt::tokio::spawn({
            let capacity = capacity.clone();
            let order = order.clone();
            async move {
                let p = capacity.acquire_for_session(1, false, Some("sess-a")).await;
                order.lock().push("a4");
                p
            }
        });
        // Ensure a3 and a4 are queued before b1 arrives.
        kernal_api::rt::tokio::task::yield_now().await;
        kernal_api::rt::tokio::task::yield_now().await;

        let b1 = kernal_api::rt::tokio::spawn({
            let capacity = capacity.clone();
            let order = order.clone();
            async move {
                let p = capacity.acquire_for_session(1, false, Some("sess-b")).await;
                order.lock().push("b1");
                p
            }
        });
        kernal_api::rt::tokio::task::yield_now().await;
        kernal_api::rt::tokio::task::yield_now().await;

        // Releasing one slot from sess-a leaves sess-a with 1 active and sess-b with 0:
        // fair-share must admit b1 ahead of a3 and a4.
        drop(a1);
        let p_b1 = kernal_api::rt::tokio::time::timeout(Duration::from_secs(2), b1)
            .await
            .expect("b1 admitted promptly ahead of sess-a burst")
            .expect("b1 task ok");
        assert_eq!(order.lock().as_slice(), &["b1"]);

        drop((a2, p_b1));
        let p_a3 = kernal_api::rt::tokio::time::timeout(Duration::from_secs(2), a3)
            .await
            .expect("a3 admitted")
            .expect("a3 task ok");
        let p_a4 = kernal_api::rt::tokio::time::timeout(Duration::from_secs(2), a4)
            .await
            .expect("a4 admitted")
            .expect("a4 task ok");
        drop((p_a3, p_a4));
        assert_eq!(capacity.available_permits(), 2);
    }

    #[kernal_api::rt::tokio::test(crate = "kernal_api::rt::tokio")]
    async fn cancelling_selected_fair_share_waiter_wakes_next_waiter() {
        let capacity = Arc::new(Capacity::new(Target {
            floor: 1,
            ceiling: 1,
            memory: Default::default(),
            logical_cpus: 1,
        }));
        let holder = capacity.acquire_for_session(1, false, Some("sess-a")).await;

        let cancelled = kernal_api::rt::tokio::spawn({
            let capacity = capacity.clone();
            async move { capacity.acquire_for_session(1, false, Some("sess-b")).await }
        });
        kernal_api::rt::tokio::task::yield_now().await;
        let next = kernal_api::rt::tokio::spawn({
            let capacity = capacity.clone();
            async move { capacity.acquire_for_session(1, false, Some("sess-c")).await }
        });
        kernal_api::rt::tokio::task::yield_now().await;

        cancelled.abort();
        let _ = cancelled.await;
        drop(holder);

        let permit = kernal_api::rt::tokio::time::timeout(Duration::from_secs(2), next)
            .await
            .expect("next waiter must not wedge after cancellation")
            .expect("next task ok");
        drop(permit);
        assert_eq!(capacity.available_permits(), 1);
    }
}
