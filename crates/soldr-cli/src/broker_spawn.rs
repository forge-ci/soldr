//! Front-door broker spawner (soldr#2388).
//!
//! Every eligible top-level `soldr` invocation unconditionally ensures the v2
//! broker is running (teardown commands never resurrect it; there is no
//! env-var opt-out). The front door is the sole broker-spawner, and the
//! broker is the sole daemon-spawner (`serve_launching_backends`).
//!
//! ## Invariants
//!
//! * **Never reached on `RUSTC_WRAPPER` re-entry:** `wrapper::is_wrapper_invocation`
//!   returns in `soldr_main.rs` before this runs, preventing per-compile-unit
//!   spawn storms (soldr#2360). [`front_door_broker_spawn_eligible`] enforces
//!   the same rule as a pure, unit-testable predicate.
//! * **Detached daemon spawn:** uses
//!   `running_process::spawn_daemon_with_stdio_and_env_policy`, never bare
//!   `Command::spawn`, so on Windows the broker detaches from the caller's job
//!   object/console and waiting shells or harnesses do not hang after `soldr` exits.

use crate::core::CommandEnvExt as _;
use kernal_api::rt::tokio;
use running_process::{DaemonStdio, EnvironmentPolicy};
use std::time::{Duration, Instant};

#[path = "broker_spawn_staging.rs"]
mod staging;
use staging::stage_broker_image;

/// How long the front door actively waits for a freshly-spawned broker's
/// control listener. Bounded so a wedged or slow-starting broker can never
/// turn an ordinary `soldr` invocation into a hang.
const SPAWN_WAIT_TIMEOUT: Duration = Duration::from_secs(5);
const RESURRECTION_WAIT_TIMEOUT: Duration = Duration::from_secs(12);
const EXISTING_BROKER_RETRY_TIMEOUT: Duration = Duration::from_secs(1);
const POLL_INTERVAL: Duration = Duration::from_millis(50);

/// Whether the front door may spawn a broker. The broker-fronted daemon is
/// the only supported topology (soldr#2388): there is no legacy "direct
/// client → daemon without a broker" mode to select, so this is not a
/// topology switch. It is the one opt-out, [`BROKER_AUTOSPAWN_ENV`]`=0`, for
/// callers that will never need a daemon and would otherwise leak a broker
/// per throwaway `HOME` (soldr#3193). A wrapper compile under such a caller
/// still fails loudly with "soldr broker is unreachable" rather than
/// silently running uncached.
pub(crate) fn broker_enabled() -> bool {
    broker_enabled_for(
        crate::core::EnvKey::SoldrBrokerAutospawn
            .get_os()
            .as_deref(),
    )
}

pub(crate) fn broker_enabled_for(autospawn: Option<&std::ffi::OsStr>) -> bool {
    autospawn != Some(std::ffi::OsStr::new("0"))
}

/// Preserve Soldr's complete identity namespace plus the authoritative
/// endpoint resolver inputs across the detached front-door broker spawn.
/// `UserBaseline` intentionally removes process-local variables; without this
/// overlay the child can resolve a different home/runtime fallback than the
/// elected starter.
pub(crate) fn broker_spawn_env() -> Vec<(std::ffi::OsString, std::ffi::OsString)> {
    filter_broker_spawn_env(crate::core::snapshot_vars_os())
}

/// The per-user identity variables that select a home, config, runtime, or
/// temp location. `UserBaseline` rebuilds these from the passwd entry (Unix)
/// or the user profile (Windows), i.e. from the *real* account, so a spawn
/// that must stay under the caller's home has to overlay them explicitly.
fn is_home_identity_env(name: &std::ffi::OsStr) -> bool {
    crate::core::env::DaemonEnvKey::home(name).is_some()
}

fn filter_broker_spawn_env(
    vars: impl IntoIterator<Item = (std::ffi::OsString, std::ffi::OsString)>,
) -> Vec<(std::ffi::OsString, std::ffi::OsString)> {
    vars.into_iter()
        .filter(|(name, _)| crate::core::env::DaemonEnvKey::broker(name).is_some())
        .collect()
}

