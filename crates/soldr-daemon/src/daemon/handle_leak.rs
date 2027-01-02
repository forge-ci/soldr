//! Leaked-handle check for the broker and the daemon.
//!
//! A leaked socket does no visible harm until the process reaches its
//! open-file limit. Then unrelated work fails everywhere at once and nothing
//! names the cause. So a leak is reported while it is still small: in every
//! `status`, as an ERROR every minute for as long as it lasts, and by an exit
//! once leaks hold a quarter of the limit, while there is still room to say why.
//!
//! The readings and the verdict come from `kernal_api`. This module adds what
//! only soldr knows: how much work is in progress, and which daemon sessions
//! still wait for a request. The kernel cannot see those: a broker that leaks
//! its side still holds the other end, so the daemon's socket looks healthy.
//!
//! `soldr broker leaks` reads the same suspects through [`report`] and decides
//! for itself, so a CI job does not have to wait for the verdict.

use std::collections::BTreeSet;
use std::io::{self, Write as _};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Arc;
use std::time::Duration;

use kernal_api::platform::process::resources::{
    self, Activity, HandleLimit, PeerState, Reading, ResourceReport, ResourceSampler,
    ResourceSnapshot, Verdict, WatchPolicy,
};

use crate::core::wire::proto::{WireHandleReport, WireHandleSuspect, WireSuspectKind};
use crate::core::SoldrPaths;
use crate::platform::sync::Mutex;

const LOG_INTERVAL: Duration = Duration::from_secs(60);
/// The longest known wait of a healthy owner is 105 s: the broker drains an
/// old daemon (60 s), then starts a new one (45 s).
const PERSIST_FOR: Duration = Duration::from_secs(120);
/// Exit status of a process that leaked a quarter of its open-file limit, and
/// of `soldr broker leaks` when it finds a leak.
pub const HANDLE_LEAK_EXIT_CODE: i32 = 72;
const FATAL_LIMIT_DIVISOR: u64 = 4;
/// Keeps a status reply small. Far above any count that still needs telling
/// apart from a few handles that were just closing.
const MAX_REPORTED_SUSPECTS: usize = 10_000;
const NEXT_COMMAND: &str = "soldr broker leaks";

/// Sessions that wait for a request. The broker has none, so its set is empty.
static IDLE_SESSIONS: Mutex<BTreeSet<u64>> = Mutex::new(BTreeSet::new());
static NEXT_IDLE_SESSION: AtomicU64 = AtomicU64::new(1);
/// The history that `status` is judged against, while a watchdog runs.
static SAMPLER: Mutex<Option<Arc<ResourceSampler>>> = Mutex::new(None);

/// Marks one daemon session as waiting for a request until it is dropped.
///
/// Clients send a request at once or hang up, so a long wait means that the
/// connection is leaked on some side.
pub(crate) struct IdleSession(u64);

impl IdleSession {
    pub(crate) fn begin() -> Self {
        let id = NEXT_IDLE_SESSION.fetch_add(1, Ordering::Relaxed);
        IDLE_SESSIONS.lock().insert(id);
        Self(id)
    }
}

impl Drop for IdleSession {
    fn drop(&mut self) {
        IDLE_SESSIONS.lock().remove(&self.0);
    }
}

fn waiting_sessions() -> Vec<u64> {
    IDLE_SESSIONS.lock().iter().copied().collect()
}

/// Everything that would be leaked if it stayed like this.
fn suspects(snapshot: &ResourceSnapshot) -> Vec<WireHandleSuspect> {
    let closed = snapshot.closed_peers.as_ref().value();
    closed
        .into_iter()
        .flatten()
        // A peer that only stopped sending may still wait for its reply.
        .filter(|socket| socket.state == PeerState::Closed)
        .map(|socket| WireHandleSuspect {
            kind: WireSuspectKind::ClosedSocket.into(),
            slot: socket.handle,
            object: socket.object,
        })
        .chain(waiting_sessions().into_iter().map(|id| WireHandleSuspect {
            kind: WireSuspectKind::IdleSession.into(),
            slot: 0,
            object: id,
        }))
        .take(MAX_REPORTED_SUSPECTS)
        .collect()
}

