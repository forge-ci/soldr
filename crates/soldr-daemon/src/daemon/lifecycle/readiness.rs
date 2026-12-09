use super::current_version_claim_matches;
use crate::core::SoldrPaths;
use std::io::ErrorKind;
use std::path::Path;
use std::time::{Duration, Instant};

/// Bound for the short transition where a broker route exists but its prior
/// endpoint generation is still retiring.
pub const STATUS_RETIRING_RETRY_TIMEOUT: Duration = Duration::from_secs(5);

/// Explicit start waits longer than an ordinary status query because a route
/// can pass the broker's session-endpoint probe before its control endpoint is
/// accepting requests on a heavily loaded host.
///
/// 120 s, not 30 s. The route claim is published *before* the daemon's own
/// heavyweight startup finishes: `run_server` writes the claim, then awaits
/// SQLite init on the blocking pool, then awaits the embedded compile service,
/// and only then spawns the control accept loop — so every status probe in
/// that window lands in the listener backlog and burns its full 2 s reply
/// budget without an answer. A cold debug-build daemon measured 31 s of that
/// on a runner shared with a concurrent release matrix (the status probe one
/// second after the failure succeeded), which is the same "budget clipping
/// real, bounded work" shape that raised `DAEMON_START_ROUTE_BUDGET` to 180 s
/// (soldr#2883). The wait returns on the first matching status, so the larger
/// budget costs nothing when healthy and only bounds the loaded-host case.
pub const START_STATUS_READY_TIMEOUT: Duration = Duration::from_secs(120);

/// Transport faults that mean "this endpoint is not answering *yet*", as
/// opposed to "this endpoint answered and said no".
///
/// `WouldBlock` and `TimedOut` are the two spellings of a socket/pipe read
/// deadline — which one surfaces depends on the platform, exactly as
/// [`crate::daemon::client`]'s own `is_deadline_error` documents — and
/// `client::status` runs on a 2 s reply budget, so a daemon that has accepted
/// the connection but is still initializing produces one of them.
fn retiring_endpoint_error(error: &crate::daemon::client::ClientError) -> bool {
    matches!(error, crate::daemon::client::ClientError::Io(io)
        if matches!(io.kind(), ErrorKind::BrokenPipe | ErrorKind::ConnectionReset | ErrorKind::UnexpectedEof | ErrorKind::WouldBlock | ErrorKind::TimedOut))
}

/// A negotiated-route readiness wait that ran out of budget, carrying what it
/// observed so the next diagnosis does not start from a bare `WouldBlock`
/// (soldr#3126).
#[derive(Debug)]
pub struct NegotiatedRouteError {
    pub error: crate::daemon::client::ClientError,
    pub waited: Duration,
    pub probes: u32,
    /// Whether a matching broker route claim ever became readable during the
    /// wait. `false` means the daemon never got as far as publishing its
    /// identity, which points at daemon start-up, not at the control endpoint.
    pub claim_observed: bool,
    /// The PID from the most recently observed matching route claim, if any.
    pub claimed_pid: Option<u32>,
    /// Whether `claimed_pid` was alive at the time the readiness wait failed.
    pub claimed_pid_alive: Option<bool>,
}

impl std::fmt::Display for NegotiatedRouteError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(
            f,
            "waited {:.1}s across {} status probes; matching route claim was {} (claimed_pid={:?}, claimed_pid_alive={:?}): {:?}",
            self.waited.as_secs_f64(),
            self.probes,
            if self.claim_observed {
                "observed"
            } else {
                "never observed"
            },
            self.claimed_pid,
            self.claimed_pid_alive,
            self.error,
        )
    }
}

impl std::error::Error for NegotiatedRouteError {}

struct RetryOutcome {
    result: Result<crate::daemon::protocol::StatusInfo, crate::daemon::client::ClientError>,
    waited: Duration,
    probes: u32,
    claim_observed: bool,
    claimed_pid: Option<u32>,
    claimed_pid_alive: Option<bool>,
}