/// soldr#3516: the home-identity overlay the broker applies to every daemon
/// it launches.
///
/// The broker spawns daemons under `UserBaseline`, which rebuilds `HOME` (and
/// the rest of the home identity variables) from the real account. A broker
/// started under a test fixture's throwaway `HOME` therefore launched daemons
/// whose `HOME` was the developer's real one: they could resolve the real
/// broker endpoint, the real `~/dev` GC roots and the real default Soldr root,
/// and one such daemon outlived its test holding the real `~/.soldr` root
/// lock, wedging every host build. The broker's own identity is exactly the
/// one its starter chose ([`broker_spawn_env`] forwarded it), and it already
/// keys the broker's own paths (service definitions, staged route images), so
/// the daemons it launches inherit that same identity. `SOLDR_*` stays with
/// the route's service-definition labels, which are authoritative per route.
pub(crate) fn daemon_home_identity_env() -> Vec<(std::ffi::OsString, std::ffi::OsString)> {
    filter_daemon_home_identity_env(crate::core::snapshot_vars_os())
}

pub(crate) fn filter_daemon_home_identity_env(
    vars: impl IntoIterator<Item = (std::ffi::OsString, std::ffi::OsString)>,
) -> Vec<(std::ffi::OsString, std::ffi::OsString)> {
    vars.into_iter()
        .filter(|(name, value)| is_home_identity_env(name) && !value.is_empty())
        .collect()
}

#[path = "broker_spawn_allowlist.rs"]
mod allowlist;
#[cfg(test)]
use allowlist::front_door_broker_need;
use allowlist::is_live_daemon_recovery_command;
pub(crate) use allowlist::{
    first_command_positional, front_door_broker_spawn_eligible, front_door_toast_eligible,
};
#[cfg(test)]
pub(crate) use allowlist::{front_door_command_shape, BrokerFrontDoorNeed};

/// Governs every stdout/stderr diagnostic `maybe_spawn_broker_front_door`
/// might emit -- not just the CI endpoint banner its name refers to. A caller
/// passing `--json` / `--shell-export` / `--github-env` intends to parse or
/// `eval` this process's output, so nothing unsolicited may reach either
/// stream: soldr#2554 found a caller that merges stdout+stderr to parse
/// `soldr env --json`, and an unrelated eprintln! (the soldr#2549 broker
/// image-mismatch warning) broke that parse.
pub(crate) fn ci_endpoint_diagnostics_eligible(raw_args: &[String]) -> bool {
    !raw_args.iter().any(|arg| {
        matches!(arg.as_str(), "--json" | "--github-env" | "--shell-export")
            || arg.starts_with("--github-env=")
    })
}

/// Best-effort: confirm an existing broker or spawn one detached, then wait
/// for an active connection to its control socket. Log text is deliberately
/// not synchronization: it can be stale in the append-only spawn log and is
/// printed before the control socket is usable. A broker Hello is deliberately
/// not used either: on a registry miss, Hello is launch-capable and a mere
/// readiness check must never resurrect the daemon.
///
/// Never fails a non-compiling caller merely because eager broker startup did
/// not finish. A later cacheable compile uses the mandatory broker route and
/// reports an attributed hard failure if that route is still unavailable.
pub(crate) fn maybe_spawn_broker_front_door(raw_args: &[String]) {
    // Only allowlisted compiling / bring-up commands eagerly stage and spawn
    // the broker. Daemon-control and teardown commands (`daemon stop`,
    // `daemon status`, `cache shutdown`, `cache flush`, `cache gc`) skip cold
    // broker spawns when no daemon is claimed, but resurrect a killed broker
    // when a live claimed daemon occupies this root's route so the broker can
    // re-adopt or flush it cleanly.
    if !front_door_broker_spawn_eligible(raw_args) {
        let recover_live_daemon = broker_enabled()
            && is_live_daemon_recovery_command(raw_args)
            && crate::core::SoldrPaths::new()
                .ok()
                .and_then(|paths| {
                    soldr_daemon::daemon::lifecycle::claimed_daemon_occupies_route(&paths)
                })
                .is_some();
        if !recover_live_daemon {
            return;
        }
    }
    let diagnostics_eligible = ci_endpoint_diagnostics_eligible(raw_args);
    if diagnostics_eligible {
        emit_ci_endpoint_diagnostics();
    }
    if let Err(error) = ensure_stable_broker_ready(diagnostics_eligible) {
        if diagnostics_eligible {
            eprintln!("soldr: broker resurrection did not complete: {error}");
        }
    }
}

/// Why the broker could not be started for a command that needs the daemon.
#[derive(Debug, Clone, thiserror::Error)]
pub(crate) enum BrokerStartError {
    #[error("{0}")]
    NotReady(String),
    #[error("broker start worker panicked")]
    WorkerPanicked,
}

