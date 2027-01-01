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

/// Maximum consecutive lint-tier compile grants while an ordinary waiter is
/// queued before guaranteeing an ordinary turn (soldr#5768, T6-9).
const MAX_CONSECUTIVE_LINT_GRANTS: u32 = 3;

/// Wait age after which an ordinary waiter is promoted into the high-priority
/// tier so ordinary builds can never starve behind lint bursts (soldr#5768, T6-9).
const ORDINARY_PROMOTION_AGE: Duration = Duration::from_secs(15);

/// Grants to younger waiters after which the oldest waiter is selected next,
/// whatever its session or tier.
const MAX_OVERTAKES_OF_OLDEST: u32 = 3;

/// Maximum grants that may bypass a blocked heavy oldest waiter before it
/// holds free units to guarantee bounded progress (soldr#5768, T6-9).
const MAX_BACKFILLS_PER_HEAD: u32 = 8;

/// Wait age after which a blocked heavy oldest waiter reserves free capacity so
/// running compiles drain and admit it promptly (soldr#5768, T6-9).
const HEAVY_RESERVATION_AGE: Duration = Duration::from_secs(10);

/// Persistent fairness ticket carried across host-slot retries so dropping a
/// `Capacity` permit to wait on `HostSlotPool` never resets wait age or
/// backfill bypass counts (soldr#5833, Adv-6.9).
#[derive(Debug, Clone, Copy)]
pub(crate) struct WaiterTicket {
    enqueued_at: Instant,
    backfills_bypassed: u32,
}

impl WaiterTicket {
    pub(crate) fn new() -> Self {
        Self {
            enqueued_at: Instant::now(),
            backfills_bypassed: 0,
        }
    }

    #[cfg(test)]
    pub(crate) fn with_age(age: Duration, backfills_bypassed: u32) -> Self {
        Self {
            enqueued_at: Instant::now().checked_sub(age).unwrap_or_else(Instant::now),
            backfills_bypassed,
        }
    }
}

/// Heavy compile demand entry stored in `State::heavy` (soldr#5833, Adv-6.9).
///
/// Clamps its unit contribution against the compile-side budget so a single
/// admitted heavy compile whose unclamped memory share exceeds `total - resident`
/// can never drive `held_units(state) > total`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct ClampedHeavyDemand {
    demand: Demand,
}

impl ClampedHeavyDemand {
    fn units(self, total: usize, budget: usize, resident: usize) -> usize {
        self.demand
            .units(total, budget)
            .min(total.saturating_sub(resident).max(1))
    }
}

#[derive(Debug)]
struct CompileWaiter {
    id: u64,
    session: String,
    lint: bool,
    demand: Demand,
    enqueued_at: Instant,
    backfills_bypassed: u32,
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
    /// Each keeps its clamped memory share while the limit moves, so growth
    /// cannot make room for units that together exceed the memory budget,
    /// while clamping prevents `held_units > total` on admission (Adv-6.9).
    heavy: Vec<ClampedHeavyDemand>,
    running: usize,
    resident: usize,
    reason: Cow<'static, str>,
    changed: Instant,
    quiet_since: Option<Instant>,
    active_by_session: HashMap<String, usize>,
    next_waiter_id: u64,
    consecutive_lint_grants: u32,
    compile_waiters: Vec<CompileWaiter>,
    resident_waiters: Vec<ResidentWaiter>,
}

