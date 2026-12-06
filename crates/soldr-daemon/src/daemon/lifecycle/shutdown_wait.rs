use super::{classify_shutdown_observation, pid_is_alive, ShutdownWaitOutcome};
use crate::cache_lib::daemon_lifecycle_log_path;
use crate::core::SoldrPaths;
use std::path::Path;
use std::time::{Duration, Instant};

pub const GRACEFUL_SHUTDOWN_WAIT_TIMEOUT: Duration = Duration::from_secs(5 * 60);
const SHUTDOWN_HEARTBEAT_INTERVAL: Duration = Duration::from_secs(60);

pub fn wait_for_shutdown_responder(
    paths: &SoldrPaths,
    sock_path: &Path,
    responder: crate::daemon::protocol::ShutdownAck,
    timeout: Duration,
) -> ShutdownWaitOutcome {
    let started = Instant::now();
    let responder_endpoint = crate::daemon::backend_handle_adoption::read_broker_route_claim(paths)
        .ok()
        .flatten()
        .filter(|claim| {
            claim.pid == responder.pid && claim.started_at_unix_ms == responder.generation
        })
        .map(|claim| claim.ipc_endpoint.path);
    let mut next_heartbeat = SHUTDOWN_HEARTBEAT_INTERVAL;
    loop {
        if started.elapsed() >= next_heartbeat {
            let mut message = crate::daemon::wait_heartbeat::heartbeat_message(
                "daemon graceful shutdown",
                started.elapsed(),
                timeout,
                None,
            );
            if let Some(phase) = latest_shutdown_phase(
                paths,
                responder.pid,
                responder.generation,
                responder_endpoint.as_deref(),
            ) {
                message.push_str(&format!("; daemon phase: {phase}"));
            }
            eprintln!("{message}");
            next_heartbeat += SHUTDOWN_HEARTBEAT_INTERVAL;
        }
        let responder_pid_alive = pid_is_alive(responder.pid);
        if timeout.is_zero() || started.elapsed() >= timeout {
            return classify_shutdown_observation(responder, responder_pid_alive, None)
                .unwrap_or(ShutdownWaitOutcome::TimedOut);
        }
        let endpoint_identity = crate::daemon::client::status(sock_path)
            .ok()
            .map(|status| (status.pid, status.generation));
        if let Some(outcome) =
            classify_shutdown_observation(responder, responder_pid_alive, endpoint_identity)
        {
            return outcome;
        }
        let remaining = timeout.saturating_sub(started.elapsed());
        if remaining.is_zero() {
            return ShutdownWaitOutcome::TimedOut;
        }
        std::thread::sleep(Duration::from_millis(50).min(remaining));
    }
}

pub(crate) fn latest_shutdown_phase(
    paths: &SoldrPaths,
    pid: u32,
    responder_generation: u64,
    responder_endpoint: Option<&str>,
) -> Option<String> {
    std::fs::read_to_string(daemon_lifecycle_log_path(paths))
        .ok()?
        .lines()
        .rev()
        .filter_map(|line| serde_json::from_str::<serde_json::Value>(line).ok())
        .find_map(|event| {
            let event_pid = event.get("target_pid")?.as_u64()? as u32;
            let generation = event.get("target_generation")?.as_u64()?;
            let endpoint = event
                .get("target_endpoint")
                .and_then(|value| value.as_str());
            let name = event.get("event")?.as_str()?;
            (event_pid == pid
                && generation == responder_generation
                && responder_endpoint.is_none_or(|expected| endpoint == Some(expected))
                && name.starts_with("shutdown-phase-"))
            .then(|| name.trim_start_matches("shutdown-phase-").to_string())
        })
}

/// True when `pid`'s most recent lifecycle event in `lifecycle.jsonl` shows
/// it is already draining a graceful shutdown (`shutdown-requested`,
/// `shutdown-phase-*`, or `shutdown-cut-compiles`). Used by displacement so a
/// concurrent `daemon start` / `daemon stop` waits for the draining daemon
/// instead of misclassifying it as `protocol-mismatch` and force-killing it
/// (soldr#4204).
pub(crate) fn pid_is_draining_shutdown(paths: &SoldrPaths, pid: u32) -> bool {
    let Ok(raw) = std::fs::read_to_string(daemon_lifecycle_log_path(paths)) else {
        return false;
    };
    pid_is_draining_in_journal(&raw, pid)
}

pub(crate) fn pid_is_draining_in_journal(journal: &str, pid: u32) -> bool {
    journal
        .lines()
        .rev()
        .filter_map(|line| serde_json::from_str::<serde_json::Value>(line).ok())
        .find(|event| {
            let self_pid = event.get("pid").and_then(|v| v.as_u64()) == Some(u64::from(pid));
            let target_pid =
                event.get("target_pid").and_then(|v| v.as_u64()) == Some(u64::from(pid));
            self_pid || target_pid
        })
        .and_then(|event| {
            let name = event.get("event")?.as_str()?;
            Some(
                name == "shutdown-requested"
                    || name == "shutdown-cut-compiles"
                    || name.starts_with("shutdown-phase-"),
            )
        })
        .unwrap_or(false)
}

/// Pure policy (soldr#4204): never take the `protocol-mismatch` signal kill
/// fallback against a daemon that is already draining a graceful shutdown or
/// whose route claim proves it is the same build as the caller.
pub(crate) fn should_force_kill_unacknowledged(
    current_version_claim: bool,
    draining_shutdown: bool,
) -> bool {
    !current_version_claim && !draining_shutdown
}

pub(crate) fn wait_for_pid_exit(pid: u32, timeout: Duration) -> bool {
    let deadline = Instant::now() + timeout;
    while Instant::now() < deadline {
        if !pid_is_alive(pid) {
            return true;
        }
        let remaining = deadline.saturating_duration_since(Instant::now());
        if remaining.is_zero() {
            break;
        }
        std::thread::sleep(Duration::from_millis(50).min(remaining));
    }
    !pid_is_alive(pid)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn detects_draining_shutdown_from_most_recent_pid_event() {
        let draining = r#"{"ts_ms":1,"pid":100,"event":"spawn"}
{"ts_ms":2,"pid":100,"event":"shutdown-requested","reason":"explicit-stop"}
{"ts_ms":3,"pid":200,"event":"spawn"}"#;
        assert!(pid_is_draining_in_journal(draining, 100));
        assert!(!pid_is_draining_in_journal(draining, 200));

        let completed =
            format!("{draining}\n{{\"ts_ms\":4,\"pid\":100,\"event\":\"died-shutdown\"}}");
        assert!(!pid_is_draining_in_journal(&completed, 100));

        let in_phase =
            r#"{"ts_ms":1,"pid":100,"target_pid":100,"event":"shutdown-phase-event-batcher"}"#;
        assert!(pid_is_draining_in_journal(in_phase, 100));
    }

    #[test]
    fn force_kill_fallback_is_blocked_for_same_build_or_draining_daemon() {
        assert!(!should_force_kill_unacknowledged(true, false));
        assert!(!should_force_kill_unacknowledged(false, true));
        assert!(!should_force_kill_unacknowledged(true, true));
        assert!(should_force_kill_unacknowledged(false, false));
    }
}