fn retry_status_until_ready<F, R, L>(
    mut status: F,
    mut retiring_route_is_verified: R,
    mut pid_is_alive: L,
    timeout: Duration,
    require_verified_identity: bool,
) -> RetryOutcome
where
    F: FnMut() -> Result<crate::daemon::protocol::StatusInfo, crate::daemon::client::ClientError>,
    R: FnMut() -> Option<(u32, u64)>,
    L: FnMut(u32) -> bool,
{
    let started = Instant::now();
    let mut probes = 0u32;
    let mut claim_observed = false;
    let mut claimed_pid = None;
    let mut claimed_pid_alive = None;
    let result = loop {
        let expected = retiring_route_is_verified();
        if let Some((pid, _)) = expected {
            claim_observed = true;
            claimed_pid = Some(pid);
        }
        probes += 1;
        match status() {
            Ok(status)
                if expected.is_some_and(|identity| identity == (status.pid, status.generation))
                    || (!require_verified_identity && expected.is_none()) =>
            {
                break Ok(status)
            }
            Ok(_status) if started.elapsed() < timeout => {
                std::thread::sleep(Duration::from_millis(25));
            }
            Ok(status) => {
                claimed_pid_alive = claimed_pid.map(&mut pid_is_alive);
                break Err(crate::daemon::client::ClientError::Protocol(format!(
                    "status generation pid={} generation={} did not match the verified route claim",
                    status.pid, status.generation
                )));
            }
            // soldr#3126: on the negotiated path the caller has just been told
            // by the broker that the route is published and is explicitly
            // waiting for readiness, so a transient transport fault must be
            // retried for the whole budget even before the route claim is
            // readable. The daemon writes that claim part-way through
            // `run_server`, after hashing its own image and binding the
            // session listener, so the first probes legitimately land in a
            // window where `expected` is still `None` — gating the retry on
            // `expected.is_some()` made the very first 2 s reply timeout
            // terminal and left the 30 s budget unused. The unverified path
            // (`require_verified_identity == false`) keeps demanding identity
            // evidence before it retries.
            Err(error)
                if retiring_endpoint_error(&error)
                    && (expected.is_some() || require_verified_identity)
                    && started.elapsed() < timeout =>
            {
                std::thread::sleep(Duration::from_millis(25));
            }
            // soldr#4688: on a negotiated start, a transient `NotRunning`
            // (for example, a Windows named pipe momentarily unavailable while
            // the control-endpoint pool warms up) must be retried while the
            // claimed daemon process is still alive; if the process has exited,
            // fail immediately instead of burning the 120 s budget.
            Err(crate::daemon::client::ClientError::NotRunning) if require_verified_identity => {
                let alive = expected.map(|(pid, _)| pid_is_alive(pid));
                claimed_pid_alive = alive.or_else(|| claimed_pid.map(&mut pid_is_alive));
                if alive == Some(true) && started.elapsed() < timeout {
                    std::thread::sleep(Duration::from_millis(25));
                } else {
                    break Err(crate::daemon::client::ClientError::NotRunning);
                }
            }
            Err(error) => {
                claimed_pid_alive = claimed_pid.map(&mut pid_is_alive);
                break Err(error);
            }
        }
    };
    RetryOutcome {
        result,
        waited: started.elapsed(),
        probes,
        claim_observed,
        claimed_pid,
        claimed_pid_alive,
    }
}

pub(crate) fn status_with_retiring_retry<F, R>(
    status: F,
    retiring_route_is_verified: R,
    timeout: Duration,
    require_verified_identity: bool,
) -> Result<crate::daemon::protocol::StatusInfo, crate::daemon::client::ClientError>
where
    F: FnMut() -> Result<crate::daemon::protocol::StatusInfo, crate::daemon::client::ClientError>,
    R: FnMut() -> Option<(u32, u64)>,
{
    retry_status_until_ready(
        status,
        retiring_route_is_verified,
        crate::platform::process::inspect::is_alive,
        timeout,
        require_verified_identity,
    )
    .result
}