/// Start the broker for a command that turned out to need the daemon after
/// dispatch (soldr#5951). The front door decides from argv alone, so a command
/// outside its allowlist can reach daemon admission with no broker running.
///
/// Same start as the front door: an existing broker is kept, and
/// `SOLDR_BROKER_AUTOSPAWN=0` still wins. It runs at most once per process,
/// because callers ask from loops and from parallel lint waves and every start
/// opens the lease database (soldr#5148). A `OnceLock`, not a `Mutex`: a slow
/// start may outlast the mutex hold limit, which aborts the process.
pub(crate) fn ensure_broker_for_daemon_route() -> Result<(), BrokerStartError> {
    static OUTCOME: std::sync::OnceLock<Result<(), BrokerStartError>> = std::sync::OnceLock::new();
    if !broker_enabled() {
        return Ok(());
    }
    OUTCOME.get_or_init(start_broker_off_runtime).clone()
}

/// On its own thread, because the caller may already be inside a Tokio
/// runtime. Silent, because it may be printing a machine-readable payload.
fn start_broker_off_runtime() -> Result<(), BrokerStartError> {
    std::thread::scope(|scope| {
        scope
            .spawn(|| ensure_stable_broker_ready(false))
            .join()
            .map_err(|_| BrokerStartError::WorkerPanicked)?
            .map_err(BrokerStartError::NotReady)
    })
}

