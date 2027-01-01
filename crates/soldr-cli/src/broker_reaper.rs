//! Owner-death reaping for broker routes (soldr#3054).
//!
//! The broker watches requester lifetimes on behalf of all routes rather than
//! relying on per-daemon self-watches: it receives kernel-verified peer PIDs
//! (`SO_PEERCRED` on Unix, `GetNamedPipeClientProcessId` on Windows), runs a
//! single watcher instead of N daemon timers, is the parent process (able to
//! signal and reap on Unix), and can terminate wedged daemons. Unix has no
//! general kernel mechanism tying an unrelated process to a caller's death
//! (`PR_SET_PDEATHSIG` binds only to the immediate parent thread), so a
//! broker-side watcher is required across platforms.
//!
//! ## Identity & liveness invariants
//!
//! * Handle-based probes go through `running_process::verify_pid::process_is_alive`
//!   (pidfd on Linux, kqueue on macOS, process handle on Windows).
//! * Requesters are keyed by [`PidKey`] (`(pid, start_token)` resolved at
//!   record time via `platform::process::inspect::process_start_token`), so
//!   kernel PID reuse cannot keep a dead route alive ([`requester_is_alive`]).
//! * If `start_token` cannot be resolved at record time, the entry is stored
//!   as [`RequesterKey::Unidentified`], permanently exempting the route from
//!   [`RouteVerdict::Reap`].

use std::collections::{BTreeMap, BTreeSet};
use std::sync::Arc;
use std::time::{Duration, Instant};

use crate::platform::sync::Mutex;
use running_process::broker::server::BackendRegistry;

/// A PID paired with the process-creation token resolved when it was
/// recorded, so a later kernel PID reuse cannot be mistaken for the same
/// process. See the module-level "PID-Key, not bare PID" section.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub(crate) struct PidKey {
    pub(crate) pid: u32,
    pub(crate) start_token: u64,
}

/// What was captured for one route request.
///
/// `Unidentified` covers a pid whose start token could not be resolved at
/// record time -- the connecting process raced its own exit, or the
/// platform probe failed for some other reason. Its pid is deliberately not
/// retained: without a token there is no way to tell this pid apart from an
/// unrelated later process that reuses the same number, so nothing safe can
/// be done with it except never claim the route it is part of has emptied.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum RequesterKey {
    /// A requester whose `(pid, start_token)` identity is known.
    Identified(PidKey),
    /// A requester recorded, but whose identity could not be resolved.
    Unidentified,
}

/// How long a route with no live requester is kept before it is reaped.
///
/// Not zero. A build that finishes and immediately starts another would
/// otherwise pay a cold daemon start each time: process spawn, route
/// acquisition, and daemon bringup, whose phases are recorded in
/// `daemon-bringup.jsonl` (soldr#3163). That once included a full executable
/// image hash per start (soldr#2517); the broker's hash is now memoized per
/// inode (soldr#2521/#2996) and the daemon's per-start SHA-256 dropped from
/// ~2.9s to ~0.13s (soldr#3173), so the start is cheaper than it was but still
/// real. The grace window costs an idle daemon for its duration and saves that
/// start for every caller that comes back inside it.
pub(crate) const DEFAULT_GRACE: Duration = Duration::from_secs(120);

/// What a route's requesters look like right now.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub(crate) enum RouteVerdict {
    /// At least one requester is alive, or a requester was recorded whose
    /// identity could not be resolved. Nothing to do either way -- see
    /// [`RequesterKey::Unidentified`] for why the second case must never
    /// progress to [`RouteVerdict::Reap`], however long it persists.
    Live,
    /// Every requester is gone, but the grace window has not elapsed.
    Draining,
    /// Every requester is gone and the grace window has elapsed.
    Reap,
}

/// The requesters of one route, and when one of them was last known alive.
#[derive(Debug, Clone)]
pub(crate) struct RouteOwners {
    requesters: BTreeSet<PidKey>,
    /// Sticky once set: this route has, at some point, recorded a requester
    /// whose start token could not be resolved. There is no way to later
    /// prove that unnamed process exited, so this can never be cleared and
    /// the route can never reach `Reap` while it is set. Killing a daemon
    /// whose owner cannot be re-identified is worse than leaking one.
    has_unidentified_requester: bool,
    /// The most recent moment this route was known to have a live requester.
    ///
    /// Deliberately not "when the route became empty", which the broker
    /// cannot know: a requester dies between sweeps and leaves no timestamp
    /// behind. Measuring from the last *observation* of liveness bounds the
    /// error at one sweep interval and never reaps early. Measuring from the
    /// first sweep that noticed emptiness would restart the clock on every
    /// tick of a broker that sweeps more often than the grace window, and
    /// nothing would ever be reaped.
    last_live_at: Instant,
    /// Consecutive reap sweeps on which this route's daemon could not say
    /// whether it is busy (soldr#3815). Reset by any answer and by any new
    /// request; see [`MAX_UNANSWERED_BUSY_PROBES`].
    unanswered_busy_probes: u32,
    /// Monotonic counter bumped on every [`RouteOwnership::record_request`]
    /// so the reaper can detect a fresh requester arriving during graceful
    /// drain and avoid forgetting the route (soldr#5665).
    request_seq: u64,
}