#[cfg(test)]
pub(crate) fn status_with_retiring_retry_and_liveness<F, R, L>(
    status: F,
    retiring_route_is_verified: R,
    pid_is_alive: L,
    timeout: Duration,
    require_verified_identity: bool,
) -> Result<crate::daemon::protocol::StatusInfo, crate::daemon::client::ClientError>
where
    F: FnMut() -> Result<crate::daemon::protocol::StatusInfo, crate::daemon::client::ClientError>,
    R: FnMut() -> Option<(u32, u64)>,
    L: FnMut(u32) -> bool,
{
    retry_status_until_ready(
        status,
        retiring_route_is_verified,
        pid_is_alive,
        timeout,
        require_verified_identity,
    )
    .result
}

#[cfg(test)]
pub(crate) fn status_after_negotiated_route_with_liveness<F, R, L>(
    status: F,
    retiring_route_is_verified: R,
    pid_is_alive: L,
    timeout: Duration,
) -> Result<crate::daemon::protocol::StatusInfo, NegotiatedRouteError>
where
    F: FnMut() -> Result<crate::daemon::protocol::StatusInfo, crate::daemon::client::ClientError>,
    R: FnMut() -> Option<(u32, u64)>,
    L: FnMut(u32) -> bool,
{
    let outcome = retry_status_until_ready(
        status,
        retiring_route_is_verified,
        pid_is_alive,
        timeout,
        true,
    );
    match outcome.result {
        Ok(status) => Ok(status),
        Err(error) => Err(NegotiatedRouteError {
            error,
            waited: outcome.waited,
            probes: outcome.probes,
            claim_observed: outcome.claim_observed,
            claimed_pid: outcome.claimed_pid,
            claimed_pid_alive: outcome.claimed_pid_alive,
        }),
    }
}

pub fn status_after_route_ready(
    paths: &SoldrPaths,
    sock_path: &Path,
    timeout: Duration,
) -> Result<crate::daemon::protocol::StatusInfo, crate::daemon::client::ClientError> {
    status_with_retiring_retry(
        || crate::daemon::client::status(sock_path),
        || verified_route_identity(paths),
        timeout,
        false,
    )
}

pub fn status_after_negotiated_route(
    paths: &SoldrPaths,
    sock_path: &Path,
    backend_pipe: &str,
    daemon_version: &str,
    timeout: Duration,
) -> Result<crate::daemon::protocol::StatusInfo, NegotiatedRouteError> {
    let outcome = retry_status_until_ready(
        || crate::daemon::client::status(sock_path),
        || negotiated_route_identity(paths, backend_pipe, daemon_version),
        crate::platform::process::inspect::is_alive,
        timeout,
        true,
    );
    match outcome.result {
        Ok(status) => Ok(status),
        Err(error) => Err(NegotiatedRouteError {
            error,
            waited: outcome.waited,
            probes: outcome.probes,
            claim_observed: outcome.claim_observed,
            claimed_pid: outcome.claimed_pid,
            claimed_pid_alive: outcome.claimed_pid_alive,
        }),
    }
}

fn negotiated_route_identity(
    paths: &SoldrPaths,
    backend_pipe: &str,
    daemon_version: &str,
) -> Option<(u32, u64)> {
    let claim = crate::daemon::backend_handle_adoption::read_broker_route_claim(paths)
        .ok()
        .flatten()?;
    (daemon_version == crate::daemon::backend_handle_adoption::SOLDR_DAEMON_SERVICE_VERSION
        && current_version_claim_matches(paths)
        && claim.ipc_endpoint.path == backend_pipe
        && claim.boot_id == running_process::broker::host_identity::current().boot_id)
        .then_some((claim.pid, claim.started_at_unix_ms))
}

fn verified_route_identity(paths: &SoldrPaths) -> Option<(u32, u64)> {
    let claim = crate::daemon::backend_handle_adoption::read_broker_route_claim(paths)
        .ok()
        .flatten()?;
    if !current_version_claim_matches(paths) {
        return None;
    }
    let handle = crate::daemon::backend_handle_adoption::probe_soldr_daemon(paths)?;
    (handle.pid() == claim.pid).then_some((claim.pid, claim.started_at_unix_ms))
}