/// `diagnostics_eligible` mirrors [`ci_endpoint_diagnostics_eligible`]: when a
/// caller asked for `--json` / `--shell-export` / `--github-env`, it is going
/// to parse or `eval` this process's output, very possibly with stdout and
/// stderr merged (the soldr#938 doc comment's own `eval "$(soldr env ...)"`
/// example does exactly that). An unconditional warning here would land
/// inside that machine-readable payload and break the parse -- reproduced by
/// soldr#2554: `soldr env --json` against a broker started by a different
/// Soldr image (the common CI shape once setup-soldr's pinned binary and a
/// freshly-built checkout binary share one broker endpoint) corrupted a
/// caller's `json.loads()` with the soldr#2549 mismatch warning.
#[expect(clippy::too_many_lines, reason = "baseline, zackees/ci.yml#229")]
fn ensure_stable_broker_ready(diagnostics_eligible: bool) -> Result<(), String> {
    // soldr#2571: the `startup_trace` marks below gate on their own env var,
    // NOT on `diagnostics_eligible` — see that module's doc for why folding
    // them into the suppression would silence the exact shape that wedges.
    let endpoint = crate::broker_identity::ResolvedBrokerEndpoint::resolve()
        .map_err(|error| error.to_string())?;
    crate::startup_trace::phase(crate::startup_trace::phase::BROKER_ENDPOINT_RESOLVE);
    endpoint
        .create_owner_only_directories()
        .map_err(|error| error.to_string())?;
    crate::startup_trace::phase(crate::startup_trace::phase::BROKER_OWNER_DIRECTORIES);
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .map_err(|error| format!("could not create readiness runtime: {error}"))?;
    crate::startup_trace::phase(crate::startup_trace::phase::BROKER_PROBE_RUNTIME);
    let job_image = if crate::core::EnvKey::SoldrBrokerReplaceOnSkew
        .var()
        .is_ok_and(|value| value == "1")
    {
        Some(crate::broker_server::broker_image_instance_id().map_err(|error| error.to_string())?)
    } else {
        None
    };
    let replace_job_broker = |observed: &str| {
        crate::broker_policy::job_broker_needs_replacement(observed, job_image.as_deref())
    };
    let observed_instance = broker_instance_at(&runtime, &endpoint.bind_endpoint);
    crate::startup_trace::phase(crate::startup_trace::phase::BROKER_ADMIN_PROBE);
    if let Some(observed) = observed_instance {
        if !replace_job_broker(&observed)
            && known_bad_broker_retirement_candidate(&observed).is_none()
        {
            if diagnostics_eligible {
                warn_on_broker_image_mismatch(&observed, &endpoint.executable_path);
            }
            return Ok(());
        }
    }

    let deadlines = crate::broker_deadlines::BrokerDeadlines::from_env();
    let resurrection_start = Instant::now();
    let mut resurrection_deadline = resurrection_start + RESURRECTION_WAIT_TIMEOUT;
    let mut extended_resurrection = false;
    let mut final_attempt = false;
    // One connection serves every resurrection attempt (soldr#5150); the
    // winning attempt hands it to the lease.
    let mut lease_database = crate::broker_lease::LeaseDatabase::new(&endpoint.lease_database_path);
    let lease = loop {
        match crate::broker_lease::BrokerLease::acquire_in(&mut lease_database) {
            Ok(lease) => break lease,
            Err(crate::broker_lease::BrokerLeaseError::Fenced) => {
                if broker_instance_at(&runtime, &endpoint.bind_endpoint).is_some_and(|instance| {
                    !replace_job_broker(&instance)
                        && known_bad_broker_retirement_candidate(&instance).is_none()
                }) {
                    return Ok(());
                }
                if Instant::now() >= resurrection_deadline {
                    if !extended_resurrection {
                        extended_resurrection = true;
                        let extended = resurrection_wait_budget(
                            &deadlines,
                            crate::broker_deadlines::PressureReading::sample(),
                        );
                        if resurrection_start + extended > resurrection_deadline {
                            resurrection_deadline = resurrection_start + extended;
                            std::thread::sleep(crate::broker_lease::BrokerLease::contention_delay());
                            continue;
                        }
                    }
                    if !final_attempt {
                        final_attempt = true;
                        continue;
                    }
                    return Err(format!(
                        "broker resurrection lease expired without readiness at {}",
                        endpoint.bind_endpoint
                    ));
                }
                // A dead or PID-reused owner is reclaimable immediately. A
                // live/SIGSTOP'd owner remains fenced until expiry.
                std::thread::sleep(crate::broker_lease::BrokerLease::contention_delay());
            }
            Err(error) => return Err(error.to_string()),
        }
    };
    crate::startup_trace::phase(crate::startup_trace::phase::BROKER_LEASE);

    #[cfg(debug_assertions)]
    if !test_pause_after_lease_acquired(&lease)? {
        lease.release();
        return Ok(());
    }

    let result = (|| {
        // A winner may have become ready while this process was entering the
        // immediate transaction. Never stage or spawn after that re-probe.
        let instance = broker_instance_at(&runtime, &endpoint.bind_endpoint).or_else(|| {
            admission_endpoint_exists(&endpoint.bind_endpoint)
                .then(|| wait_for_existing_broker(&runtime, &endpoint.bind_endpoint))
                .flatten()
        });
        if let Some(instance) = instance {
            let candidate = known_bad_broker_retirement_candidate(&instance);
            if candidate.is_some() || replace_job_broker(&instance) {
                let retired = retire_mismatched_broker(
                    &endpoint,
                    &instance,
                    &lease,
                    candidate.as_ref(),
                    job_image.as_deref(),
                    diagnostics_eligible,
                )?;
                if !retired {
                    return Ok(());
                }
            } else {
                if diagnostics_eligible {
                    warn_on_broker_image_mismatch(&instance, &endpoint.executable_path);
                }
                return Ok(());
            }
        }
        if admission_endpoint_accepts_connections(&endpoint.bind_endpoint) {
            // A listener that accepts connections but cannot answer admin
            // under a startup stampede is still a live owner. Preserve it;
            // the compile handshake will either succeed or report the
            // incompatible generation on a later bounded attempt. Spawning a
            // second candidate here only creates a guaranteed bind loser.
            return Ok(());
        }
        lease.renew().map_err(|error| error.to_string())?;
        // Publish the desired image identity into the shared hash cache while
        // this process is still the sole resurrection winner. Once the
        // listener appears, every contender can compare against this cache
        // hit instead of racing a cold executable scan while the lease ages.
        let broker_instance_id = crate::broker_server::broker_image_instance_id()
            .map_err(|error| format!("could not identify broker image: {error}"))?;
        crate::startup_trace::phase(crate::startup_trace::phase::BROKER_IMAGE_HASH);
        lease.renew().map_err(|error| error.to_string())?;
        stage_broker_image(&endpoint.executable_path, &lease).map_err(|error| {
            format!(
                "could not stage stable broker image {}: {error}",
                endpoint.executable_path.display()
            )
        })?;
        crate::startup_trace::phase(crate::startup_trace::phase::BROKER_STAGE_IMAGE);

        let broker_dir = endpoint
            .executable_path
            .parent()
            .expect("broker executable has a parent");
        let log_file = open_append(&broker_dir.join("broker-spawn.log"))
            .ok_or_else(|| "could not open stable broker spawn log".to_string())?;
        let mut command = crate::core::tools::passthrough::PassthroughCommand::from_program(
            crate::core::tools::passthrough::PassthroughKind::BrokerDaemon,
            &endpoint.executable_path,
        )
        .map_err(|error| error.to_string())?
        .render_request(crate::core::tools::passthrough::PassthroughRequest {
            env_policy: crate::core::ChildEnvPolicy::Passthrough,
            forwarded: crate::core::tools::passthrough::ForwardedArgv::StrSlices(&[
                "broker", "serve",
            ]),
            // soldr#4763: detach the long-lived broker from the caller's ephemeral
            // workspace directory before exec so removing that workspace cannot
            // leave the broker with an ENOENT cwd (or block deletion on Windows).
            working_dir: Some(broker_dir),
        });
        for (name, value) in broker_spawn_env() {
            crate::core::env::DaemonEnvKey::broker(&name)
                .expect("filtered broker environment")
                .set_on(&mut command, value);
        }
        command.env_key(
            crate::core::EnvKey::SoldrInternalBrokerInstanceId,
            broker_instance_id,
        );
        let stdio = daemon_stdio(&log_file);
        lease.renew().map_err(|error| error.to_string())?;
        lease.close_connection();
        let child = running_process::spawn_daemon_with_stdio_and_env_policy(
            &mut command,
            stdio,
            EnvironmentPolicy::UserBaseline,
        )
        .map_err(|error| format!("could not spawn stable broker: {error}"))?;
        let ready =
            wait_for_stable_broker(&runtime, &endpoint.bind_endpoint, Some((&lease, child)));
        crate::startup_trace::phase(crate::startup_trace::phase::BROKER_SPAWN_WAIT);
        #[cfg(debug_assertions)]
        let ready = test_mark_replacement_ready_after_wait(ready);
        ready
    })();
    lease.release();
    result
}