impl RouteOwners {
    fn new(first: RequesterKey, now: Instant) -> Self {
        let mut owners = Self {
            requesters: BTreeSet::new(),
            has_unidentified_requester: false,
            last_live_at: now,
            unanswered_busy_probes: 0,
            request_seq: 1,
        };
        owners.record(first);
        owners
    }

    fn record(&mut self, key: RequesterKey) {
        match key {
            RequesterKey::Identified(pid_key) => {
                self.requesters.insert(pid_key);
            }
            RequesterKey::Unidentified => {
                self.has_unidentified_requester = true;
            }
        }
    }

    /// Identified-requester count, for diagnostics and tests. Does not
    /// reflect an unidentified requester, which is never added to the set --
    /// see [`RouteOwners::has_unidentified_requester`].
    #[cfg(test)]
    pub(crate) fn len(&self) -> usize {
        self.requesters.len()
    }

    /// Whether this route has ever recorded a requester whose identity could
    /// not be resolved. For diagnostics and tests.
    #[cfg(test)]
    pub(crate) fn has_unidentified_requester(&self) -> bool {
        self.has_unidentified_requester
    }
}

/// Per-route requester table.
///
/// Keyed by service name, which is what both the registry and the Hello
/// payload agree on.
#[derive(Debug, Default)]
pub(crate) struct RouteOwnership {
    routes: BTreeMap<String, RouteOwners>,
    /// Routes whose backend daemon has been claimed for graceful shutdown by
    /// the reaper and must not be served to new clients until exit + prune
    /// completes (soldr#5665).
    quarantined: BTreeSet<String>,
}

impl RouteOwnership {
    pub(crate) fn new() -> Self {
        Self::default()
    }

    /// Record that a requester asked for `service_name`.
    ///
    /// `key` must already be resolved by the caller -- see the module-level
    /// "PID-Key, not bare PID" docs for why resolution has to happen at the
    /// moment of the request, while the requester is known to be alive,
    /// rather than lazily inside this method or later at sweep time. By the
    /// time a sweep runs, the requester may already be gone and its start
    /// token unrecoverable, which would make "cannot resolve now" (a
    /// judgement call about the present) indistinguishable from "was never
    /// resolvable" (a fact about the past) -- exactly the ambiguity
    /// `RequesterKey::Unidentified` exists to keep out of this table.
    ///
    /// A route accumulates requesters over its life. The canonical route for
    /// the user's own root is asked for by every build, so it keeps acquiring
    /// live requesters and never reaches an empty set for long; a fixture
    /// route is asked for exactly once, by a process that will not come back.
    /// The same rule therefore covers both without needing to tell them apart
    /// by path, which would be a heuristic about directory names.
    pub(crate) fn record_request(&mut self, service_name: &str, key: RequesterKey, now: Instant) {
        match self.routes.get_mut(service_name) {
            Some(owners) => {
                owners.record(key);
                owners.last_live_at = now;
                owners.unanswered_busy_probes = 0;
                owners.request_seq = owners.request_seq.wrapping_add(1);
            }
            None => {
                self.routes
                    .insert(service_name.to_string(), RouteOwners::new(key, now));
            }
        }
    }

    /// Every identified requester across all routes, for a liveness probe
    /// that must run with the table lock released ([`sweep_routes`]).
    pub(crate) fn requester_keys(&self) -> BTreeSet<PidKey> {
        self.routes
            .values()
            .flat_map(|owners| owners.requesters.iter().copied())
            .collect()
    }