impl State {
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

/// The waiter that has waited longest. A host-slot retry re-queues at the back
/// of the list, so list order is not age order.
fn oldest_waiter_index(waiters: &[CompileWaiter]) -> Option<usize> {
    waiters
        .iter()
        .enumerate()
        .min_by_key(|(_, waiter)| (waiter.enqueued_at, waiter.id))
        .map(|(idx, _)| idx)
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
        self.capacity
            .wake_next_compile_waiter_locked(&state, Instant::now());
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
                consecutive_lint_grants: 0,
                compile_waiters: Vec::new(),
                resident_waiters: Vec::new(),
            }),
        }
    }

    /// Units a compile waiter would actually reserve at `state`'s current limit
    /// (matching [`Self::try_acquire_locked`]).
    fn effective_compile_units(&self, state: &State, demand: Demand) -> usize {
        let total = state.limit.slots() * self.units_per_slot();
        let requested = demand.units(total, self.ceiling_units());
        requested.min(total.saturating_sub(state.resident).max(1))
    }

    /// Choose the next compile waiter with:
    /// 1. Bounded lint-priority fairness + age promotion (soldr#4218, soldr#5768 T6-9):
    ///    lint ranks ahead of ordinary work by default, but after
    ///    [`MAX_CONSECUTIVE_LINT_GRANTS`] consecutive lint admissions while an
    ///    ordinary waiter is queued — or once an ordinary waiter has waited
    ///    `>= ORDINARY_PROMOTION_AGE` — ordinary work is promoted so it can
    ///    never starve.
    /// 2. Per-session fair share within each tier (soldr#3814), except that the
    ///    oldest waiter is the head once [`MAX_OVERTAKES_OF_OLDEST`] grants
    ///    have passed it. Neither rule above bounds its wait: a stream of new
    ///    sessions, each holding nothing, always wins the fair share.
    /// 3. Non-HOL backfilling (soldr#5768 T6-9): if the head does not fit in
    ///    the free units, select the highest-priority waiter that does. Only
    ///    the oldest waiter may instead reserve the free units, after
    ///    [`MAX_BACKFILLS_PER_HEAD`] or [`HEAVY_RESERVATION_AGE`]. Under a
    ///    backlog every waiter is old, so a reservation by any head would stop
    ///    all admissions while budget was free.
    ///
    /// The second value is the oldest waiter's id when the selection is a
    /// younger one, so its overtake count advances on admission.
    fn pick_next_waiter_index_locked(
        &self,
        state: &State,
        now: Instant,
    ) -> Option<(usize, Option<u64>)> {
        if state.compile_waiters.is_empty() {
            return None;
        }
        let total = state.limit.slots() * self.units_per_slot();
        let free_units = total.saturating_sub(self.held_units(state));
        let can_admit = state.running < self.target.ceiling;
        let has_ordinary = state.compile_waiters.iter().any(|w| !w.lint);
        let force_ordinary =
            has_ordinary && state.consecutive_lint_grants >= MAX_CONSECUTIVE_LINT_GRANTS;

        let is_high_tier = |waiter: &CompileWaiter| -> bool {
            if force_ordinary {
                !waiter.lint
            } else {
                waiter.lint
                    || now.saturating_duration_since(waiter.enqueued_at) >= ORDINARY_PROMOTION_AGE
            }
        };

        let pick_tier = |want_high: bool, only_fitting: bool| -> Option<usize> {
            let mut seen_sessions = HashSet::new();
            let mut best: Option<(usize, usize)> = None;
            for (idx, waiter) in state.compile_waiters.iter().enumerate() {
                if is_high_tier(waiter) != want_high {
                    continue;
                }
                if only_fitting
                    && (!can_admit
                        || self.effective_compile_units(state, waiter.demand) > free_units)
                {
                    continue;
                }
                if !seen_sessions.insert(waiter.session.as_str()) {
                    continue;
                }
                let active = state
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

        let oldest_idx = oldest_waiter_index(&state.compile_waiters)?;
        let oldest = &state.compile_waiters[oldest_idx];
        let selected = |idx: usize| Some((idx, (idx != oldest_idx).then_some(oldest.id)));
        let head_idx = if oldest.backfills_bypassed >= MAX_OVERTAKES_OF_OLDEST {
            oldest_idx
        } else {
            pick_tier(true, false).or_else(|| pick_tier(false, false))?
        };
        if !can_admit {
            return selected(head_idx);
        }
        let head = &state.compile_waiters[head_idx];
        if self.effective_compile_units(state, head.demand) <= free_units {
            return selected(head_idx);
        }
        let head_reserving = head_idx == oldest_idx
            && (head.backfills_bypassed >= MAX_BACKFILLS_PER_HEAD
                || now.saturating_duration_since(head.enqueued_at) >= HEAVY_RESERVATION_AGE);
        if head_reserving {
            return selected(head_idx);
        }
        match pick_tier(true, true).or_else(|| pick_tier(false, true)) {
            Some(fit_idx) => selected(fit_idx),
            None => selected(head_idx),
        }
    }

    fn wake_next_compile_waiter_locked(&self, state: &State, now: Instant) {
        if let Some((idx, _)) = self.pick_next_waiter_index_locked(state, now) {
            state.compile_waiters[idx].notify.notify_one();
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
        let heavy = state
            .heavy
            .iter()
            .map(|entry| entry.units(total, budget, state.resident));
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
        if resident {
            return self.acquire_resident_permit(demand, lint).await;
        }
        let mut ticket = WaiterTicket::new();
        self.acquire_compile_with_ticket(demand, session, lint, &mut ticket)
            .await
    }

    /// Acquire a compile permit while preserving fairness age and backfill
    /// count in `ticket` across host-slot retries (soldr#5833, Adv-6.9).
    pub(crate) async fn acquire_compile_with_ticket(
        self: &Arc<Self>,
        demand: impl Into<Demand>,
        session: Option<&str>,
        lint: bool,
        ticket: &mut WaiterTicket,
    ) -> Permit {
        self.acquire_compile_permit(demand.into(), session, lint, ticket)
            .await
    }

    async fn acquire_resident_permit(self: &Arc<Self>, demand: Demand, lint: bool) -> Permit {
        // Resident reservations stay on their own queue so a waiting lease
        // cannot block compilers submitted by an existing lease, while still
        // letting lint-priority leases overtake queued ordinary leases.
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
                    if let Some(permit) = self.try_acquire_locked(&mut state, demand, true, "") {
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

    async fn acquire_compile_permit(
        self: &Arc<Self>,
        demand: Demand,
        session: Option<&str>,
        lint: bool,
        ticket: &mut WaiterTicket,
    ) -> Permit {
        let session_key = session.filter(|s| !s.is_empty()).unwrap_or("").to_string();
        let (waiter_id, notify) = {
            let mut state = self.state.lock();
            let now = Instant::now();
            if state.compile_waiters.is_empty() {
                if let Some(permit) =
                    self.try_acquire_locked(&mut state, demand, false, &session_key)
                {
                    if !lint {
                        state.consecutive_lint_grants = 0;
                    }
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
                demand,
                enqueued_at: ticket.enqueued_at,
                backfills_bypassed: ticket.backfills_bypassed,
                notify: notify.clone(),
            });
            self.wake_next_compile_waiter_locked(&state, now);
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
                let now = Instant::now();
                if let Some((idx, overtaken_id)) =
                    self.pick_next_waiter_index_locked(&state, now)
                {
                    if state.compile_waiters[idx].id == waiter_id {
                        if let Some(permit) =
                            self.try_acquire_locked(&mut state, demand, false, &session_key)
                        {
                            ticket.backfills_bypassed =
                                state.compile_waiters[idx].backfills_bypassed;
                            self.complete_compile_waiter_locked(
                                &mut state,
                                waiter_id,
                                lint,
                                overtaken_id,
                                now,
                            );
                            guard.armed = false;
                            return permit;
                        }
                    }
                }
            }
            notify.notified().await;
        }
    }

    fn complete_compile_waiter_locked(
        &self,
        state: &mut State,
        waiter_id: u64,
        lint: bool,
        overtaken_id: Option<u64>,
        now: Instant,
    ) {
        if let Some(id) = overtaken_id {
            if let Some(oldest) = state.compile_waiters.iter_mut().find(|w| w.id == id) {
                oldest.backfills_bypassed = oldest.backfills_bypassed.saturating_add(1);
            }
        }
        let other_ordinary_waiting = state
            .compile_waiters
            .iter()
            .any(|w| w.id != waiter_id && !w.lint);
        if lint && other_ordinary_waiting {
            state.consecutive_lint_grants = state.consecutive_lint_grants.saturating_add(1);
        } else {
            state.consecutive_lint_grants = 0;
        }
        state.compile_waiters.retain(|w| w.id != waiter_id);
        self.wake_next_compile_waiter_locked(state, now);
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
        let heavy = (!resident && demand.memory > 0).then_some(ClampedHeavyDemand { demand });
        match heavy {
            Some(entry) => state.heavy.push(entry),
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
            self.wake_next_compile_waiter_locked(&state, now);
            state.wake_next_resident_waiter();
        } else if !state.compile_waiters.is_empty() {
            // soldr#5833 (Adv-6.9): a queued ordinary or heavy waiter may have
            // crossed ORDINARY_PROMOTION_AGE or HEAVY_RESERVATION_AGE while
            // limit held steady; wake the newly-selected head waiter.
            self.wake_next_compile_waiter_locked(&state, now);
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
    heavy: Option<ClampedHeavyDemand>,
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
        let has_queued = queued > 0 || !state.compile_waiters.is_empty();
        let width = [8, 4, 2]
            .into_iter()
            .find(|&n| !has_queued && n <= ceiling && n <= cpus && n <= free + 1)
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
        self.capacity
            .wake_next_compile_waiter_locked(&state, Instant::now());
        state.wake_next_resident_waiter();
    }
}

#[cfg(test)]
#[path = "capacity_tests.rs"]
mod tests;