/// Use the same PID and lease fencing for a known-bad broker and for an
/// explicitly job-owned broker. Concurrent newcomers re-probe under the lease.
fn retire_mismatched_broker(
    endpoint: &crate::broker_identity::ResolvedBrokerEndpoint,
    instance: &str,
    lease: &crate::broker_lease::BrokerLease,
    candidate: Option<&crate::broker_policy::KnownBadBrokerRetirement>,
    job_image: Option<&str>,
    diagnostics: bool,
) -> Result<bool, String> {
    use crate::broker_cmd::KnownBadBrokerRetirementOutcome::IdentityChanged;
    lease.check_fence().map_err(|error| error.to_string())?;
    let result = crate::broker_cmd::retire_known_bad_broker(
        &endpoint.bind_endpoint,
        instance,
        &endpoint.executable_path,
        lease,
    );
    if diagnostics {
        match (candidate, &result) {
            (Some(candidate), Ok(outcome)) => emit_known_bad_broker_retirement(candidate, *outcome),
            (Some(candidate), Err(error)) => {
                emit_known_bad_broker_retirement_failure(candidate, &error.to_string());
            }
            (None, Ok(outcome)) => eprintln!(
                "soldr: job-local broker version skew: {} -> {} ({})",
                short_broker_identity(instance),
                short_broker_identity(job_image.unwrap_or_default()),
                outcome.outcome(),
            ),
            (None, Err(error)) => eprintln!("soldr: job-local broker replacement failed: {error}"),
        }
    }
    result
        .map(|outcome| outcome != IdentityChanged)
        .map_err(|error| error.to_string())
}

#[cfg(debug_assertions)]
fn test_pause_after_lease_acquired(
    lease: &crate::broker_lease::BrokerLease,
) -> Result<bool, String> {
    let Some(milliseconds) = crate::core::EnvKey::SoldrTestBrokerLeasePauseMs
        .var()
        .ok()
        .and_then(|value| value.parse::<u64>().ok())
        .filter(|value| *value > 0)
    else {
        return Ok(true);
    };
    if let Some(path) = crate::core::EnvKey::SoldrTestBrokerLeaseReadyFile.get_os() {
        let _ = std::fs::write(path, b"acquired\n");
    }
    // Sleep in short slices so a SIGSTOP'd test owner notices wall-clock
    // lease expiry promptly after SIGCONT. One long nanosleep may be restarted
    // with its original remainder by the platform, delaying the fence check
    // for the full injected pause after the process resumes.
    let deadline = Instant::now() + Duration::from_millis(milliseconds);
    while Instant::now() < deadline {
        std::thread::sleep(Duration::from_millis(50));
    }
    match lease.check_fence() {
        Ok(()) => Ok(true),
        Err(crate::broker_lease::BrokerLeaseError::Fenced) => Ok(false),
        Err(error) => Err(error.to_string()),
    }
}

pub(crate) fn spawn_wait_budget(
    deadlines: &crate::broker_deadlines::BrokerDeadlines,
    reading: crate::broker_deadlines::PressureReading,
) -> Duration {
    match crate::broker_deadlines::pressure_first_response(deadlines, reading) {
        Some((extended, _)) => SPAWN_WAIT_TIMEOUT.max(extended),
        None => SPAWN_WAIT_TIMEOUT,
    }
}

pub(crate) fn resurrection_wait_budget(
    deadlines: &crate::broker_deadlines::BrokerDeadlines,
    reading: crate::broker_deadlines::PressureReading,
) -> Duration {
    match crate::broker_deadlines::pressure_first_response(deadlines, reading) {
        Some((extended, _)) => RESURRECTION_WAIT_TIMEOUT.max(extended),
        None => RESURRECTION_WAIT_TIMEOUT,
    }
}