    /// Drop requesters that have exited and classify each route.
    ///
    /// `is_alive` is injected so the decision logic is testable without
    /// spawning processes; production passes the handle-based, token-checking
    /// probe ([`requester_is_alive`]).
    pub(crate) fn sweep(
        &mut self,
        now: Instant,
        grace: Duration,
        mut is_alive: impl FnMut(PidKey) -> bool,
    ) -> Vec<(String, RouteVerdict)> {
        let mut verdicts = Vec::with_capacity(self.routes.len());
        for (service_name, owners) in &mut self.routes {
            owners.requesters.retain(|key| is_alive(*key));
            let verdict = if owners.has_unidentified_requester {
                // Never reap: see `RouteOwners::has_unidentified_requester`
                // and `RequesterKey::Unidentified`. Treated the same as a
                // live requester for the timestamp too, so a route that
                // later does resolve every other requester does not fall
                // straight into `Reap` on the strength of a stale timestamp.
                owners.last_live_at = now;
                RouteVerdict::Live
            } else if owners.requesters.is_empty() {
                if now.saturating_duration_since(owners.last_live_at) >= grace {
                    RouteVerdict::Reap
                } else {
                    RouteVerdict::Draining
                }
            } else {
                owners.last_live_at = now;
                RouteVerdict::Live
            };
            verdicts.push((service_name.clone(), verdict));
        }
        verdicts
    }

    /// Record that `service_name` was observed in use at `now`, restarting its
    /// grace window (soldr#3815). The daemon, not the requester table, is the
    /// authority on whether a route is in use: a requester that exited can
    /// leave compiles running on the daemon it started.
    pub(crate) fn mark_live(&mut self, service_name: &str, now: Instant) {
        if let Some(owners) = self.routes.get_mut(service_name) {
            owners.last_live_at = now;
            owners.unanswered_busy_probes = 0;
        }
    }

    /// Record one more consecutive sweep on which the route's daemon could
    /// not say whether it is busy; returns the new count.
    pub(crate) fn note_unanswered_busy_probe(&mut self, service_name: &str) -> u32 {
        self.routes.get_mut(service_name).map_or(0, |owners| {
            owners.unanswered_busy_probes = owners.unanswered_busy_probes.saturating_add(1);
            owners.unanswered_busy_probes
        })
    }

    /// The daemon answered the busy probe: its silence streak is over.
    pub(crate) fn clear_unanswered_busy_probes(&mut self, service_name: &str) {
        if let Some(owners) = self.routes.get_mut(service_name) {
            owners.unanswered_busy_probes = 0;
        }
    }

    /// Forget a route once its daemon is gone.
    #[cfg(test)]
    pub(crate) fn forget(&mut self, service_name: &str) {
        self.routes.remove(service_name);
        self.quarantined.remove(service_name);
    }

    /// True while the reaper is draining this route's daemon and new clients
    /// must not dial the stopping backend (soldr#5665).
    pub(crate) fn is_quarantined(&self, service_name: &str) -> bool {
        self.quarantined.contains(service_name)
    }

    /// Re-verify under lock that `service_name` is still requester-free and
    /// past `grace`, then quarantine it before stopping its daemon (soldr#5665).
    /// Returns the claimed `request_seq` token needed for [`Self::finish_reap`].
    pub(crate) fn claim_reap(
        &mut self,
        service_name: &str,
        now: Instant,
        grace: Duration,
    ) -> Option<u64> {
        let owners = self.routes.get(service_name)?;
        if owners.has_unidentified_requester
            || !owners.requesters.is_empty()
            || now.saturating_duration_since(owners.last_live_at) < grace
        {
            return None;
        }
        let seq = owners.request_seq;
        self.quarantined.insert(service_name.to_string());
        Some(seq)
    }

    /// Lift quarantine without forgetting `service_name` (panic-safety guard).
    fn unquarantine(&mut self, service_name: &str) {
        self.quarantined.remove(service_name);
    }

    /// Lift quarantine and forget `service_name` ONLY if no fresh requester
    /// arrived while its daemon was draining (soldr#5665).
    pub(crate) fn finish_reap(&mut self, service_name: &str, claimed_seq: u64) -> bool {
        self.quarantined.remove(service_name);
        let unchanged = self.routes.get(service_name).is_some_and(|owners| {
            owners.request_seq == claimed_seq
                && owners.requesters.is_empty()
                && !owners.has_unidentified_requester
        });
        if unchanged {
            self.routes.remove(service_name);
        }
        unchanged
    }

    /// Requester table for one route, for diagnostics and tests.
    #[cfg(test)]
    pub(crate) fn owners_of(&self, service_name: &str) -> Option<&RouteOwners> {
        self.routes.get(service_name)
    }

    /// Number of routes being tracked.
    pub(crate) fn len(&self) -> usize {
        self.routes.len()
    }

    /// Every tracked route, live or draining. The daemon-disk sweep treats
    /// all of them as in use (soldr#3251).
    pub(crate) fn service_names(&self) -> impl Iterator<Item = &str> {
        self.routes.keys().map(String::as_str)
    }
}