const fn leaked(report: &ResourceReport) -> u64 {
    report.leaked_sockets + report.leaked_waiting_connections
}

const fn soft_limit(snapshot: &ResourceSnapshot) -> Option<u64> {
    match snapshot.handle_limit {
        Reading::Value(HandleLimit { soft, .. }) => soft,
        Reading::Unsupported | Reading::Unavailable => None,
    }
}

/// This process's handle use, for `status` and `soldr broker leaks`. Blocking:
/// it looks at every open descriptor.
pub fn report() -> WireHandleReport {
    let sampler = SAMPLER.lock().clone();
    let judged = match sampler {
        Some(sampler) => sampler.report().map(|report| {
            let text = Some(report.to_text());
            let json = Some(report.to_json());
            (leaked(&report), text, json, report.snapshot)
        }),
        None => resources::current().map(|snapshot| (0, None, None, snapshot)),
    };
    let (leaked, resources_text, resources_json, snapshot) = match judged {
        Ok(judged) => judged,
        Err(error) => {
            // A failed look is reported as "cannot tell", never as "no leaks".
            log_error(&format!("handle leak check failed: {error}"));
            return WireHandleReport::default();
        }
    };
    WireHandleReport {
        open: snapshot.open_handles.value(),
        soft_limit: soft_limit(&snapshot),
        leaked: u32::try_from(leaked).unwrap_or(u32::MAX),
        sees_closed_peers: matches!(snapshot.closed_peers, Reading::Value(_)),
        suspects: suspects(&snapshot),
        resources_text,
        resources_json,
    }
}

/// `3 handles (2 sockets whose peer closed, 1 session without a request)`.
pub fn describe_suspects<'a>(suspects: impl IntoIterator<Item = &'a WireHandleSuspect>) -> String {
    let (mut closed, mut idle, mut other) = (0_usize, 0_usize, 0_usize);
    for suspect in suspects {
        match suspect.kind() {
            WireSuspectKind::ClosedSocket => closed += 1,
            WireSuspectKind::IdleSession => idle += 1,
            WireSuspectKind::Unspecified => other += 1,
        }
    }
    let kinds: Vec<String> = [
        (closed, "sockets whose peer closed"),
        (idle, "sessions without a request"),
        (other, "of a newer kind"),
    ]
    .into_iter()
    .filter(|(count, _)| *count > 0)
    .map(|(count, kind)| format!("{count} {kind}"))
    .collect();
    format!("{} handles ({})", closed + idle + other, kinds.join(", "))
}

/// Whether leaks hold so much of the limit that the process must end. A host
/// without a limit cannot run out.
fn is_fatal(leaked: u64, soft_limit: Option<u64>) -> bool {
    soft_limit.is_some_and(|limit| leaked >= (limit / FATAL_LIMIT_DIVISOR).max(1))
}

struct Timing {
    log_interval: Duration,
    policy: WatchPolicy,
}

impl Timing {
    fn new() -> Self {
        #[cfg(debug_assertions)]
        if let Some(milliseconds) = crate::core::EnvKey::SoldrTestHandleLeakSweepMs
            .var()
            .ok()
            .and_then(|value| value.parse().ok())
        {
            return Self::quick(Duration::from_millis(milliseconds));
        }
        Self {
            log_interval: LOG_INTERVAL,
            policy: WatchPolicy {
                persist_for: PERSIST_FOR,
                ..WatchPolicy::new(NEXT_COMMAND)
            },
        }
    }

    /// The same proportions at a speed that suits a test.
    #[cfg(debug_assertions)]
    fn quick(sweep: Duration) -> Self {
        Self {
            log_interval: sweep,
            policy: WatchPolicy {
                interval: sweep,
                persist_for: sweep * 2,
                ..WatchPolicy::new(NEXT_COMMAND)
            },
        }
    }
}