fn wait_for_stable_broker(
    runtime: &tokio::runtime::Runtime,
    endpoint: &str,
    mut owned: Option<(
        &crate::broker_lease::BrokerLease,
        running_process::DaemonChild,
    )>,
) -> Result<(), String> {
    let deadlines = crate::broker_deadlines::BrokerDeadlines::from_env();
    let start = Instant::now();
    let mut budget = SPAWN_WAIT_TIMEOUT;
    let mut deadline = start + budget;
    let mut extended_for_pressure = false;
    let mut next_renew = start + Duration::from_secs(1);
    loop {
        if stable_broker_is_ready(runtime, endpoint) {
            return Ok(());
        }
        if let Some((lease, child)) = owned.as_mut() {
            if child
                .try_wait()
                .map_err(|error| format!("could not inspect broker child: {error}"))?
                .is_some()
            {
                return Err("stable broker exited before readiness".into());
            }
            if Instant::now() >= next_renew {
                lease.renew().map_err(|error| error.to_string())?;
                next_renew = Instant::now() + Duration::from_secs(1);
            }
        }
        if Instant::now() >= deadline {
            if !extended_for_pressure && owned.is_some() {
                extended_for_pressure = true;
                let stretched = spawn_wait_budget(
                    &deadlines,
                    crate::broker_deadlines::PressureReading::sample(),
                );
                if stretched > budget {
                    budget = stretched;
                    deadline = start + budget;
                    std::thread::sleep(POLL_INTERVAL);
                    continue;
                }
            }
            return Err(format!(
                "stable broker did not answer readiness at {endpoint} within {}ms",
                budget.as_millis()
            ));
        }
        std::thread::sleep(POLL_INTERVAL);
    }
}

/// Debug-fixture synchronization for the known-bad retirement race. The marker
/// is deliberately emitted only after the spawned replacement has answered
/// STATUS through [`wait_for_stable_broker`]; lease acquisition, image staging,
/// and a `start`/spawn call are all too early to prove a replacement owns the
/// route. Production builds do not contain this seam.
#[cfg(debug_assertions)]
fn test_mark_replacement_ready_after_wait(ready: Result<(), String>) -> Result<(), String> {
    let path = crate::core::EnvKey::SoldrTestKnownBadReplacementReadyFile
        .get_os()
        .map(std::path::PathBuf::from);
    write_test_replacement_ready_marker(ready, path.as_deref())
}

#[cfg(debug_assertions)]
fn write_test_replacement_ready_marker(
    ready: Result<(), String>,
    path: Option<&std::path::Path>,
) -> Result<(), String> {
    ready?;
    if let Some(path) = path {
        std::fs::write(path, b"ready\n").map_err(|error| {
            format!(
                "could not write known-bad replacement readiness marker {}: {error}",
                path.display()
            )
        })?;
    }
    Ok(())
}

/// soldr#2549: readiness is liveness. Any broker that answers admin STATUS at
/// the stable endpoint owns it, whatever image it was linked from. Folding
/// image compatibility into this predicate is what used to make an ordinary
/// front door retire and re-stage a perfectly healthy broker.
fn stable_broker_is_ready(runtime: &tokio::runtime::Runtime, endpoint: &str) -> bool {
    broker_instance_at(runtime, endpoint).is_some()
}

use crate::broker_skew::warn_on_broker_image_mismatch;
#[cfg(test)]
use crate::broker_skew::{
    broker_image_mismatch_warning, skew_already_warned, skew_marker_content, BROKER_SKEW_MARKER,
};
pub(crate) use crate::broker_skew::{observed_broker_skew, short_broker_identity, BrokerSkew};

/// The operator-facing recovery command for a broker image/version mismatch.
/// Named in the front door's warning and asserted by tests so the two cannot
/// drift apart.
pub(crate) const BROKER_REMOVE_COMMAND: &str = "soldr broker remove";

fn known_bad_broker_retirement_candidate(
    observed: &str,
) -> Option<crate::broker_policy::KnownBadBrokerRetirement> {
    match crate::broker_policy::classify_broker_instance(observed, env!("CARGO_PKG_VERSION")) {
        crate::broker_policy::BrokerInstanceDecision::RetireKnownBadOlder(candidate) => {
            Some(candidate)
        }
        crate::broker_policy::BrokerInstanceDecision::WarnOnly => None,
    }
}