/// Resolve `pid` into a [`RequesterKey`] right now.
///
/// Kept here, not inlined at the one call site (`BrokerState::
/// record_route_request`), so the "resolve immediately, while the peer is
/// known alive" contract from the module-level "PID-Key, not bare PID" docs
/// has a single named place to read and to change.
pub(crate) fn resolve_requester_key(pid: u32) -> RequesterKey {
    match crate::platform::process::inspect::process_start_token(pid) {
        Some(start_token) => RequesterKey::Identified(PidKey { pid, start_token }),
        None => RequesterKey::Unidentified,
    }
}

/// Liveness through `running_process`'s handle-based probe, corroborated by
/// the PID-Key: the pid must both be alive AND its current start token must
/// still equal the one resolved when the requester was recorded. Either
/// check alone is reuse-vulnerable in a different way -- a handle-based
/// liveness probe on a bare pid still cannot tell "the process I remember"
/// from "a different process the kernel later gave the same number" -- so
/// both must hold.
///
/// Kept as a named function so the reaper's production wiring names the
/// reuse-safe path explicitly, and so a future move to `kernal-api` has one
/// call site to change (zackees/kernal-api#67).
pub(crate) fn requester_is_alive(key: PidKey) -> bool {
    running_process::broker::backend_lifecycle::verify_pid::process_is_alive(key.pid)
        && crate::platform::process::inspect::process_start_token(key.pid) == Some(key.start_token)
}

/// How often the broker looks for routes whose requesters have all exited.
///
/// Well below the grace window, so the reap lands within one interval of the
/// window elapsing rather than one interval after it.
pub(crate) const REAP_SWEEP_INTERVAL: Duration = Duration::from_secs(30);

/// Note that `pid` asked for `service_name`.
///
/// The pid comes from `PeerIdentity`, which the accept loop reads from
/// platform IPC credentials, so it identifies the process on the other
/// end of this socket and cannot be spoofed by its payload.
pub(crate) fn record_route_request(
    route_owners: &Mutex<RouteOwnership>,
    service_name: &str,
    pid: u32,
) {
    let key = resolve_requester_key(pid);
    route_owners
        .lock()
        .record_request(service_name, key, Instant::now());
}

/// What a route's daemon reports about its own workload (soldr#3815).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum DaemonLoad {
    /// Compiles or maintenance are active: the route is still in use.
    Busy,
    /// The daemon answered and has nothing in flight, or is not running.
    Idle,
    /// The daemon could not be asked (timeout, protocol error), or answered
    /// without both activity fields (an image that predates them). Fail safe:
    /// a daemon that cannot be shown idle is not reaped on this sweep -- but
    /// only for [`MAX_UNANSWERED_BUSY_PROBES`] sweeps in a row.
    Unknown,
}

/// Consecutive unanswered busy probes after which a requester-free route is
/// reaped anyway (soldr#3815).
///
/// `Unknown` alone used to defer forever, so a daemon that never answers --
/// a fixture daemon from an older image, or one wedged on its control
/// socket -- leaked until someone killed it by hand (observed: eight
/// back-to-back "could not ask" sweeps on one route, ended only by a manual
/// `soldr daemon stop`). By the time a route is a reap candidate every
/// requester has already been gone for the full grace window, so after this
/// many further sweeps (~2 min at [`REAP_SWEEP_INTERVAL`]) silence is treated
/// as idleness. Any answer, or any new request, resets the count.
pub(crate) const MAX_UNANSWERED_BUSY_PROBES: u32 = 4;

/// Drop reap candidates whose daemon is still working.
///
/// `probe` runs without the table lock held (it is socket I/O that may take
/// seconds, and every route request needs that lock). A `Busy` route has its
/// grace window restarted, so it is reaped only after it has been idle, and
/// requester-free, for the full window. `Unknown` is skipped without touching
/// the window so the next sweep asks again, until it has gone unanswered for
/// [`MAX_UNANSWERED_BUSY_PROBES`] consecutive sweeps; then it is reaped.
pub(crate) fn defer_busy_candidates(
    route_owners: &Mutex<RouteOwnership>,
    candidates: Vec<String>,
    now: Instant,
    mut probe: impl FnMut(&str) -> DaemonLoad,
) -> Vec<String> {
    let mut reapable = Vec::new();
    for service_name in candidates {
        match probe(&service_name) {
            DaemonLoad::Idle => {
                route_owners
                    .lock()
                    .clear_unanswered_busy_probes(&service_name);
                reapable.push(service_name);
            }
            DaemonLoad::Busy => {
                println!(
                    "soldr broker: route {service_name} has no live requester but its daemon \
                     is busy (in-flight compiles, maintenance, or active leases); keeping it \
                     (soldr#3815, soldr#5665)"
                );
                route_owners.lock().mark_live(&service_name, now);
            }
            DaemonLoad::Unknown => {
                let unanswered = route_owners
                    .lock()
                    .note_unanswered_busy_probe(&service_name);
                if unanswered >= MAX_UNANSWERED_BUSY_PROBES {
                    println!(
                        "soldr broker: daemon of route {service_name} has not said whether it \
                         is busy for {unanswered} sweeps and has no live requester; reaping it \
                         (soldr#3815)"
                    );
                    reapable.push(service_name);
                } else {
                    println!(
                        "soldr broker: could not ask daemon of route {service_name} whether it \
                         is busy; not reaping this sweep ({unanswered}/\
                         {MAX_UNANSWERED_BUSY_PROBES}) (soldr#3815)"
                    );
                }
            }
        }
    }
    reapable
}

