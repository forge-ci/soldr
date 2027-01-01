//! What an accept loop does when `accept()` fails, and when it ends.
//!
//! An accept loop that returns drops its listener. A process left alive keeps
//! `root-owner.lock` and answers nothing: every compile on the host is refused
//! until someone kills it. A failed `accept()` is usually the host being short
//! of something for a moment (`EMFILE`, `ENFILE`, `ENOBUFS`), so the loop
//! waits and tries again. If it stays broken for [`ACCEPT_FAILURE_LIMIT`], or
//! the loop ends for any other reason, the whole process exits, never only the
//! listener.

use std::future::Future;
use std::io::{self, Write as _};
use std::time::{Duration, Instant};

/// How long `accept()` may keep failing before the endpoint counts as lost.
pub const ACCEPT_FAILURE_LIMIT: Duration = Duration::from_secs(60);
/// Exit status of a process that lost a listener.
pub const ENDPOINT_LOST_EXIT_CODE: i32 = 71;
const FIRST_DELAY: Duration = Duration::from_millis(10);
const MAX_DELAY: Duration = Duration::from_secs(1);

/// The current run of consecutive `accept()` failures on one endpoint.
#[derive(Debug, Default)]
pub struct AcceptFailures {
    since: Option<Instant>,
    delay: Duration,
    /// Shortened by tests only.
    limit: Option<Duration>,
}

impl AcceptFailures {
    /// A connection was accepted: the run is over.
    pub fn succeeded(&mut self) {
        self.since = None;
        self.delay = Duration::ZERO;
    }

    /// Wait before the next `accept()`.
    ///
    /// # Errors
    ///
    /// Returns `error` once the run has lasted [`ACCEPT_FAILURE_LIMIT`].
    pub async fn back_off(&mut self, endpoint: &str, error: io::Error) -> io::Result<()> {
        let delay = self.delay_after(endpoint, error)?;
        kernal_api::rt::tokio::time::sleep(delay).await;
        Ok(())
    }

    /// How long to leave the listener alone after `error`, for a caller that
    /// cannot await [`Self::back_off`] without starving other work.
    ///
    /// # Errors
    ///
    /// As [`Self::back_off`].
    pub fn delay_after(&mut self, endpoint: &str, error: io::Error) -> io::Result<Duration> {
        self.next_delay(endpoint, error, Instant::now())
    }

    fn next_delay(
        &mut self,
        endpoint: &str,
        error: io::Error,
        now: Instant,
    ) -> io::Result<Duration> {
        let since = *self.since.get_or_insert_with(|| {
            // Once per run: a starved loop must not also flood the log.
            kernal_api::log::tracing::warn!(
                target: "soldr::daemon",
                "{endpoint} endpoint accept failed, retrying: {error}"
            );
            now
        });
        if now.saturating_duration_since(since) >= self.limit.unwrap_or(ACCEPT_FAILURE_LIMIT) {
            return Err(error);
        }
        self.delay = (self.delay * 2).clamp(FIRST_DELAY, MAX_DELAY);
        Ok(self.delay)
    }
}

/// Run an accept loop that owns a listener for the life of the process. If it
/// returns or panics, exit. Dropping the future (an intended stop) does not.
pub async fn fail_stop(endpoint: &'static str, serve: impl Future<Output = io::Result<()>>) {
    let _panic = ExitOnPanic(endpoint);
    match serve.await {
        Ok(()) => exit_without_listener(endpoint, "the accept loop returned"),
        Err(error) => exit_without_listener(endpoint, &error.to_string()),
    }
}

/// Exit the process: it can no longer be reached, and exiting releases its
/// locks so a successor can serve. Deliberately not a graceful drain, which can
/// wait without limit on the very threads that are stuck.
pub fn exit_without_listener(endpoint: &str, reason: &str) -> ! {
    let message = format!("{endpoint} endpoint lost, exiting: {reason}");
    kernal_api::log::tracing::error!(target: "soldr::daemon", "{message}");
    // `eprintln!` panics on a closed stderr.
    let _ = writeln!(io::stderr(), "soldr: {message}");
    std::process::exit(ENDPOINT_LOST_EXIT_CODE)
}