/// Makes `status` use this history until the watchdog's future is dropped.
struct Installed;

impl Installed {
    fn new(sampler: &Arc<ResourceSampler>) -> Self {
        *SAMPLER.lock() = Some(Arc::clone(sampler));
        Self
    }
}

impl Drop for Installed {
    fn drop(&mut self) {
        *SAMPLER.lock() = None;
    }
}

/// Watch until the returned future is dropped. `active_work` counts what explains
/// the open handles, and `work_name` says what that is. `exit_journal` is the root whose
/// lifecycle journal records a forced exit, so that the next client can name it.
pub async fn run_watchdog(
    who: &'static str,
    exit_journal: Option<SoldrPaths>,
    work_name: &str,
    active_work: impl Fn() -> u64 + Send + Sync + 'static,
) {
    let mut timing = Timing::new();
    work_name.clone_into(&mut timing.policy.work_name);
    watch(who, timing, exit_journal.as_ref(), active_work).await;
}

async fn watch(
    who: &'static str,
    timing: Timing,
    exit_journal: Option<&SoldrPaths>,
    active_work: impl Fn() -> u64 + Send + Sync + 'static,
) {
    let activity = move || Activity {
        active_work: active_work(),
        waiting_connections: waiting_sessions(),
    };
    let sampler = match ResourceSampler::start(timing.policy, activity) {
        Ok(sampler) => Arc::new(sampler),
        Err(error) => {
            log_error(&format!("{who}: handle leak check cannot run: {error}"));
            return;
        }
    };
    let _installed = Installed::new(&sampler);
    loop {
        kernal_api::rt::tokio::time::sleep(timing.log_interval).await;
        match sampler.report() {
            Ok(report) => act_on(who, &report, exit_journal),
            Err(error) => log_error(&format!("{who}: handle leak check failed: {error}")),
        }
    }
}

fn act_on(who: &str, report: &ResourceReport, exit_journal: Option<&SoldrPaths>) {
    if report.verdict != Verdict::Leaking {
        return;
    }
    let evidence = report.evidence.join("; ");
    let limit = soft_limit(&report.snapshot);
    if !is_fatal(leaked(report), limit) {
        log_error(&format!(
            "{who}: HANDLE LEAK DETECTED!!! {evidence}; this is a soldr bug"
        ));
        return;
    }
    let limit = limit.map_or_else(|| "none".to_owned(), |limit| limit.to_string());
    let detail = format!(
        "HANDLE LEAK DETECTED!!! Exiting: leaks hold a quarter of the open-file limit {limit}: \
         {evidence}; this is a soldr bug"
    );
    log_error(&format!("{who}: {detail}"));
    if let Some(paths) = exit_journal {
        record_exit(paths, detail);
    }
    std::process::exit(HANDLE_LEAK_EXIT_CODE)
}

fn record_exit(paths: &SoldrPaths, detail: String) {
    use crate::daemon::lifecycle::{record_daemon_exit, DaemonExitReason, DaemonExitRecord};

    // Not a new reason: an older soldr cannot read a reason it does not know.
    let mut record = DaemonExitRecord::new(std::process::id(), DaemonExitReason::FatalError);
    record.in_flight_compiles =
        u32::try_from(crate::daemon::inflight_compiles::count()).unwrap_or(u32::MAX);
    record.exit_code = Some(HANDLE_LEAK_EXIT_CODE);
    record.detail = Some(detail);
    record_daemon_exit(paths, &record);
}

fn log_error(message: &str) {
    kernal_api::log::tracing::error!(target: "soldr::daemon", event = "handle_leak", "{message}");
    // `eprintln!` panics on a closed stderr.
    let _ = writeln!(io::stderr(), "ERROR {message}");
}

#[cfg(test)]
#[path = "handle_leak_tests.rs"]
mod tests;
