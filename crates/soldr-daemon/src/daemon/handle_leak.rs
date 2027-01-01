//! Leaked-handle check for the broker and the daemon.
//!
//! A leaked socket does no visible harm until the process reaches its
//! open-file limit. Then unrelated work fails everywhere at once and nothing
//! names the cause. So a leak is reported while it is still small: an ERROR on
//! every sweep for as long as it lasts, and an exit once leaks hold a quarter
//! of the limit, while there is still room to say why.
//!
//! Two signals count, because one connection can leak at both ends:
//! - The kernel says the peer closed the socket. This is not soldr's own
//!   bookkeeping, which would share the bug it is meant to catch.
//! - A daemon session waits for a request that never comes. The kernel cannot
//!   see this one: a broker that leaks its side still holds the other end, so
//!   the daemon's socket looks healthy.
//!
//! `soldr broker leaks` reads the same suspects through [`report`] and decides
//! for itself, so a CI job does not have to wait for the sweeps.

use std::collections::{BTreeSet, HashMap};
use std::io::{self, Write as _};
use std::sync::atomic::{AtomicU32, AtomicU64, Ordering};
use std::time::Duration;

use crate::core::wire::proto::{WireHandleReport, WireHandleSuspect, WireSuspectKind};
use crate::core::SoldrPaths;
use crate::platform::process::open_files::{
    hung_up_sockets, open_file_limits, open_handle_count, HungUpSocket,
};
use crate::platform::sync::Mutex;

const SWEEP_INTERVAL: Duration = Duration::from_secs(60);
/// Sweeps in a row that must see a suspect before it counts as leaked. A busy
/// owner can be slow to notice a close, so this allows two whole intervals.
const SWEEPS_TO_LEAK: u32 = 3;
/// Exit status of a process that leaked a quarter of its open-file limit, and
/// of `soldr broker leaks` when it finds a leak.
pub const HANDLE_LEAK_EXIT_CODE: i32 = 72;
const FATAL_LIMIT_DIVISOR: u64 = 4;
/// Keeps a status reply small. Far above any count that still needs telling
/// apart from a few handles that were just closing.
const MAX_REPORTED_SUSPECTS: usize = 10_000;

/// Sessions that wait for a request. The broker has none, so its set is empty.
static IDLE_SESSIONS: Mutex<BTreeSet<u64>> = Mutex::new(BTreeSet::new());
static NEXT_IDLE_SESSION: AtomicU64 = AtomicU64::new(1);
/// What the last sweep found, for `status`.
static LEAKED: AtomicU32 = AtomicU32::new(0);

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

/// A handle that would be leaked if it stays like this.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
enum Suspect {
    HungUp(HungUpSocket),
    IdleSession(u64),
}

impl Suspect {
    fn to_wire(self) -> WireHandleSuspect {
        let (kind, slot, object) = match self {
            Self::HungUp(socket) => (
                WireSuspectKind::ClosedSocket,
                u64::from(socket.descriptor.unsigned_abs()),
                socket.inode,
            ),
            Self::IdleSession(id) => (WireSuspectKind::IdleSession, 0, id),
        };
        WireHandleSuspect {
            kind: kind.into(),
            slot,
            object,
        }
    }
}

/// `None` where the host does not offer it.
fn supported<T>(result: io::Result<T>) -> io::Result<Option<T>> {
    match result {
        Ok(value) => Ok(Some(value)),
        Err(error) if error.kind() == io::ErrorKind::Unsupported => Ok(None),
        Err(error) => Err(error),
    }
}

/// Every suspect, and whether the host can report closed peers at all.
fn suspects() -> io::Result<(Vec<Suspect>, bool)> {
    let hung_up = supported(hung_up_sockets())?;
    let sees_closed_peers = hung_up.is_some();
    let idle = IDLE_SESSIONS.lock().clone();
    let all = hung_up
        .into_iter()
        .flatten()
        .map(Suspect::HungUp)
        .chain(idle.into_iter().map(Suspect::IdleSession))
        .collect();
    Ok((all, sees_closed_peers))
}