/// Ask the daemon behind `service_name` whether it has work in flight.
/// The one place the broker's `BackendRegistry` lock is taken outside
/// `broker_server`. Its type is fixed by `running_process`, which locks it
/// itself, so it cannot move behind `soldr_platform::sync` (soldr#3836).
/// Callers hold it only for an in-memory lookup or prune.
#[cfg_attr(
    dylint_lib = "soldr_dylints",
    expect(ban_raw_sync_primitive, reason = "reviewed soldr_dylints exception")
)]
pub(crate) fn lock_registry(
    registry: &std::sync::Mutex<BackendRegistry>,
) -> std::sync::MutexGuard<'_, BackendRegistry> {
    registry
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
}

fn daemon_load(
    compiles: Option<u32>,
    maintenance: Option<bool>,
    active_resident_leases: Option<u32>,
    has_active_build_lease: Option<bool>,
) -> DaemonLoad {
    match (
        compiles,
        maintenance,
        active_resident_leases,
        has_active_build_lease,
    ) {
        (Some(1..), _, _, _)
        | (_, Some(true), _, _)
        | (_, _, Some(1..), _)
        | (_, _, _, Some(true)) => DaemonLoad::Busy,
        (Some(0), Some(false), Some(0), Some(false)) => DaemonLoad::Idle,
        // Legacy images did not answer all activity questions.
        _ => DaemonLoad::Unknown,
    }
}

fn probe_daemon_load(
    registry: &std::sync::Mutex<BackendRegistry>,
    service_name: &str,
) -> DaemonLoad {
    use crate::daemon::client::{status_direct, ClientError};

    let endpoint = {
        let registry = lock_registry(registry);
        let found = registry.iter().find_map(|(key, handle)| {
            (key.service_name == service_name).then(|| {
                crate::daemon::session_endpoint::SessionEndpoint::from_host_wire(
                    &handle.daemon_process.ipc_endpoint.path,
                )
                .control_endpoint()
            })
        });
        found
    };
    // No registry entry: no daemon for the reaper to stop.
    let Some(endpoint) = endpoint else {
        return DaemonLoad::Idle;
    };
    match status_direct(&endpoint.dialable_path()) {
        Ok(info) => daemon_load(
            info.in_flight_compiles,
            info.maintenance_active,
            info.active_resident_leases,
            info.has_active_build_lease,
        ),
        Err(ClientError::NotRunning) => DaemonLoad::Idle,
        Err(_) => DaemonLoad::Unknown,
    }
}

/// How long the reaper waits for an idle daemon that acknowledged graceful
/// shutdown to finish flushing before escalating to SIGTERM.
///
/// Matches `SHUTDOWN_COMPILE_DRAIN` (60s) and sits well above observed
/// 15.8-27.8s depgraph flushes on loaded hosts so the reaper does not SIGTERM
/// a flushing daemon mid-checkpoint and lose its depgraph (soldr#5665).
/// Because the backend is quarantined before `Shutdown` is sent, new clients
/// never dial its aborted accept loops during this drain window.
pub(crate) const REAP_GRACEFUL_DRAIN_TIMEOUT: Duration = Duration::from_secs(60);

/// How long the reaper waits for a daemon to exit after `SIGTERM` (which takes
/// the fast-exit path) before continuing with `BackendRegistry::prune_stale`.
const REAP_TERMINATE_WAIT_TIMEOUT: Duration = Duration::from_secs(5);

/// Wait for a reaped daemon to exit before `BackendRegistry::prune_stale` runs,
/// escalating to `terminate` if graceful drain outlives `drain_timeout`.
pub(crate) fn wait_for_reaped_daemon_exit(
    pid: u32,
    graceful: bool,
    drain_timeout: Duration,
    terminate_timeout: Duration,
    mut wait_exit: impl FnMut(u32, Duration) -> bool,
    mut terminate: impl FnMut(u32),
) -> bool {
    if graceful {
        if wait_exit(pid, drain_timeout) {
            return true;
        }
        terminate(pid);
    }
    wait_exit(pid, terminate_timeout)
}