fn emit_known_bad_broker_retirement(
    candidate: &crate::broker_policy::KnownBadBrokerRetirement,
    outcome: crate::broker_cmd::KnownBadBrokerRetirementOutcome,
) {
    eprintln!(
        "soldr: broker retirement {}",
        known_bad_broker_retirement_record(candidate, outcome)
    );
}

fn known_bad_broker_retirement_record(
    candidate: &crate::broker_policy::KnownBadBrokerRetirement,
    outcome: crate::broker_cmd::KnownBadBrokerRetirementOutcome,
) -> serde_json::Value {
    let staged_image_removed = matches!(
        outcome,
        crate::broker_cmd::KnownBadBrokerRetirementOutcome::Retired {
            staged_image_removed: true,
            ..
        }
    );
    serde_json::json!({
        "schema_version": 1,
        "event": "known_bad_broker_retirement",
        "old_version": candidate.observed_version.to_string(),
        "new_version": candidate.client_version.to_string(),
        "matched_range": candidate.matched_range,
        "shutdown_path": outcome.shutdown_path(),
        "outcome": outcome.outcome(),
        "staged_image_removed": staged_image_removed,
    })
}

fn emit_known_bad_broker_retirement_failure(
    candidate: &crate::broker_policy::KnownBadBrokerRetirement,
    error: &str,
) {
    eprintln!(
        "soldr: broker retirement {}",
        serde_json::json!({
            "schema_version": 1,
            "event": "known_bad_broker_retirement",
            "old_version": candidate.observed_version.to_string(),
            "new_version": candidate.client_version.to_string(),
            "matched_range": candidate.matched_range,
            "shutdown_path": "failed",
            "outcome": "failed",
            "error": error,
        })
    );
}

fn wait_for_existing_broker(runtime: &tokio::runtime::Runtime, endpoint: &str) -> Option<String> {
    let deadline = Instant::now() + EXISTING_BROKER_RETRY_TIMEOUT;
    loop {
        if let Some(instance) = broker_instance_at(runtime, endpoint) {
            return Some(instance);
        }
        if Instant::now() >= deadline {
            return None;
        }
        std::thread::sleep(POLL_INTERVAL);
    }
}

fn admission_endpoint_exists(endpoint: &str) -> bool {
    if crate::platform::host::facts::os() == crate::platform::host::facts::HostOs::Windows {
        // Named-pipe endpoints are names, not paths; nothing to stat.
        return false;
    }
    std::path::Path::new(endpoint).exists()
}

fn admission_endpoint_accepts_connections(endpoint: &str) -> bool {
    crate::platform::ipc::connect::probe_accepts_connections(endpoint)
}

fn broker_instance_at(runtime: &tokio::runtime::Runtime, endpoint: &str) -> Option<String> {
    broker_snapshot_at(runtime, endpoint).map(|(instance, _pid)| instance)
}

pub(crate) fn broker_snapshot_at(
    runtime: &tokio::runtime::Runtime,
    endpoint: &str,
) -> Option<(String, u32)> {
    crate::platform::wait::block_on_for(
        runtime,
        async {
            use kernal_api::rt::tokio::io::{AsyncReadExt as _, AsyncWriteExt as _};
            use prost::Message as _;
            use running_process::broker::protocol::{
                validate_frame_envelope, AdminReply, AdminRequest, AdminVerb, Frame, FrameKind,
                ADMIN_PAYLOAD_PROTOCOL,
            };

            let probe = async {
                let name = crate::session_transport::local_session_name(endpoint)?;
                let mut stream = crate::platform::ipc::connect::connect_local_socket(name).await?;
                let request = AdminRequest {
                    verb: AdminVerb::Status as i32,
                    json: true,
                    ..Default::default()
                };
                let request = Frame::request(ADMIN_PAYLOAD_PROTOCOL, request.encode_to_vec())
                    .with_request_id(1);
                let bytes = running_process::broker::protocol::encode_framed(&request)
                    .map_err(std::io::Error::other)?;
                stream.write_all(&bytes).await?;
                stream.flush().await?;
                let mut header = [0_u8; 5];
                stream.read_exact(&mut header).await?;
                if header[0] != running_process::broker::protocol::ENVELOPE_VERSION {
                    return Err(std::io::Error::other("wrong broker framing version"));
                }
                let len = u32::from_le_bytes(header[1..].try_into().expect("four bytes")) as usize;
                if len > running_process::broker::protocol::MAX_FRAME_BYTES {
                    return Err(std::io::Error::other("oversized readiness reply"));
                }
                let mut body = vec![0_u8; len];
                stream.read_exact(&mut body).await?;
                let response = Frame::decode(body.as_slice()).map_err(std::io::Error::other)?;
                validate_frame_envelope(&response, FrameKind::Response, ADMIN_PAYLOAD_PROTOCOL)
                    .map_err(|error| std::io::Error::other(format!("{error:?}")))?;
                if response.request_id != request.request_id {
                    return Err(std::io::Error::other("readiness request id mismatch"));
                }
                let reply = AdminReply::decode(response.payload.as_slice())
                    .map_err(std::io::Error::other)?;
                if reply.exit_code != 0 {
                    return Err(std::io::Error::other(format!(
                        "broker readiness returned exit code {}",
                        reply.exit_code
                    )));
                }
                let snapshot = crate::broker_cmd::BrokerAdminSnapshot::from_json_str(&reply.body)
                    .map_err(std::io::Error::other)?;
                let instance = snapshot.broker_instance.ok_or_else(|| {
                    std::io::Error::other("readiness reply omitted broker_instance")
                })?;
                let pid = snapshot
                    .broker_pid
                    .ok_or_else(|| std::io::Error::other("readiness reply omitted broker_pid"))?;
                Ok((instance, pid))
            };
            match tokio::time::timeout(
                crate::broker_deadlines::BrokerDeadlines::from_env().first_response,
                probe,
            )
            .await
            {
                Ok(Ok(instance)) => Some(instance),
                Ok(Err(_)) | Err(_) => None,
            }
        },
        crate::platform::wait::PROBE,
    )
    .ok()
    .flatten()
}

