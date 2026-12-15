//! FIFO admission for compiler and resident leases sharing a resizable budget.

use super::{CompileLimit, Target};
use crate::platform::host::pressure::{HostPressure, PressureSampler};
use std::borrow::Cow;
use std::sync::Arc;
use std::time::{Duration, Instant};

use crate::core::wire::proto::WireAdaptiveAdmission;
use crate::platform::sync::Mutex;
use kernal_api::rt::tokio::sync::{Notify, Semaphore};

#[derive(Debug)]
pub(crate) struct Capacity {
    pub target: Target,
    state: Mutex<State>,
    turn: Semaphore,
    released: Notify,
    resident_turn: Semaphore,
    resident_released: Notify,
}

#[derive(Debug)]
struct State {
    limit: CompileLimit,
    held: usize,
    running: usize,
    resident: usize,
    reason: Cow<'static, str>,
    changed: Instant,
    quiet_since: Option<Instant>,
}

impl Capacity {
    pub(crate) fn new(target: Target) -> Self {
        Self {
            target,
            state: Mutex::new(State {
                limit: CompileLimit::new(target.floor, target),
                held: 0,
                running: 0,
                resident: 0,
                reason: Cow::Borrowed("startup floor"),
                changed: Instant::now(),
                quiet_since: None,
            }),
            turn: Semaphore::new(1),
            released: Notify::new(),
            resident_turn: Semaphore::new(1),
            resident_released: Notify::new(),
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

    pub(crate) async fn acquire(self: &Arc<Self>, requested: usize, resident: bool) -> Permit {
        // Each FIFO semaphore gives only the head access to admission. Dropping
        // a waiting future releases its turn, without leaving a ticket behind.
        // A resident reservation can wait for an existing lease whose
        // workload still needs to submit compiles, so use a separate queue.
        let (turn, released) = if resident {
            (&self.resident_turn, &self.resident_released)
        } else {
            (&self.turn, &self.released)
        };
        let _turn = turn.acquire().await.expect("admission turn remains open");
        loop {
            if let Some(permit) = self.try_acquire(requested, resident) {
                return permit;
            }
            released.notified().await;
        }
    }

    fn try_acquire(self: &Arc<Self>, requested: usize, resident: bool) -> Option<Permit> {
        let mut state = self.state.lock();
        let per_slot = self.units_per_slot();
        let total = state.limit.slots() * per_slot;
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
        if units > total.saturating_sub(state.held)
            || (!resident && state.running == self.target.ceiling)
        {
            return None;
        }
        state.held += units;
        if resident {
            state.resident += units;
        } else {
            state.running += 1;
        }
        Some(Permit {
            capacity: self.clone(),
            units,
            full_width: !resident
                && units > per_slot
                && units == total.saturating_sub(state.resident),
            resident,
            request: None,
        })
    }

    #[cfg(test)]
    pub(crate) fn resident_slots(&self) -> usize {
        self.state.lock().resident / self.units_per_slot()
    }

    #[cfg(test)]
    pub(crate) fn available_permits(&self) -> usize {
        let state = self.state.lock();
        (state.limit.slots() * self.units_per_slot()).saturating_sub(state.held)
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
            held_units: state.held as u32,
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
            self.released.notify_one();
            self.resident_released.notify_one();
        }
    }
}

#[derive(Debug)]
pub(crate) struct Permit {
    capacity: Arc<Capacity>,
    pub units: usize,
    pub full_width: bool,
    resident: bool,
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
            .saturating_sub(state.held)
            / per;
        let width = [8, 4, 2]
            .into_iter()
            .find(|&n| queued == 0 && n <= ceiling && n <= cpus && n <= free + 1)
            .unwrap_or(1);
        let extra = (width - 1) * per;
        state.held += extra;
        self.units += extra;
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
        state.held -= self.units;
        if self.resident {
            state.resident -= self.units;
        } else {
            state.running -= 1;
        }
        if let Some(request) = self.request {
            crate::admission_progress::release(request);
        }
        self.capacity.released.notify_one();
        self.capacity.resident_released.notify_one();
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
}
