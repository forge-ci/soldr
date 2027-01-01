//! `soldr daemon stop`: bounded, verified by process identity, and never
//! "stopped" while the process lives.
//!
//! A daemon that will not exit by itself is signalled, but one that was
//! draining compiles is only signalled on `--force`.

use std::path::Path;
use std::time::{Duration, Instant};

use kernal_api::platform::process::{capture_identity, ProcessIdentity, ProcessIdentityCapture};
use running_process::broker::backend_lifecycle::verify_pid::{force_kill_pid, signal_terminate};

use crate::core::{NormalizedPath, SoldrError, SoldrPaths};
use crate::daemon::client::{self, ClientError};
use crate::daemon::protocol::StatusInfo;
use crate::daemon::session_endpoint::SessionEndpoint;

/// How long a graceful shutdown gets before escalation.
const GRACEFUL_WAIT: Duration = Duration::from_secs(30);
/// The same under `--force`.
const FORCED_WAIT: Duration = Duration::from_secs(5);
const TERMINATE_WAIT: Duration = Duration::from_secs(15);
const KILL_WAIT: Duration = Duration::from_secs(5);
const EXIT_POLL: Duration = Duration::from_millis(50);

pub(crate) fn run(paths: &SoldrPaths, sock: &Path, force: bool) -> Result<(), SoldrError> {
    // Before the shutdown request: a draining daemon stops answering status.
    let in_flight = client::status(sock)
        .ok()
        .and_then(|info| info.in_flight_compiles);
    let grace = if force { FORCED_WAIT } else { GRACEFUL_WAIT };
    match client::shutdown(sock) {
        Ok(responder) => {
            let identity = identity_of(responder.pid);
            println!(
                "soldr-daemon: waiting up to {}s for pid {} to exit",
                grace.as_secs(),
                responder.pid
            );
            let outcome = crate::daemon::lifecycle::wait_for_shutdown_responder(
                paths, sock, responder, grace,
            );
            if outcome.is_complete() {
                println!("soldr-daemon: stopped");
                return Ok(());
            }
            finish(responder.pid, identity, in_flight, force)
        }
        Err(ClientError::NotRunning) => {
            if crate::foreign_generation_owner::handle_foreign_daemon_stop(paths, sock)? {
                return Ok(());
            }
            // The root can be held by a daemon this route no longer reaches.
            let Some(owner) = root_owner(paths) else {
                println!("soldr-daemon: not running");
                return Ok(());
            };
            stop_owner(&owner, grace, force)
        }
        Err(e) => {
            // soldr#1495: current and compatibility wire shutdown both failed.
            // Let the lifecycle layer retry compatibility IPC before
            // considering a signal-safe, verified-PID fallback.
            use crate::daemon::lifecycle::{
                claimed_daemon_occupies_route, displace_stale_daemon, LifecycleSource,
            };
            if claimed_daemon_occupies_route(paths).is_some()
                && displace_stale_daemon(paths, Some(LifecycleSource::Cli))
            {
                println!("soldr-daemon: stopped through compatibility displacement");
                Ok(())
            } else {
                Err(SoldrError::Other(format!("daemon stop failed: {e:?}")))
            }
        }
    }
}

/// A live daemon holding the root, identified by what its control socket says.
struct RootOwner {
    info: StatusInfo,
    control: NormalizedPath,
}

