//! FIFO admission for compiler and resident leases sharing a resizable budget.

use super::Target;
use crate::platform::host::pressure::{HostPressure, PressureSampler};
use std::borrow::Cow;
use std::sync::Arc;
use std::time::{Duration, Instant};

use crate::core::wire::proto::WireAdaptiveAdmission;
use crate::platform::sync::Mutex;
use tokio::sync::{Notify, Semaphore};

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
                limit: target.floor,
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

    pub(crate) fn start_sampling(capacity: &Arc<Self>) {
        if !capacity.target.adaptive() {
            return;
        }
        let capacity = Arc::downgrade(capacity);
        tokio::spawn(async move {
            let mut tick = tokio::time::interval(Duration::from_secs(1));
            tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
            let mut sampler = PressureSampler::default();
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
        // changed what fits since this request was classified.
        let units = if resident {
            if requested >= self.target.floor * per_slot - state.resident {
                return None;
            }
            requested
        } else {
            requested.min(total.saturating_sub(state.resident).max(per_slot))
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
            full_width: !resident && units > per_slot && units == total - state.resident,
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
        // Grow only when requests are contending for admission. Do not
        // raise an idle daemon to its ceiling before the first compile.
        if (decision.slots > state.limit && state.held > 0 && self.turn.available_permits() == 0)
            || decision.slots < state.limit
        {
            state.limit = decision.slots;
            state.changed = Instant::now();
            state.reason = decision.reason;
            self.released.notify_one();
            self.resident_released.notify_one();
        } else if decision.report_constraint && decision.slots == state.limit {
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

    #[tokio::test]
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
}
