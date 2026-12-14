//! FIFO admission for compiler and resident leases sharing a resizable budget.

use super::Target;
use crate::platform::host::pressure::{HostPressure, MemoryHeadroom, PressureSampler};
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
    limit: usize,
    held: usize,
    running: usize,
    resident: usize,
    reason: Cow<'static, str>,
    changed: Instant,
}

impl Capacity {
    pub(crate) fn new(target: Target) -> Self {
        Self {
            target,
            state: Mutex::new(State {
                limit: target.startup_floor(),
                held: 0,
                running: 0,
                resident: 0,
                reason: Cow::Borrowed("startup floor"),
                changed: Instant::now(),
            }),
            turn: Semaphore::new(1),
            released: Notify::new(),
            resident_turn: Semaphore::new(1),
            resident_released: Notify::new(),
        }
    }

    pub(crate) fn apply_initial_memory_cap(&self, headroom: MemoryHeadroom) {
        if let Some((slots, reason)) = super::startup_memory_cap(self.target, headroom) {
            let mut state = self.state.lock();
            if slots < state.limit {
                state.limit = slots;
                state.reason = reason;
                state.changed = Instant::now();
            }
        }
    }

    pub(crate) fn start_sampling(capacity: &Arc<Self>) {
        if !capacity.target.adaptive() {
            return;
        }
        capacity.apply_initial_memory_cap(PressureSampler::sample_memory_headroom());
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
                capacity.update(sampler.sample());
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
        self.state.lock().limit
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
        let total = state.limit * per_slot;
        // Evaluate after taking our turn: a resident lease or shrink may have
        // changed what fits since this request was classified. When memory
        // throttling drops the budget below the nominal floor (even to 1 slot),
        // clamp the first resident lease so resident callers such as rustfmt
        // or nextest never deadlock while still leaving room for one compiler.
        let resident_cap = (self.target.floor.min(state.limit) * per_slot)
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
        (state.limit * self.units_per_slot()).saturating_sub(state.held) / self.units_per_slot()
    }

    pub(crate) fn status(&self) -> Option<WireAdaptiveAdmission> {
        if !self.target.adaptive() {
            return None;
        }
        let state = self.state.lock();
        Some(WireAdaptiveAdmission {
            limit: state.limit as u32,
            floor: self.target.floor as u32,
            ceiling: self.target.ceiling as u32,
            reason: state.reason.to_string(),
            held_units: state.held as u32,
            resident_units: state.resident as u32,
            units_per_slot: self.units_per_slot() as u32,
        })
    }

    fn update(&self, signals: Option<HostPressure>) {
        let mut state = self.state.lock();
        let decision = super::admission(
            self.target,
            signals,
            super::History {
                slots: state.limit,
                dwell: state.changed.elapsed(),
            },
        );
        // Never shrink below what active resident leases need plus one compiler
        // slot, so a live resident workload cannot deadlock its own compilers.
        let min_slots = if state.resident > 0 {
            (state.resident.div_ceil(self.units_per_slot()) + 1).min(self.target.floor)
        } else {
            1
        };
        let desired = decision.slots.max(min_slots);
        let contended = state.held > 0 && self.turn.available_permits() == 0;
        // Grow above the floor only when requests are contending for admission
        // so an idle daemon does not climb to its ceiling before the first
        // compile. Recovery from memory throttling back toward the floor is
        // allowed even while idle.
        let next_limit = if desired < state.limit || (desired > state.limit && contended) {
            Some(desired)
        } else if desired > state.limit && state.limit < self.target.floor {
            Some(desired.min(self.target.floor))
        } else {
            None
        };
        if let Some(limit) = next_limit {
            state.limit = limit;
            state.changed = Instant::now();
            state.reason = decision.reason;
            self.released.notify_one();
            self.resident_released.notify_one();
        } else if decision.report_constraint && desired == state.limit {
            state.reason = decision.reason;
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
        capacity.state.lock().limit = 4;
        let first = capacity.acquire(2, false).await;
        let second = capacity.acquire(2, false).await;
        let third = capacity.acquire(2, false).await;
        capacity.update(None);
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
    async fn memory_throttle_below_floor_preserves_resident_compiler_slot_and_recovers_when_idle() {
        use crate::platform::host::pressure::Pressure;

        let capacity = Arc::new(Capacity::new(Target {
            floor: 4,
            ceiling: 8,
            memory: Default::default(),
            logical_cpus: 16,
        }));
        let resident = capacity.acquire(4, true).await;
        // Critical memory headroom wants 1 slot, but resident holds 2 slots
        // (4 units), so the budget stops at 3 slots to keep 1 compiler slot.
        let critical = HostPressure {
            cpu_busy: 10.0,
            cpu: Pressure::default(),
            memory: Pressure::default(),
            io: Pressure::default(),
            cgroup_memory: None,
            available_bytes: Some(512 * 1024 * 1024),
            effective_memory_limit_bytes: Some(8 * 1024 * 1024 * 1024),
            available_is_cgroup: true,
            cpu_throttled: None,
        };
        capacity.update(Some(critical));
        assert_eq!(capacity.status().unwrap().limit, 3);
        let compiler = capacity.acquire(2, false).await;
        drop((compiler, resident));

        // Now with no resident leases, critical headroom drops all the way to 1.
        capacity.update(Some(critical));
        assert_eq!(capacity.status().unwrap().limit, 1);

        // Once memory recovers, an idle daemon recovers back to the floor (4)
        // in one step (soldr#4858) without climbing above it.
        capacity.state.lock().changed = Instant::now() - Duration::from_secs(10);
        let roomy = HostPressure {
            available_bytes: Some(64 * 1024 * 1024 * 1024),
            effective_memory_limit_bytes: Some(64 * 1024 * 1024 * 1024),
            available_is_cgroup: false,
            ..critical
        };
        capacity.update(Some(roomy));
        assert_eq!(capacity.status().unwrap().limit, 4);

        // At floor while idle, roomy telemetry must not climb above floor.
        {
            let mut state = capacity.state.lock();
            state.limit = 4;
            state.changed = Instant::now() - Duration::from_secs(10);
        }
        capacity.update(Some(roomy));
        assert_eq!(capacity.status().unwrap().limit, 4);
    }

    #[kernal_api::rt::tokio::test(crate = "kernal_api::rt::tokio")]
    async fn resident_lease_and_compiler_make_progress_when_memory_throttled_to_one_slot() {
        let capacity = Arc::new(Capacity::new(Target {
            floor: 2,
            ceiling: 12,
            memory: Default::default(),
            logical_cpus: 3,
        }));
        capacity.apply_initial_memory_cap(MemoryHeadroom {
            available_bytes: Some(2 * 1024 * 1024 * 1024),
            effective_memory_limit_bytes: Some(7 * 1024 * 1024 * 1024),
            available_is_cgroup: false,
        });
        assert_eq!(capacity.status().unwrap().limit, 1);

        // First resident lease (e.g., rustfmt or nextest requesting 1 slot = 2 units)
        // clamps to 1 unit rather than deadlocking, leaving 1 unit for a compiler.
        let resident =
            kernal_api::rt::tokio::time::timeout(Duration::from_secs(2), capacity.acquire(2, true))
                .await
                .expect("resident lease must not deadlock at 1-slot memory throttle");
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
        .expect("compiler must still fit beside the resident lease at 1-slot throttle");
        assert_eq!(compiler.units, 1);

        drop((compiler, resident));
        let second = kernal_api::rt::tokio::time::timeout(Duration::from_secs(2), second_resident)
            .await
            .expect("queued resident lease proceeds after the first drops");
        assert_eq!(second.units, 1);
    }
}
