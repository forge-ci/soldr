//! What an endpoint's accept loop does when `accept()` fails.
//!
//! An accept loop that returns drops its listener. The process stays alive,
//! keeps `root-owner.lock`, and answers nothing: every compile on the host is
//! refused until someone kills it. A failed `accept()` is usually the host
//! being short of something for a moment (`EMFILE`, `ENFILE`, `ENOBUFS`), so
//! the loop waits and tries again. If it stays broken for
//! [`ACCEPT_FAILURE_LIMIT`] the caller gets the error back and must retire the
//! whole process, never only the listener.

use std::io;
use std::time::{Duration, Instant};

/// How long `accept()` may keep failing before the endpoint counts as lost.
pub const ACCEPT_FAILURE_LIMIT: Duration = Duration::from_secs(60);
const FIRST_DELAY: Duration = Duration::from_millis(10);
const MAX_DELAY: Duration = Duration::from_secs(1);

/// The current run of consecutive `accept()` failures on one endpoint.
#[derive(Debug, Default)]
pub struct AcceptFailures {
    since: Option<Instant>,
    delay: Duration,
}

impl AcceptFailures {
    /// A connection was accepted: the run is over.
    pub fn succeeded(&mut self) {
        *self = Self::default();
    }

    /// Wait before the next `accept()`.
    ///
    /// # Errors
    ///
    /// Returns `error` once the run has lasted [`ACCEPT_FAILURE_LIMIT`].
    pub async fn back_off(&mut self, endpoint: &str, error: io::Error) -> io::Result<()> {
        let delay = self.next_delay(endpoint, error, Instant::now())?;
        kernal_api::rt::tokio::time::sleep(delay).await;
        Ok(())
    }

    fn next_delay(
        &mut self,
        endpoint: &str,
        error: io::Error,
        now: Instant,
    ) -> io::Result<Duration> {
        let since = *self.since.get_or_insert_with(|| {
            // Once per run: a starved loop must not also flood the log.
            tracing::warn!(
                target: "soldr::daemon",
                "{endpoint} endpoint accept failed, retrying: {error}"
            );
            now
        });
        if now.saturating_duration_since(since) >= ACCEPT_FAILURE_LIMIT {
            return Err(error);
        }
        self.delay = (self.delay * 2).clamp(FIRST_DELAY, MAX_DELAY);
        Ok(self.delay)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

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
}
