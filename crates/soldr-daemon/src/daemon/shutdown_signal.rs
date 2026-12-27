//! One cooperative shutdown signal, broadcast to every waiter (soldr#3158).
//!
//! Long-running soldr processes (the daemon, the broker) fan a single "stop
//! now" event out to several independent loops: an accept loop, a route
//! reaper, an RSS watchdog, a maintenance scheduler. A bare
//! [`kernal_api::rt::tokio::sync::Notify`] is the wrong primitive for that shape, and gets it
//! wrong *silently*:
//!
//! * `notify_one()` wakes exactly **one** waiter. With N loops parked on the
//!   same `Notify`, N-1 of them never learn the process is shutting down —
//!   including, in soldr#3158, the accept loop that owns the exit. The
//!   observable symptom is not an error: the cooperative request is accepted,
//!   the process simply never exits, and the caller's drain deadline expires
//!   and force-kills it. Every stop looked like a hung drain.
//! * `notify_waiters()` wakes all of them but stores **no permit**, so a
//!   request that lands before a loop registers is lost forever.
//!
//! [`ShutdownSignal`] pairs `notify_waiters()` with a latching flag, which is
//! what makes it correct for *both* hazards and cancel-safe inside a
//! `kernal_api::rt::tokio::select!`: a waiter dropped mid-`wait()` (because a sibling select
//! branch won) re-reads the flag on its next pass instead of parking on a
//! notification that already happened.
//!
//! Extracted from `daemon::maintenance`, where it was written for the
//! maintenance scheduler, once the broker needed the same guarantee.
//! `maintenance` re-exports it, so the original path still resolves.

use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

use kernal_api::rt::tokio::sync::Notify;

/// Periodic re-evaluation cadence for [`ShutdownSignal::wait`] when a
/// [`ShutdownSignal::stop_when`] predicate is installed (soldr#5570).
/// Unused (zero polling overhead) when no `stop_when` predicate is set.
const STOP_WHEN_POLL_INTERVAL: Duration = Duration::from_millis(100);

/// A latching, broadcast, one-shot shutdown signal.
///
/// Share it as an `Arc<ShutdownSignal>`: every loop calls [`wait`] in its
/// `select!`, and whoever observes the stop request calls [`request`] once.
///
/// [`wait`]: ShutdownSignal::wait
/// [`request`]: ShutdownSignal::request
#[derive(Default)]
pub struct ShutdownSignal {
    requested: AtomicBool,
    notify: Notify,
    cause: soldr_platform::sync::Mutex<Option<crate::daemon::lifecycle::ShutdownCause>>,
    stop_when: std::sync::OnceLock<Box<dyn Fn() -> bool + Send + Sync>>,
}

impl std::fmt::Debug for ShutdownSignal {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("ShutdownSignal")
            .field("requested", &self.requested)
            .finish_non_exhaustive()
    }
}

impl ShutdownSignal {
    /// Latch the request and wake **every** waiter. Idempotent.
    pub fn request(&self) {
        self.requested.store(true, Ordering::Release);
        self.notify.notify_waiters();
    }

    /// Record the first shutdown cause (soldr#4196), latch the request, and
    /// wake every waiter.
    pub fn request_with_cause(&self, cause: crate::daemon::lifecycle::ShutdownCause) {
        let mut slot = self.cause.lock();
        if slot.is_none() {
            *slot = Some(cause);
        }
        drop(slot);
        self.request();
    }

    /// Return the first recorded shutdown cause, if any.
    pub fn cause(&self) -> Option<crate::daemon::lifecycle::ShutdownCause> {
        self.cause.lock().clone()
    }

    /// Also read as requested once `condition` has held, for work that must
    /// give way to someone else rather than to a shutdown request. It stays
    /// requested: what was skipped is not resumed. Set once.
    pub fn stop_when(&self, condition: impl Fn() -> bool + Send + Sync + 'static) {
        if self.stop_when.set(Box::new(condition)).is_ok() {
            // Wake any waiter already parked in `wait()` so it immediately
            // checks the predicate and switches to bounded polling.
            self.notify.notify_waiters();
        }
    }

    /// Whether [`request`](Self::request) has been called.
    pub fn is_requested(&self) -> bool {
        if self.requested.load(Ordering::Acquire) {
            return true;
        }
        let stop = self.stop_when.get().is_some_and(|condition| condition());
        if stop {
            self.request();
        }
        stop
    }

    /// Resolve once shutdown has been requested — immediately if it already
    /// has been. Cancel-safe: dropping the future loses nothing, because the
    /// next call re-reads the latched flag.
    pub async fn wait(&self) {
        loop {
            // Register with the Notify BEFORE re-checking the flag.
            //
            // `notify_waiters()` stores no permit: a `Notified` future
            // snapshots the waiter generation when it is *enabled*, so the
            // naive `while !is_requested() { notified().await }` loses the
            // wakeup for this interleaving and parks forever —
            //
            //   waiter:    is_requested() -> false
            //   requester: store(true); notify_waiters()
            //   waiter:    notified().await   <- missed it, never re-checks
            //
            // Enabling first means a `request()` (or `stop_when()`) landing
            // anywhere after this point either sets the state we are about to
            // read, or wakes the future we already registered.
            let notified = self.notify.notified();
            kernal_api::rt::tokio::pin!(notified);
            notified.as_mut().enable();
            if self.is_requested() {
                return;
            }
            if self.stop_when.get().is_some() {
                let _ =
                    kernal_api::rt::tokio::time::timeout(STOP_WHEN_POLL_INTERVAL, notified).await;
            } else {
                notified.await;
            }
        }
    }
}

#[cfg(test)]
#[path = "shutdown_signal_tests.rs"]
mod tests;