/// Stop one idle daemon so it keeps its compile cache (soldr#4153).
///
/// A graceful `Shutdown` request lets the daemon flush the zccache depgraph
/// on its ordinary exit path. SIGTERM takes the fast-exit path (soldr#3059),
/// which skips that flush, so a reaped daemon used to drop every compile
/// context recorded since zccache's last periodic (300 s) save, and the next
/// build missed every unit with `context_not_found`. The daemon is idle here
/// (busy routes were deferred above), so the drain is cheap. SIGTERM remains
/// the fallback when the request cannot be delivered.
pub(crate) fn stop_idle_daemon(pid: u32, endpoint: &str, terminate: impl FnOnce(u32)) -> bool {
    if crate::daemon::client::shutdown_direct(std::path::Path::new(endpoint)).is_ok() {
        return true;
    }
    terminate(pid);
    false
}

/// [`RouteOwnership::sweep`] with every liveness probe run outside the table
/// lock (soldr#4198).
///
/// `is_alive` reads `/proc` (the start token) for each requester, and the
/// table lock is a watchdog-bounded critical section that every route request
/// takes: on a loaded host with many requesters, probing under it can pass
/// the 15 s hold limit and abort the broker. So the keys are copied out, the
/// probes run unlocked, and the sweep applies the verdicts with a pure
/// lookup. A requester recorded after the copy was not probed and is kept
/// alive until the next sweep.
pub(crate) fn sweep_routes(
    route_owners: &Mutex<RouteOwnership>,
    now: Instant,
    grace: Duration,
    mut is_alive: impl FnMut(PidKey) -> bool,
) -> Vec<(String, RouteVerdict)> {
    let keys = route_owners.lock().requester_keys();
    let dead: BTreeSet<PidKey> = keys.into_iter().filter(|key| !is_alive(*key)).collect();
    route_owners
        .lock()
        .sweep(now, grace, |key| !dead.contains(&key))
}

struct ClaimedReap {
    claimed_seq: u64,
    daemon: Option<(u32, String)>,
}

struct QuarantineGuard<'a> {
    route_owners: &'a Mutex<RouteOwnership>,
    service_name: &'a str,
    active: bool,
}

impl Drop for QuarantineGuard<'_> {
    fn drop(&mut self) {
        if self.active {
            self.route_owners.lock().unquarantine(self.service_name);
        }
    }
}

/// Atomically re-check `route_owners` under lock, mark `service_name` as
/// quarantined, and remove/quarantine its backend from `BackendRegistry`
/// BEFORE sending `Shutdown` (soldr#5665).
///
/// Lock order is strictly `route_owners` -> `registry` (in-memory only, zero
/// IPC or process syscalls under lock).
fn claim_and_quarantine_idle_backend(
    route_owners: &Mutex<RouteOwnership>,
    registry: &std::sync::Mutex<BackendRegistry>,
    service_name: &str,
    now: Instant,
    grace: Duration,
) -> Option<ClaimedReap> {
    let mut owners = route_owners.lock();
    let claimed_seq = owners.claim_reap(service_name, now, grace)?;
    let mut reg = lock_registry(registry);
    reg.prune_stale();
    let daemon = reg.iter().find_map(|(key, handle)| {
        (key.service_name == service_name).then(|| {
            (
                handle.daemon_process.pid,
                crate::daemon::session_endpoint::SessionEndpoint::from_host_wire(
                    &handle.daemon_process.ipc_endpoint.path,
                )
                .control_endpoint()
                .dialable(),
            )
        })
    });
    // `BackendRegistry` in `running-process` only exposes `prune_stale()`,
    // which keeps live PIDs while they flush. When `service_name` is the only
    // registered route, clear the registry immediately so no new dial can
    // select the stopping daemon. When other live routes coexist,
    // `owners.quarantined` blocks `service_name` until its daemon exits and
    // `prune_stale()` drops the dead entry.
    if daemon.is_some() && reg.iter().all(|(key, _)| key.service_name == service_name) {
        *reg = BackendRegistry::new();
    }
    Some(ClaimedReap {
        claimed_seq,
        daemon,
    })
}

