//! When one catalogue part is tried again (soldr#5298). The schedule is the
//! shared one in [`crate::fetch::retry`]; the part scheduler waits it out in a
//! task of its own, so other parts go on.

use std::time::Duration;

use super::super::catalogue_lookup::{
    CATALOGUE_PART_FIRST_ATTEMPT_HEADER_TIMEOUT, MANIFEST_FETCH_TIMEOUT,
};
use crate::core::SoldrError;
use crate::fetch::retry;

/// Most one part may spend paused. Transfer time does not count against it.
const PART_PAUSE_BUDGET: Duration = Duration::from_secs(150);

const _: () = assert!(
    CATALOGUE_PART_FIRST_ATTEMPT_HEADER_TIMEOUT.as_nanos() < MANIFEST_FETCH_TIMEOUT.as_nanos()
);

/// Per-attempt response-header timeout schedule for catalogue part downloads
/// (soldr#5858). Attempt 1 uses `first_attempt` to fail over quickly from a
/// blackholed CDN edge; retries (`>= 2`) escalate to `retry_attempt`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) struct PartHeaderTimeouts {
    pub(super) first_attempt: Duration,
    pub(super) retry_attempt: Duration,
}

impl PartHeaderTimeouts {
    pub(super) const DEFAULT: Self = Self {
        first_attempt: CATALOGUE_PART_FIRST_ATTEMPT_HEADER_TIMEOUT,
        retry_attempt: MANIFEST_FETCH_TIMEOUT,
    };

    /// Header timeout for 1-based `attempt`.
    pub(super) const fn for_attempt(self, attempt: u32) -> Duration {
        if attempt <= 1 {
            self.first_attempt
        } else {
            self.retry_attempt
        }
    }
}

/// Production response-header timeout for 1-based `attempt` of a catalogue
/// part download.
#[cfg(test)]
pub(super) const fn header_timeout(attempt: u32) -> Duration {
    PartHeaderTimeouts::DEFAULT.for_attempt(attempt)
}

pub(crate) type PartSleep = std::pin::Pin<Box<dyn std::future::Future<Output = ()> + Send>>;

/// How the part scheduler waits, so a test can run it without sleeping.
pub(crate) trait PartClock: Send + Sync {
    fn sleep(&self, delay: Duration) -> PartSleep;
}

pub(super) struct TokioClock;

impl PartClock for TokioClock {
    fn sleep(&self, delay: Duration) -> PartSleep {
        Box::pin(kernal_api::rt::tokio::time::sleep(delay))
    }
}

/// The pause before attempt `failed + 1` of the part `sha256`, or `None` to
/// give up. `floor` is what the server or the origin window asked for.
pub(super) fn pause(
    error: &SoldrError,
    sha256: &str,
    failed: u32,
    floor: Duration,
    paused: Duration,
) -> Option<Duration> {
    if failed >= retry::FETCH_ATTEMPTS || !retry::is_transient(error) || permanent_status(error) {
        return None;
    }
    let base = retry::backoff_after(retry::FETCH_INITIAL_BACKOFF, failed);
    // Parts fail together; spread them over up to a quarter of the backoff.
    let seed = sha256
        .get(..4)
        .and_then(|prefix| u32::from_str_radix(prefix, 16).ok())
        .unwrap_or(0);
    let jitter = base.saturating_mul(seed.wrapping_add(failed * 17) % 64) / 256;
    retry::next_pause(
        base.saturating_add(jitter),
        floor,
        paused,
        Some(PART_PAUSE_BUDGET),
    )
}

/// A client error that the same request will meet again.
fn permanent_status(error: &SoldrError) -> bool {
    error
        .to_string()
        .split_once("failed: HTTP ")
        .and_then(|(_, rest)| rest.split_whitespace().next()?.parse::<u16>().ok())
        .is_some_and(|status| (400..500).contains(&status) && !matches!(status, 408 | 425 | 429))
}

/// Say how long a part was tried for before the build fails.
pub(super) fn gave_up(error: SoldrError, attempts: u32, elapsed: Duration) -> SoldrError {
    if let SoldrError::Network(message) = &error {
        if attempts > 1 {
            return SoldrError::Network(format!(
                "{message} (gave up after {attempts} attempts in {}s)",
                elapsed.as_secs()
            ));
        }
    }
    error
}