/// The daemon holding `paths.root`, whatever route it was started under and
/// whether or not a broker still knows it.
// Every path here comes straight from, and goes straight back to, an OS or
// daemon API that takes `std::path` types.
#[cfg_attr(
    dylint_lib = "soldr_dylints",
    expect(ban_std_pathbuf, reason = "reviewed soldr_dylints exception")
)]
fn root_owner(paths: &SoldrPaths) -> Option<RootOwner> {
    use crate::daemon::lifecycle::{RootLockStatus, RootOwnershipGuard};
    if RootOwnershipGuard::lock_status(paths) != RootLockStatus::Held {
        return None;
    }
    let claimed = crate::daemon::other_generations::live_generation_owners(paths)
        .into_iter()
        .map(|owner| (owner.pid.get(), NormalizedPath::new(owner.exe.as_path())));
    // A broker that failed to adopt a claim prunes it, so ask the OS too.
    let lock = crate::cache_lib::soldr_daemon_dir(paths).join("root-owner.lock");
    let holding = crate::platform::process::inspect::find_file_holders(&lock)
        .into_iter()
        .filter(|holder| crate::daemon::lifecycle::pid_is_soldr_daemon(holder.pid))
        .map(|holder| (holder.pid, NormalizedPath::new(holder.exe)));
    claimed.chain(holding).find_map(|(pid, exe)| {
        let endpoint =
            crate::broker_identity::daemon_session_endpoint_from_executable(exe.as_path()).ok()?;
        let control = NormalizedPath::new(
            SessionEndpoint::from_host_wire(&endpoint.path)
                .control_endpoint()
                .dialable_path(),
        );
        let info = client::status_direct(control.as_path()).ok()?;
        (info.pid == pid).then_some(RootOwner { info, control })
    })
}

fn stop_owner(owner: &RootOwner, grace: Duration, force: bool) -> Result<(), SoldrError> {
    let pid = owner.info.pid;
    let identity = identity_of(pid);
    println!(
        "soldr-daemon: pid {pid} holds this root; waiting up to {}s for it to exit",
        grace.as_secs()
    );
    if client::shutdown_direct(owner.control.as_path()).is_ok() && gone_within(pid, identity, grace)
    {
        println!("soldr-daemon: stopped (pid {pid})");
        return Ok(());
    }
    finish(pid, identity, owner.info.in_flight_compiles, force)
}

/// The daemon outlived its graceful wait.
fn finish(
    pid: u32,
    identity: Option<ProcessIdentity>,
    in_flight: Option<u32>,
    force: bool,
) -> Result<(), SoldrError> {
    if let Some(compiles @ 1..) = in_flight {
        if !force {
            return Err(SoldrError::CommandTimedOut {
                message: format!(
                    "soldr-daemon: not stopped: pid {pid} is still draining {compiles} \
                     compile(s). Run `soldr daemon stop --force` to end it now"
                ),
            });
        }
    }
    if terminate(pid, identity) {
        println!("soldr-daemon: stopped (pid {pid} did not exit by itself and was terminated)");
        Ok(())
    } else {
        Err(SoldrError::CommandTimedOut {
            message: format!("soldr-daemon: not stopped: pid {pid} survived termination"),
        })
    }
}

/// SIGTERM, then SIGKILL, each only while `pid` is still the same process.
fn terminate(pid: u32, identity: Option<ProcessIdentity>) -> bool {
    if identity.is_none() {
        return !crate::platform::process::inspect::is_alive(pid);
    }
    if identity_of(pid) == identity {
        let _ = signal_terminate(pid);
    }
    if gone_within(pid, identity, TERMINATE_WAIT) {
        return true;
    }
    if identity_of(pid) == identity {
        let _ = force_kill_pid(pid);
    }
    gone_within(pid, identity, KILL_WAIT)
}

fn identity_of(pid: u32) -> Option<ProcessIdentity> {
    let ProcessIdentityCapture::Found(identity) = capture_identity(pid) else {
        return None;
    };
    Some(identity)
}

/// Whether the process `identity` named is gone. A recycled PID is gone.
fn gone_within(pid: u32, identity: Option<ProcessIdentity>, wait: Duration) -> bool {
    let deadline = Instant::now() + wait;
    loop {
        let gone = !crate::platform::process::inspect::is_alive(pid)
            || crate::platform::process::inspect::is_zombie(pid)
            || (identity.is_some() && identity_of(pid) != identity);
        if gone || Instant::now() >= deadline {
            return gone;
        }
        std::thread::sleep(EXIT_POLL);
    }
}
