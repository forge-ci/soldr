//! Admission telemetry for the live daemon. Cancellation removes queue entries.
use crate::core::wire::proto::{WireAdmissionProgress, WireCompileWait};
use crate::platform::sync::Mutex;
use std::collections::{BTreeMap, VecDeque};
use std::sync::OnceLock;
use std::time::Instant;

pub const CLIENT_TOKEN: &str = "SOLDR_ADMISSION_CLIENT";
kernal_api::rt::tokio::task_local! { pub(crate) static CURRENT: u64; }

/// Typed lifecycle phase of an entry in the daemon's admission registry
/// (soldr#4186, soldr#5753).
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
#[repr(u32)]
pub enum AdmissionPhase {
    /// Registered on entry, before queuing for compiler capacity.
    Preparing = 0,
    /// Queued waiting for compiler capacity.
    Queued = 1,
    /// Holding compiler capacity and actively compiling.
    HoldingCapacity = 2,
    /// Capacity released; finalizing compile.
    Released = 3,
}

impl AdmissionPhase {
    #[must_use]
    pub const fn to_wire(self) -> u32 {
        self as u32
    }

    #[must_use]
    pub const fn from_wire(raw: u32) -> Option<Self> {
        match raw {
            0 => Some(Self::Preparing),
            1 => Some(Self::Queued),
            2 => Some(Self::HoldingCapacity),
            3 => Some(Self::Released),
            _ => None,
        }
    }

    #[must_use]
    pub const fn is_waiting(self) -> bool {
        matches!(self, Self::Preparing | Self::Queued)
    }
}

#[derive(Default)]
struct Registry {
    next: u64,
    entries: BTreeMap<u64, Entry>,
    frontend_ms: BTreeMap<String, u128>,
    admissions: u64,
    completions: u64,
    recent: VecDeque<Instant>,
    weighted_grants: u64,
    full_width_grants: u64,
}
struct Entry {
    wait_us: u128,
    launched: Option<(String, Instant)>,
    caller: Option<crate::frontend_budget::Limits>,
    token: String,
    unit: String,
    held_units: u32,
    since: Instant,
    phase: AdmissionPhase,
    /// Compiler slots this request asks for (soldr#4331); 1 until weighed.
    weight: u32,
}
fn registry() -> &'static Mutex<Registry> {
    static REGISTRY: OnceLock<Mutex<Registry>> = OnceLock::new();
    REGISTRY.get_or_init(Mutex::default)
}
pub(crate) struct CompileGuard(pub(crate) u64);
pub(crate) fn register_request(req: &mut crate::daemon::protocol::CompileRequest) -> CompileGuard {
    let token = req
        .env
        .iter()
        .find(|(k, _)| k == CLIENT_TOKEN)
        .map(|(_, v)| v.clone())
        .unwrap_or_default();
    req.env.retain(|(k, _)| k != CLIENT_TOKEN);
    let unit = crate::amalgamation::rust_crate_name(&req.args)
        .unwrap_or_default()
        .to_string();
    let guard = register(token, unit);
    if let Some(limits) = crate::frontend_budget::take_client_limits(&mut req.env) {
        if let Some(entry) = registry().lock().entries.get_mut(&guard.0) {
            entry.caller = Some(limits);
        }
    }
    guard
}