/// Unlink a stopped broker's admission endpoint. soldr#2549 leaves exactly one
/// caller: the deliberate `soldr broker remove` operation. A broker that exits
/// through its own cooperative drain retires the endpoint itself
/// (`broker_server::serve_loop`); a force-killed one cannot, so removal has to.
pub(crate) fn retire_admission_endpoint(endpoint: &str) -> Result<(), String> {
    if crate::platform::host::facts::os() == crate::platform::host::facts::HostOs::Windows {
        // Named-pipe listeners have no filesystem entry to unlink. Once the
        // owner exits, the stable pipe name is free for the next broker.
        return Ok(());
    }
    match std::fs::remove_file(endpoint) {
        Ok(()) => Ok(()),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(()),
        Err(error) => Err(format!(
            "could not retire the broker admission endpoint at {endpoint}: {error}"
        )),
    }
}

#[derive(Debug, PartialEq, Eq)]
struct BrokerEndpointDiagnostics {
    executable: std::path::PathBuf,
    logical: String,
    bind: String,
    log: std::path::PathBuf,
}

fn broker_endpoint_diagnostics() -> Result<BrokerEndpointDiagnostics, String> {
    let endpoint = crate::broker_identity::ResolvedBrokerEndpoint::resolve()
        .map_err(|error| error.to_string())?;
    let log = endpoint
        .executable_path
        .parent()
        .ok_or_else(|| "broker executable has no parent".to_string())?
        .join("broker-spawn.log");
    Ok(BrokerEndpointDiagnostics {
        executable: endpoint.executable_path,
        logical: endpoint.logical_socket_path,
        bind: endpoint.bind_endpoint,
        log,
    })
}

fn render_ci_endpoint_diagnostics(
    ci_label: &str,
    diagnostics: &BrokerEndpointDiagnostics,
) -> String {
    format!(
        "soldr broker endpoint: ci={ci_label} executable={} logical={} bind={} log={}",
        diagnostics.executable.display(),
        diagnostics.logical,
        diagnostics.bind,
        diagnostics.log.display()
    )
}

fn emit_ci_endpoint_diagnostics() {
    let Some(ci_label) = crate::optimize_detect::detect_ci() else {
        return;
    };
    match broker_endpoint_diagnostics() {
        Ok(diagnostics) => eprintln!("{}", render_ci_endpoint_diagnostics(ci_label, &diagnostics)),
        Err(error) => eprintln!("soldr broker endpoint: ci={ci_label} unresolved: {error}"),
    }
}

pub(crate) fn open_append(path: &std::path::Path) -> Option<std::fs::File> {
    crate::cache_lib::log_rotate::open_append_rotated(
        path,
        crate::cache_lib::log_rotate::TELEMETRY_LOG_MAX_BYTES,
    )
    .ok()
}

pub(crate) fn daemon_stdio(log: &std::fs::File) -> DaemonStdio<'_> {
    crate::platform::process::spawn::daemon_stdio(Some(log))
}

#[cfg(test)]
#[path = "broker_spawn_tests.rs"]
mod tests;

#[cfg(debug_assertions)]
#[path = "broker_staging_test.rs"]
mod staging_test;