/// Reap one idle candidate with injectable stop/wait/terminate hooks so unit
/// tests can deterministically assert atomic quarantine before `Shutdown` and
/// concurrent requester arrival during probe or drain (soldr#5665).
#[expect(
    clippy::too_many_arguments,
    reason = "injectable test seam for deterministic reaper ordering (soldr#5665)"
)]
pub(crate) fn reap_idle_candidate_with(
    route_owners: &Mutex<RouteOwnership>,
    registry: &std::sync::Mutex<BackendRegistry>,
    service_name: &str,
    now: Instant,
    grace: Duration,
    drain_timeout: Duration,
    terminate_timeout: Duration,
    stop_daemon: impl FnOnce(u32, &str) -> bool,
    wait_exit: impl FnMut(u32, Duration) -> bool,
    terminate: impl FnMut(u32),
) -> bool {
    let Some(claimed) =
        claim_and_quarantine_idle_backend(route_owners, registry, service_name, now, grace)
    else {
        return false;
    };
    let mut guard = QuarantineGuard {
        route_owners,
        service_name,
        active: true,
    };
    if let Some((pid, endpoint)) = claimed.daemon {
        let graceful = stop_daemon(pid, &endpoint);
        // Wait for the stopped daemon to exit before pruning the registry:
        // `prune_stale` only drops entries whose PID is dead.
        wait_for_reaped_daemon_exit(
            pid,
            graceful,
            drain_timeout,
            terminate_timeout,
            wait_exit,
            terminate,
        );
    }
    // Drop exited backends while quarantine is still active so waiting clients
    // never race into a dead entry in a multi-route registry.
    {
        let mut reg = lock_registry(registry);
        reg.prune_stale();
    }
    guard.active = false;
    // Forget the route ONLY if no fresh requester arrived during drain
    // (soldr#5665). Keeping a newly arrived requester preserves route ownership
    // for the replacement daemon it is about to launch.
    route_owners
        .lock()
        .finish_reap(service_name, claimed.claimed_seq);
    true
}

/// Stop the daemons of routes whose requesters have all exited.
///
/// Returns the service names reaped, for the log line and for tests.
/// Termination is graceful first: a daemon asked to stop flushes its
/// caches ([`stop_idle_daemon`]), and only a daemon that cannot take the
/// request is signalled.
pub(crate) fn reap_orphaned_routes(
    route_owners: &Mutex<RouteOwnership>,
    registry: &std::sync::Mutex<BackendRegistry>,
    grace: Duration,
) -> Vec<String> {
    use running_process::broker::backend_lifecycle::verify_pid::signal_terminate;

    let verdicts = sweep_routes(route_owners, Instant::now(), grace, requester_is_alive);
    let candidates: Vec<String> = verdicts
        .into_iter()
        .filter_map(|(name, verdict)| (verdict == RouteVerdict::Reap).then_some(name))
        .collect();
    // soldr#3815: requesters gone is not the same as route unused.
    let candidates = defer_busy_candidates(route_owners, candidates, Instant::now(), |name| {
        probe_daemon_load(registry, name)
    });

    let mut reaped = Vec::new();
    for service_name in candidates {
        let did_reap = reap_idle_candidate_with(
            route_owners,
            registry,
            &service_name,
            Instant::now(),
            grace,
            REAP_GRACEFUL_DRAIN_TIMEOUT,
            REAP_TERMINATE_WAIT_TIMEOUT,
            |pid, endpoint| {
                stop_idle_daemon(pid, endpoint, |pid| {
                    let _ = signal_terminate(pid);
                })
            },
            crate::daemon::lifecycle::wait_for_daemon_exit,
            |pid| {
                let _ = signal_terminate(pid);
            },
        );
        if did_reap {
            reaped.push(service_name);
        }
    }
    reaped
}

#[path = "broker_reaper_endpoints.rs"]
mod endpoints;
pub(crate) use endpoints::reap_dead_route_endpoints;

/// Periodically stop the daemons of routes nobody is left to use.
///
/// Runs in the broker rather than in each daemon because the broker is the
/// only process that knows every route, holds kernel-supplied identities for
/// the callers that asked for them, and is the parent that can act. See the
/// module-level docs above for why no Unix mechanism can do this without a
/// watcher.
/// The directory holding the broker's route endpoint sockets: wherever the
/// running broker executable lives. Empty when the endpoint cannot be resolved,
/// which makes [`reap_dead_route_endpoints`] a no-op rather than a wildcard.
fn route_endpoint_dir() -> std::path::PathBuf {
    crate::broker_identity::ResolvedBrokerEndpoint::resolve()
        .map(|endpoint| endpoint.executable_path)
        .ok()
        .and_then(|path| path.parent().map(std::path::Path::to_path_buf))
        .unwrap_or_default()
}