/// The scheduler reads this snapshot after all admission waits have finished.
pub(crate) fn frontend_request(
    unit: Option<&str>,
) -> Option<(crate::frontend_budget::Limits, usize, Option<u128>, u128)> {
    CURRENT
        .try_with(|id| {
            let mut r = registry().lock();
            let entry = r.entries.get_mut(id)?;
            let caller = entry.caller?;
            let wait_us = entry.wait_us;
            entry.launched = unit.map(|key| (key.to_owned(), Instant::now()));
            let queued = r
                .entries
                .values()
                .filter(|e| e.phase == AdmissionPhase::Queued)
                .count();
            let previous = unit.and_then(|key| r.frontend_ms.get(key).copied());
            Some((caller, queued, previous, wait_us))
        })
        .ok()
        .flatten()
}
fn register(token: String, unit: String) -> CompileGuard {
    let mut r = registry().lock();
    r.next += 1;
    let id = r.next;
    r.entries.insert(
        id,
        Entry {
            wait_us: 0,
            launched: None,
            caller: None,
            token,
            unit,
            held_units: 0,
            since: Instant::now(),
            phase: AdmissionPhase::Preparing,
            weight: 1,
        },
    );
    CompileGuard(id)
}
impl CompileGuard {
    pub(crate) fn complete(&self) {
        let mut r = registry().lock();
        r.completions += 1;
        r.recent.push_back(Instant::now());
        trim_recent(&mut r);
    }
}
impl Drop for CompileGuard {
    fn drop(&mut self) {
        registry().lock().entries.remove(&self.0);
    }
}
pub(crate) fn queued(weight: u32) {
    let _ = CURRENT.try_with(|id| {
        if let Some(entry) = registry().lock().entries.get_mut(id) {
            entry.phase = AdmissionPhase::Queued;
            entry.since = Instant::now();
            entry.weight = weight;
        }
    });
}

pub(crate) fn acquired(units: usize, units_per_slot: usize, full_width: bool) -> Option<u64> {
    CURRENT
        .try_with(|id| {
            let mut registry = registry().lock();
            if let Some(entry) = registry.entries.get_mut(id) {
                entry.held_units = units as u32;
                entry.weight = units.div_ceil(units_per_slot) as u32;
                entry.phase = AdmissionPhase::HoldingCapacity;
                entry.wait_us = entry.since.elapsed().as_micros();
                entry.since = Instant::now();
                let weighted = entry.weight > 1;
                registry.admissions += 1;
                registry.weighted_grants += u64::from(weighted);
                registry.full_width_grants += u64::from(full_width);
            }
            *id
        })
        .ok()
}

pub(crate) fn frontend_grant(id: u64, units: usize, per_slot: usize) {
    if let Some(entry) = registry().lock().entries.get_mut(&id) {
        entry.held_units = units as u32;
        entry.weight = units.div_ceil(per_slot) as u32;
    }
}

pub(crate) fn release(id: u64) {
    let mut r = registry().lock();
    if let Some(entry) = r.entries.get_mut(&id) {
        entry.phase = AdmissionPhase::Released;
        entry.held_units = 0;
        entry.since = Instant::now();
        if let Some((key, started)) = entry.launched.take() {
            // Bounded hints only. A cache hit never starts this timer.
            if r.frontend_ms.len() >= 4096 && !r.frontend_ms.contains_key(&key) {
                r.frontend_ms.pop_first();
            }
            r.frontend_ms.insert(key, started.elapsed().as_millis());
        }
    }
}

fn trim_recent(r: &mut Registry) {
    while r
        .recent
        .front()
        .is_some_and(|t| t.elapsed().as_secs() >= 60)
    {
        r.recent.pop_front();
    }
}
#[cfg(test)]
pub(crate) fn snapshot() -> WireAdmissionProgress {
    snapshot_with_adaptive(None)
}