struct ExitOnPanic(&'static str);

impl Drop for ExitOnPanic {
    fn drop(&mut self) {
        if std::thread::panicking() {
            exit_without_listener(self.0, "the accept loop panicked");
        }
    }
}

#[cfg(test)]
pub(crate) mod tests {
    use super::*;
    use crate::core::SoldrPaths;
    use crate::daemon::lifecycle::{RootAcquireOutcome, RootOwnershipGuard};

    const CHILD_MARKER: &str = "soldr-isolated-test-child";

    /// Rerun `test` alone in a child process, for tests that exit the process or
    /// change process-wide limits. Returns `None` inside that child.
    pub(crate) fn in_own_process(
        test: &str,
        dir: &std::path::Path,
    ) -> Option<running_process::RunOutput> {
        if std::path::Path::new(CHILD_MARKER).exists() {
            return None;
        }
        std::fs::write(dir.join(CHILD_MARKER), b"").expect("write child marker");
        let mut command = std::process::Command::new(std::env::current_exe().expect("test binary"));
        command
            .args([test, "--exact", "--nocapture", "--test-threads=1"])
            .current_dir(dir);
        let output = running_process::run_std_command_bounded(
            command,
            Some(Duration::from_secs(120)),
            1024 * 1024,
        )
        .expect("run the test in its own process");
        Some(output)
    }

    fn failure() -> io::Error {
        io::Error::from(io::ErrorKind::Other)
    }

    #[test]
    fn delays_grow_to_a_cap_then_the_endpoint_counts_as_lost() {
        let mut failures = AcceptFailures::default();
        let start = Instant::now();
        let delays: Vec<_> = (0..10)
            .map(|_| failures.next_delay("t", failure(), start).unwrap())
            .collect();
        assert_eq!(delays[0], FIRST_DELAY);
        assert_eq!(delays[9], MAX_DELAY);
        assert!(failures
            .next_delay("t", failure(), start + ACCEPT_FAILURE_LIMIT)
            .is_err());
        failures.succeeded();
        assert!(failures
            .next_delay("t", failure(), start + ACCEPT_FAILURE_LIMIT)
            .is_ok());
    }

    fn own_root(paths: &SoldrPaths) -> Option<RootOwnershipGuard> {
        let budget = Duration::from_millis(100);
        match RootOwnershipGuard::acquire_with_grace(paths, budget, budget, || None) {
            Ok(RootAcquireOutcome::Acquired(guard)) => Some(guard),
            _ => None,
        }
    }

    /// In the child: own the root, then run `serve`, which loses the listener.
    fn assert_process_exits_and_frees_the_root(
        test: &str,
        serve: impl Future<Output = io::Result<()>>,
    ) {
        let temp = kernal_api::fs::TemporaryDirectory::new().expect("tempdir");
        let Some(child) = in_own_process(test, temp.path()) else {
            let cwd = std::env::current_dir().expect("child directory");
            let _root = own_root(&SoldrPaths::with_root(cwd)).expect("child owns the root");
            let runtime = kernal_api::rt::tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .build()
                .expect("runtime");
            runtime.block_on(fail_stop("test", serve));
            panic!("the process outlived its listener");
        };
        assert_eq!(
            child.exit_code,
            ENDPOINT_LOST_EXIT_CODE,
            "{}{}",
            String::from_utf8_lossy(&child.stdout),
            String::from_utf8_lossy(&child.stderr)
        );
        let paths = SoldrPaths::with_root(temp.path().to_path_buf());
        assert!(own_root(&paths).is_some(), "the root lock is still held");
    }

    #[test]
    fn a_listener_that_always_fails_exits_the_process() {
        assert_process_exits_and_frees_the_root(
            "daemon::accept_retry::tests::a_listener_that_always_fails_exits_the_process",
            async {
                let mut failures = AcceptFailures {
                    limit: Some(Duration::from_millis(50)),
                    ..AcceptFailures::default()
                };
                loop {
                    failures.back_off("test", failure()).await?;
                }
            },
        );
    }

    #[test]
    fn a_panicking_accept_loop_exits_the_process() {
        assert_process_exits_and_frees_the_root(
            "daemon::accept_retry::tests::a_panicking_accept_loop_exits_the_process",
            async { panic!("accept loop bug") },
        );
    }
}