pub(crate) async fn run_route_reaper(
    route_owners: Arc<Mutex<RouteOwnership>>,
    registry: Arc<std::sync::Mutex<BackendRegistry>>,
    (shutdown, claim): (
        Arc<crate::daemon::shutdown_signal::ShutdownSignal>,
        Arc<crate::broker_endpoint_owner::EndpointClaim>,
    ),
) {
    let grace = DEFAULT_GRACE;
    // soldr#3251: daemon-disk reclamation shares this loop at its own slower
    // cadence. Starting from `None` runs the first pass on the first tick.
    let mut last_disk_sweep: Option<Instant> = None;
    let mut retry_retired_cache = false;
    loop {
        kernal_api::rt::tokio::select! {
            () = shutdown.wait() => return,
            _ = kernal_api::rt::tokio::time::sleep(REAP_SWEEP_INTERVAL) => {}
        }
        // soldr#3815: an orphaned broker's table is stale by construction;
        // reaping from it kills daemons the live broker's clients are using.
        if !claim.still_owned() {
            eprintln!("{}", claim.orphaned_message());
            shutdown.request();
            return;
        }
        let disk_sweep_due = last_disk_sweep.is_none_or(|last| {
            last.elapsed() >= crate::broker_daemon_disk::DAEMON_DISK_SWEEP_INTERVAL
        });
        if disk_sweep_due {
            last_disk_sweep = Some(Instant::now());
        }
        // The sweep signals other processes, so keep it off the async worker.
        let sweep_owners = Arc::clone(&route_owners);
        let sweep_registry = Arc::clone(&registry);
        let (reaped, removed_images, disk, cache, dead_endpoints) =
            kernal_api::rt::tokio::task::spawn_blocking(move || {
                let reaped = reap_orphaned_routes(&sweep_owners, &sweep_registry, grace);
                // soldr#3572: reclaim route endpoint sockets no live daemon is
                // listening on. Shares this sweep because it is the same moment a
                // route is known to be finished with.
                let dead_endpoints = reap_dead_route_endpoints(&route_endpoint_dir());
                let cache = (!reaped.is_empty() || retry_retired_cache).then(|| {
                    let mut live = BTreeSet::new();
                    live.extend(sweep_owners.lock().service_names().map(str::to_owned));
                    live.extend(
                        lock_registry(&sweep_registry)
                            .iter()
                            .map(|(key, _)| key.service_name.clone()),
                    );
                    crate::broker_daemon_cache::sweep_retired_route_caches(
                        &running_process::broker::protocol_v2::service_definition_dir_v2(),
                        &live,
                        std::time::SystemTime::now(),
                    )
                });
                // soldr#3164: reclaim daemon images no route has run for the
                // stale window. Each route rescans at most once a day.
                let removed = crate::self_relocate::sweep_route_runtime_copies(
                    &crate::broker_launcher::routes_root(),
                );
                // soldr#3251: reclaim whole routes, and their registrations, for
                // daemon generations that are neither live nor recently used.
                let disk = disk_sweep_due.then(|| {
                    crate::broker_daemon_disk::sweep_broker_daemon_disk(
                        &sweep_owners,
                        &sweep_registry,
                    )
                });
                (reaped, removed, disk, cache, dead_endpoints)
            })
            .await
            .unwrap_or_default();
        retry_retired_cache = cache.as_ref().is_some_and(|report| report.stores_live > 0);
        if let Some(cache) = cache.filter(|report| report.stores_removed > 0) {
            println!(
                "soldr broker: reclaimed {} retired private cache store(s) ({} MiB)",
                cache.stores_removed,
                cache.bytes_reclaimed / (1024 * 1024)
            );
        }
        if removed_images > 0 {
            println!(
                "soldr broker: removed {removed_images} stale daemon image(s) from route runtimes"
            );
        }
        if let Some(disk) = disk.filter(|report| !report.is_empty()) {
            println!(
                "soldr broker: reclaimed {} idle daemon route(s) ({} MiB), {} private cache \
                 store(s) ({} MiB), and {} stale registration(s); {} removal(s) failed and \
                 will be retried",
                disk.routes_removed,
                disk.bytes_reclaimed / (1024 * 1024),
                disk.cache_stores_removed,
                disk.cache_bytes_reclaimed / (1024 * 1024),
                disk.registrations_removed,
                disk.failed
            );
        }
        if !dead_endpoints.is_empty() {
            println!(
                "soldr broker: removed {} dead route endpoint socket(s) whose daemons are gone",
                dead_endpoints.len()
            );
        }
        for service_name in reaped {
            println!(
                "soldr broker: reaped route {service_name}; every process that asked for it has exited"
            );
        }
    }
}

#[cfg(test)]
#[path = "broker_reaper_tests.rs"]
mod tests;
