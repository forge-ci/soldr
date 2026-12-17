/// Monotonic per-daemon compile counter. The id is stable within one
/// daemon process and meaningless across restarts — exactly the scope
/// the `SOLDR_DAEMON_TRACE` JSONL is designed for.
pub(crate) fn next_compile_id() -> String {
    use std::sync::atomic::{AtomicU64, Ordering as AOrdering};
    static SEQ: AtomicU64 = AtomicU64::new(0);
    let n = SEQ.fetch_add(1, AOrdering::Relaxed);
    format!("c{n:08x}")
}

/// Best-effort resolver for the `~/.soldr/cache/cook/<sha256>.tar.zst`
/// path. Returns the canonical content-addressed file even when the
/// file does not yet exist on disk — the path is informational only;
/// PR 3 (`Response::CookHit` consumer) is responsible for verifying
/// the sha256 of the bytes it reads.
fn cook_artifact_path(paths: &SoldrPaths, sha256: &[u8; 32]) -> PathBuf {
    paths
        .cache
        .join("cook")
        .join(format!("{}.tar.zst", hex_lower(sha256)))
}

fn hex_lower(bytes: &[u8; 32]) -> String {
    const HEX: &[u8; 16] = b"0123456789abcdef";
    let mut out = String::with_capacity(64);
    for byte in bytes {
        out.push(HEX[(byte >> 4) as usize] as char);
        out.push(HEX[(byte & 0x0F) as usize] as char);
    }
    out
}

/// Is the daemon idle enough to exit? Compiles and maintenance are activity
/// (soldr#3377): SESSION compiles arriving through the shims never touch the
/// control-request clock, so without this a build running past the idle
/// timeout lost its daemon mid-flight and every in-flight compile saw
/// "SESSION relay closed before Exit".
fn idle_exit_due(
    idle_for: Duration,
    idle_timeout: Duration,
    inflight_compiles: usize,
    maintenance_active: bool,
) -> bool {
    inflight_compiles == 0 && !maintenance_active && idle_for >= idle_timeout
}

async fn run_idle_watchdog(state: Arc<State>, idle_timeout: Duration) {
    let mut missing_image = crate::daemon::lifecycle::MissingImageDetector::default();
    loop {
        kernal_api::rt::tokio::time::sleep(IDLE_POLL_INTERVAL).await;
        let inflight = crate::daemon::inflight_compiles::count();
        if inflight > 0 || state.maintenance_activity.is_active() {
            // Restart the idle clock: the timeout counts from the last
            // compile or maintenance, not from the last control request.
            state.touch_activity();
            missing_image.observe(Some(true));
            continue;
        }
        let idle_due = idle_exit_due(
            state.idle_for(),
            idle_timeout,
            inflight,
            state.maintenance_activity.is_active(),
        );
        let superseded = !idle_due
            && own_image_superseded(
                &mut missing_image,
                crate::daemon::lifecycle::daemon_image_present(),
            );
        if idle_due || superseded {
            // Tag the exit reason BEFORE notifying so the main task's
            // post-shutdown lifecycle JSONL emit picks `died-idle`.
            state.exit_via_idle.store(true, Ordering::Relaxed);
            let cause = if superseded {
                crate::daemon::lifecycle::ShutdownCause::MissingImage
            } else {
                crate::daemon::lifecycle::ShutdownCause::IdleTimeout
            };
            state.shutdown.request_with_cause(cause);
            return;
        }
    }
}

/// Has this daemon's own executable been persistently absent? (soldr#4335, soldr#4603)
///
/// Gate and fixture roots are removed wholesale when their run ends, so an
/// idle daemon whose image is genuinely gone should stand down before the
/// 15-minute maintenance detector fires. Require `DAEMON_IMAGE_MISSING_STRIKES`
/// consecutive idle ticks (`MissingImageDetector`) rather than exiting on a
/// single transient `false` sighting.
fn own_image_superseded(
    detector: &mut crate::daemon::lifecycle::MissingImageDetector,
    present: Option<bool>,
) -> bool {
    detector.observe(present)
}

/// Exit as soon as the process that asked for this daemon is gone.
///
/// Separate from the idle watchdog on purpose: an owned daemon may be busy
/// right up to the moment its owner dies, so idleness is the wrong signal.
/// It shares `IDLE_POLL_INTERVAL` because both are coarse liveness polls and
/// a second cadence would only add a knob.
async fn run_owner_watchdog(state: Arc<State>, owner_pid: u32) {
    loop {
        kernal_api::rt::tokio::time::sleep(IDLE_POLL_INTERVAL).await;
        if state.shutdown.is_requested() {
            return;
        }
        if super::server::owner_has_exited(Some(owner_pid)) {
            // Tagged as an idle exit so the lifecycle JSONL records a chosen
            // shutdown rather than a crash. The two are the same class of
            // event: the daemon decided it had no further reason to run.
            state.exit_via_idle.store(true, Ordering::Relaxed);
            state
                .shutdown
                .request_with_cause(crate::daemon::lifecycle::ShutdownCause::OwnerExited {
                    owner_pid,
                });
            return;
        }
    }
}

/// Used by the `soldr daemon` CLI to derive sockets and paths in one
/// place. Mirrors [`crate::daemon::client::default_sock_path`].
pub fn server_sock_path(paths: &SoldrPaths) -> PathBuf {
    crate::daemon::client::default_sock_path(paths)
}

#[cfg(test)]
mod idle_watchdog_tests {
    use super::*;

    #[test]
    fn a_daemon_with_compiles_in_flight_is_never_idle() {
        let timeout = Duration::from_secs(1800);
        assert!(!idle_exit_due(timeout * 10, timeout, 1, false));
        assert!(!idle_exit_due(timeout * 10, timeout, 16, false));
    }

    #[test]
    fn maintenance_keeps_native_idle_watchdog_alive() {
        let timeout = Duration::from_secs(1800);
        assert!(!idle_exit_due(timeout * 10, timeout, 0, true));
        assert!(idle_exit_due(timeout * 10, timeout, 0, false));
    }

    #[test]
    fn an_idle_daemon_exits_only_after_the_timeout() {
        let timeout = Duration::from_secs(1800);
        assert!(!idle_exit_due(
            timeout - Duration::from_secs(1),
            timeout,
            0,
            false
        ));
        assert!(idle_exit_due(timeout, timeout, 0, false));
    }

    #[test]
    fn missing_image_exit_requires_consecutive_strikes() {
        let mut detector = crate::daemon::lifecycle::MissingImageDetector::default();
        assert!(!own_image_superseded(&mut detector, Some(false)));
        assert!(!own_image_superseded(&mut detector, Some(false)));
        // A transient sighting clears the strike count.
        assert!(!own_image_superseded(&mut detector, Some(true)));
        assert!(!own_image_superseded(&mut detector, Some(false)));
        assert!(!own_image_superseded(&mut detector, Some(false)));
        assert!(own_image_superseded(&mut detector, Some(false)));
    }
}
