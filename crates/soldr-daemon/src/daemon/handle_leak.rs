//! Leaked-handle check for the broker and the daemon.
//!
//! A leaked socket does no visible harm until the process reaches its
//! open-file limit. Then unrelated work fails everywhere at once and nothing
//! names the cause. So a leak is reported while it is still small: an ERROR on
//! every sweep for as long as it lasts, and an exit once leaks hold a quarter
//! of the limit, while there is still room to say why.
//!
//! The kernel decides what is leaked (a socket whose peer closed), not soldr's
//! own bookkeeping, which would share the bug it is meant to catch.

use std::collections::HashMap;
use std::io::{self, Write as _};
use std::time::Duration;

use crate::platform::process::open_files::{hung_up_sockets, open_file_limits, HungUpSocket};

const SWEEP_INTERVAL: Duration = Duration::from_secs(60);
/// Sweeps in a row that must see a socket hung up before it counts as leaked.
/// An owner has two intervals to close it: the broker does not look at a client
/// while it drains an old daemon (60 s) and then starts a new one (45 s).
const SWEEPS_TO_LEAK: u32 = 3;
/// Exit status of a process that leaked a quarter of its open-file limit.
pub const HANDLE_LEAK_EXIT_CODE: i32 = 72;
const FATAL_LIMIT_DIVISOR: u64 = 4;

#[derive(Debug, Default)]
struct LeakCheck {
    /// How many sweeps in a row have seen each socket hung up.
    seen: HashMap<HungUpSocket, u32>,
}

#[derive(Debug, PartialEq, Eq)]
enum Verdict {
    Clean,
    Leaking(usize),
    Fatal(usize),
}

impl LeakCheck {
    fn sweep(&mut self, hung_up: Vec<HungUpSocket>, soft_limit: u64) -> Verdict {
        self.seen = hung_up
            .into_iter()
            .map(|socket| {
                (
                    socket,
                    self.seen.get(&socket).map_or(1, |sweeps| sweeps + 1),
                )
            })
            .collect();
        let leaked = self
            .seen
            .values()
            .filter(|sweeps| **sweeps >= SWEEPS_TO_LEAK)
            .count();
        if leaked == 0 {
            Verdict::Clean
        } else if leaked as u64 >= (soft_limit / FATAL_LIMIT_DIVISOR).max(1) {
            Verdict::Fatal(leaked)
        } else {
            Verdict::Leaking(leaked)
        }
    }
}

/// Sweep until the returned future is dropped. Returns at once on a host that
/// cannot report hung-up sockets.
pub async fn run_watchdog(who: &'static str) {
    sweep_every(who, SWEEP_INTERVAL).await;
}

async fn sweep_every(who: &'static str, interval: Duration) {
    let mut check = LeakCheck::default();
    loop {
        kernal_api::rt::tokio::time::sleep(interval).await;
        let sample = hung_up_sockets().and_then(|sockets| Ok((sockets, open_file_limits()?.0)));
        let (sockets, soft_limit) = match sample {
            Ok(sample) => sample,
            Err(error) if error.kind() == io::ErrorKind::Unsupported => return,
            Err(error) => {
                report(&format!("{who}: handle leak check failed: {error}"));
                continue;
            }
        };
        match check.sweep(sockets, soft_limit) {
            Verdict::Clean => {}
            Verdict::Leaking(leaked) => report(&format!(
                "{who}: HANDLE LEAK DETECTED!!! {leaked} sockets still open {}s after the peer closed \
                 (limit {soft_limit}); this is a soldr bug",
                (interval * (SWEEPS_TO_LEAK - 1)).as_secs()
            )),
            Verdict::Fatal(leaked) => {
                report(&format!(
                    "{who}: HANDLE LEAK DETECTED!!! Exiting: {leaked} leaked sockets hold a quarter of the \
                     open-file limit {soft_limit}; this is a soldr bug"
                ));
                std::process::exit(HANDLE_LEAK_EXIT_CODE)
            }
        }
    }
}

fn report(message: &str) {
    kernal_api::log::tracing::error!(target: "soldr::daemon", event = "handle_leak", "{message}");
    // `eprintln!` panics on a closed stderr.
    let _ = writeln!(io::stderr(), "ERROR {message}");
}

#[cfg(test)]
#[path = "handle_leak_tests.rs"]
mod tests;