/// This process's handle use, for `status` and `soldr broker leaks`. Blocking:
/// it looks at every open descriptor.
pub fn report() -> WireHandleReport {
    // A failed look is reported as "cannot tell", never as "no leaks".
    let (suspects, sees_closed_peers) = suspects().unwrap_or_else(|error| {
        log_error(&format!("handle leak check failed: {error}"));
        (Vec::new(), false)
    });
    WireHandleReport {
        open: open_handle_count().ok(),
        soft_limit: open_file_limits().ok().map(|(soft, _)| soft),
        leaked: LEAKED.load(Ordering::Relaxed),
        sees_closed_peers,
        suspects: suspects
            .into_iter()
            .take(MAX_REPORTED_SUSPECTS)
            .map(Suspect::to_wire)
            .collect(),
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

#[derive(Debug, Default)]
struct LeakCheck {
    /// How many sweeps in a row have seen each suspect.
    seen: HashMap<Suspect, u32>,
}

#[derive(Debug, PartialEq, Eq)]
enum Verdict {
    Clean,
    Leaking(usize),
    Fatal(usize),
}

impl LeakCheck {
    fn sweep(&mut self, suspects: Vec<Suspect>, soft_limit: Option<u64>) -> Verdict {
        self.seen = suspects
            .into_iter()
            .map(|suspect| {
                let sweeps = self.seen.get(&suspect).map_or(1, |sweeps| sweeps + 1);
                (suspect, sweeps)
            })
            .collect();
        let leaked = self.leaked().count();
        if leaked == 0 {
            Verdict::Clean
        } else if soft_limit
            .is_some_and(|limit| leaked as u64 >= (limit / FATAL_LIMIT_DIVISOR).max(1))
        {
            Verdict::Fatal(leaked)
        } else {
            Verdict::Leaking(leaked)
        }
    }

    fn leaked(&self) -> impl Iterator<Item = Suspect> + '_ {
        self.seen
            .iter()
            .filter(|(_, sweeps)| **sweeps >= SWEEPS_TO_LEAK)
            .map(|(suspect, _)| *suspect)
    }

    fn describe(&self) -> String {
        describe_suspects(&self.leaked().map(Suspect::to_wire).collect::<Vec<_>>())
    }
}

fn sweep_interval() -> Duration {
    #[cfg(debug_assertions)]
    if let Some(milliseconds) = crate::core::EnvKey::SoldrTestHandleLeakSweepMs
        .var()
        .ok()
        .and_then(|value| value.parse().ok())
    {
        return Duration::from_millis(milliseconds);
    }
    SWEEP_INTERVAL
}

/// Sweep until the returned future is dropped. `exit_journal` is the root whose
/// lifecycle journal records a forced exit, so that the next client can name it.
pub async fn run_watchdog(who: &'static str, exit_journal: Option<SoldrPaths>) {
    sweep_every(who, sweep_interval(), exit_journal.as_ref()).await;
}

async fn sweep_every(who: &'static str, interval: Duration, exit_journal: Option<&SoldrPaths>) {
    let mut check = LeakCheck::default();
    loop {
        kernal_api::rt::tokio::time::sleep(interval).await;
        let sample = suspects().and_then(|(suspects, _)| {
            let limits = supported(open_file_limits())?;
            Ok((suspects, limits.map(|(soft, _)| soft)))
        });
        let (suspects, soft_limit) = match sample {
            Ok(sample) => sample,
            Err(error) => {
                log_error(&format!("{who}: handle leak check failed: {error}"));
                continue;
            }
        };
        let verdict = check.sweep(suspects, soft_limit);
        let limit = soft_limit.map_or_else(|| "none".to_owned(), |limit| limit.to_string());
        let held_secs = (interval * (SWEEPS_TO_LEAK - 1)).as_secs();
        match verdict {
            Verdict::Clean => LEAKED.store(0, Ordering::Relaxed),
            Verdict::Leaking(leaked) => {
                LEAKED.store(u32::try_from(leaked).unwrap_or(u32::MAX), Ordering::Relaxed);
                log_error(&format!(
                    "{who}: HANDLE LEAK DETECTED!!! {} unused for {held_secs}s (limit {limit}); \
                     this is a soldr bug",
                    check.describe()
                ));
            }
            Verdict::Fatal(_) => {
                let detail = format!(
                    "HANDLE LEAK DETECTED!!! Exiting: {} leaked, a quarter of the open-file limit \
                     {limit}; this is a soldr bug",
                    check.describe()
                );
                log_error(&format!("{who}: {detail}"));
                if let Some(paths) = exit_journal {
                    record_exit(paths, detail);
                }
                std::process::exit(HANDLE_LEAK_EXIT_CODE)
            }
        }
    }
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