pub(crate) fn snapshot_with_adaptive(
    adaptive: Option<crate::core::wire::proto::WireAdaptiveAdmission>,
) -> WireAdmissionProgress {
    let mut r = registry().lock();
    trim_recent(&mut r);
    let mut position = 0;
    let mut oldest = 0;
    let mut running = 0;
    let (mut weighted_waiting, mut weighted_running, mut slots_held) = (0, 0, 0);
    let waits = r
        .entries
        .values()
        .map(|entry| {
            let waited_secs = entry.since.elapsed().as_secs();
            match entry.phase {
                AdmissionPhase::HoldingCapacity => {
                    running += 1;
                    slots_held += entry.weight;
                    if entry.weight > 1 {
                        weighted_running += 1;
                    }
                }
                AdmissionPhase::Preparing | AdmissionPhase::Queued => {
                    if entry.phase == AdmissionPhase::Queued && entry.weight > 1 {
                        weighted_waiting += 1;
                    }
                    position += 1;
                    oldest = oldest.max(waited_secs);
                }
                AdmissionPhase::Released => {}
            }
            WireCompileWait {
                token: entry.token.clone(),
                phase: entry.phase.to_wire(),
                position: if entry.phase.is_waiting() {
                    position
                } else {
                    0
                },
                waited_secs,
                unit: entry.unit.clone(),
                held_units: entry.held_units,
            }
        })
        .collect();
    WireAdmissionProgress {
        queued: position,
        running,
        oldest_wait_secs: oldest,
        admissions: r.admissions,
        completions: r.completions,
        completions_last_minute: r.recent.len() as u64,
        waits,
        weighted_waiting,
        weighted_running,
        slots_held,
        weighted_grants: r.weighted_grants,
        full_width_grants: r.full_width_grants,
        adaptive,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::future::Future;
    #[test]
    fn resident_compile_admission_queued_clients_progress_and_cancel_cleanly() {
        kernal_api::rt::tokio::runtime::Runtime::new()
            .unwrap()
            .block_on(async {
                let gate = crate::resident_compile_admission::ResidentCompileAdmission::new(1);
                let held = gate.acquire_compiler().await.unwrap();
                let mut guards: Vec<_> = (0..3)
                    .map(|n| register(format!("queue-test-{n}"), String::new()))
                    .collect();
                let mut waiters: Vec<_> = guards
                    .iter()
                    .map(|guard| Box::pin(CURRENT.scope(guard.0, gate.acquire_compiler())))
                    .collect();
                for waiter in &mut waiters {
                    let polled =
                        std::future::poll_fn(|cx| std::task::Poll::Ready(waiter.as_mut().poll(cx)))
                            .await;
                    assert!(polled.is_pending());
                }
                let queued = snapshot();
                let own: Vec<_> = queued
                    .waits
                    .iter()
                    .filter(|w| w.token.starts_with("queue-test-"))
                    .collect();
                assert_eq!(own.len(), 3);
                assert!(own.iter().all(|w| w.phase == 1));
                drop(waiters.remove(1));
                drop(guards.remove(1));
                assert_eq!(
                    snapshot()
                        .waits
                        .iter()
                        .filter(|w| w.token.starts_with("queue-test-"))
                        .count(),
                    2
                );
                drop(held);
                for (waiter, guard) in waiters.into_iter().zip(guards) {
                    let permit = waiter.await.unwrap();
                    let admitted = snapshot();
                    assert!(admitted
                        .waits
                        .iter()
                        .any(|w| w.token.starts_with("queue-test-") && w.phase == 2));
                    guard.complete();
                    drop(permit);
                }
                assert!(!snapshot()
                    .waits
                    .iter()
                    .any(|w| w.token.starts_with("queue-test-")));
            });
    }

    #[test]
    fn admission_phase_transitions_and_wire_round_trip() {
        for (phase, wire, waiting) in [
            (AdmissionPhase::Preparing, 0, true),
            (AdmissionPhase::Queued, 1, true),
            (AdmissionPhase::HoldingCapacity, 2, false),
            (AdmissionPhase::Released, 3, false),
        ] {
            assert_eq!(phase.to_wire(), wire);
            assert_eq!(AdmissionPhase::from_wire(wire), Some(phase));
            assert_eq!(phase.is_waiting(), waiting);
        }
        assert_eq!(AdmissionPhase::from_wire(4), None);

        kernal_api::rt::tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap()
            .block_on(async {
                let guard = register("phase-transition-test".into(), "demo".into());
                let find_phase = || {
                    snapshot()
                        .waits
                        .into_iter()
                        .find(|w| w.token == "phase-transition-test")
                        .and_then(|w| AdmissionPhase::from_wire(w.phase))
                };
                assert_eq!(find_phase(), Some(AdmissionPhase::Preparing));
                CURRENT
                    .scope(guard.0, async {
                        queued(2);
                        assert_eq!(find_phase(), Some(AdmissionPhase::Queued));
                        let id = acquired(2, 1, false).expect("acquired id");
                        assert_eq!(find_phase(), Some(AdmissionPhase::HoldingCapacity));
                        release(id);
                        assert_eq!(find_phase(), Some(AdmissionPhase::Released));
                    })
                    .await;
                drop(guard);
                assert_eq!(find_phase(), None);
            });
    }
}
