//! A daemon that is up but cannot serve: its control endpoint answers and both
//! data endpoints (SESSION and handoff) refuse connections.
//!
//! It keeps `root-owner.lock`, so no successor can start, and its PID is
//! alive, so the broker keeps routing to it. Every compile on the root fails
//! until someone stops it. The broker retires it here, over the daemon's own
//! control socket, and only when it reports no work at all. No signal is ever
//! sent: a recycled PID cannot answer on that socket with its predecessor's
//! identity.

use std::path::PathBuf;
use std::time::{Duration, Instant};

use crate::broker_reaper::{daemon_load, DaemonLoad};
use crate::core::SoldrPaths;
use crate::daemon::client::{shutdown_direct, status_direct};
use crate::daemon::protocol::StatusInfo;
use crate::daemon::session_endpoint::SessionEndpoint;
use kernal_api::ipc::raw::local_socket::traits::Stream as _;

/// A starting daemon answers control before its data endpoints exist.
const MIN_UPTIME_SECS: u64 = 10;
/// Between the two looks at the data endpoints: a full listen backlog is also
/// refused on macOS, and passes.
const CONFIRM_DELAY: Duration = Duration::from_millis(250);
/// How long a retirement waits for the daemon to exit. Stays inside the
/// client's handshake deadline, so its retry meets the successor.
const EXIT_WAIT: Duration = Duration::from_secs(5);
const EXIT_POLL: Duration = Duration::from_millis(50);

/// A live daemon, identified by what its own control socket reports.
pub(crate) struct ControlledDaemon {
    pub(crate) info: StatusInfo,
    session_endpoint: String,
    control: PathBuf,
}

impl ControlledDaemon {
    /// The daemon listening beside `session_endpoint`, if its control socket
    /// answers.
    fn at(session_endpoint: &str) -> Option<Self> {
        let control = SessionEndpoint::from_host_wire(session_endpoint)
            .control_endpoint()
            .dialable_path();
        let info = status_direct(&control).ok()?;
        Some(Self {
            info,
            session_endpoint: session_endpoint.to_owned(),
            control,
        })
    }

    /// Whether neither data endpoint accepts a connection.
    fn cannot_serve(&self) -> bool {
        let handoff = SessionEndpoint::from_host_wire(&self.session_endpoint)
            .handoff_endpoint()
            .logical();
        let dead = || refused(&self.session_endpoint) && refused(&handoff);
        dead() && {
            std::thread::sleep(CONFIRM_DELAY);
            dead()
        }
    }

    /// Graceful shutdown over the control socket. `true` once the process is
    /// gone.
    pub(crate) fn stop(&self, wait: Duration) -> std::io::Result<bool> {
        shutdown_direct(&self.control).map_err(|error| std::io::Error::other(error.to_string()))?;
        let deadline = Instant::now() + wait;
        while crate::platform::process::inspect::is_alive(self.info.pid) {
            if Instant::now() >= deadline {
                return Ok(false);
            }
            std::thread::sleep(EXIT_POLL);
        }
        Ok(true)
    }
}

fn refused(endpoint: &str) -> bool {
    let Ok(name) = crate::session_transport::local_session_name(endpoint) else {
        return false;
    };
    matches!(
        kernal_api::ipc::raw::local_socket::Stream::connect(name),
        Err(error) if matches!(
            error.kind(),
            std::io::ErrorKind::ConnectionRefused | std::io::ErrorKind::NotFound
        )
    )
}

/// The daemon holding `paths.root`, whatever route it was started under and
/// whether or not a broker still knows it.
pub(crate) fn root_owner(paths: &SoldrPaths) -> Option<ControlledDaemon> {
    use crate::daemon::lifecycle::{RootLockStatus, RootOwnershipGuard};
    if RootOwnershipGuard::lock_status(paths) != RootLockStatus::Held {
        return None;
    }
    let claimed = crate::daemon::other_generations::live_generation_owners(paths)
        .into_iter()
        .map(|owner| (owner.pid.get(), owner.exe.as_path().to_path_buf()));
    // A broker that failed to adopt a claim prunes it, so ask the OS too.
    let lock = crate::cache_lib::soldr_daemon_dir(paths).join("root-owner.lock");
    let holding = crate::platform::process::inspect::find_file_holders(&lock)
        .into_iter()
        .filter(|holder| crate::daemon::lifecycle::pid_is_soldr_daemon(holder.pid))
        .map(|holder| (holder.pid, holder.exe));
    claimed.chain(holding).find_map(|(pid, exe)| {
        let endpoint =
            crate::broker_identity::daemon_session_endpoint_from_executable(&exe).ok()?;
        ControlledDaemon::at(&endpoint.path).filter(|daemon| daemon.info.pid == pid)
    })
}

/// What [`retire`] found.
#[derive(Debug, PartialEq, Eq)]
pub(crate) enum Retirement {
    /// Nothing there, or a daemon that is still serving or still starting.
    NotWedged,
    Retired {
        pid: u32,
    },
    /// Wedged, but not safe to stop yet.
    Kept {
        pid: u32,
        reason: String,
    },
}

impl Retirement {
    /// The line for the broker log and the refused client.
    pub(crate) fn describe(&self) -> Option<String> {
        match self {
            Self::NotWedged => None,
            Self::Retired { pid } => Some(format!(
                "retired soldr-daemon pid={pid}: it answered control but accepted no compiles"
            )),
            Self::Kept { pid, reason } => Some(format!(
                "soldr-daemon pid={pid} answers control but accepts no compiles, and was kept: \
                 {reason}. Run `soldr daemon stop`, then retry"
            )),
        }
    }
}

/// Retire `daemon` if it cannot serve and reports no work.
pub(crate) fn retire(daemon: Option<ControlledDaemon>) -> Retirement {
    let Some(daemon) = daemon else {
        return Retirement::NotWedged;
    };
    if daemon.info.uptime_secs < MIN_UPTIME_SECS || !daemon.cannot_serve() {
        return Retirement::NotWedged;
    }
    let info = &daemon.info;
    let pid = info.pid;
    let load = daemon_load(
        info.in_flight_compiles,
        info.maintenance_active,
        info.active_resident_leases,
        info.has_active_build_lease,
    );
    if load != DaemonLoad::Idle {
        return Retirement::Kept {
            pid,
            reason: format!(
                "it still has work ({:?} compiles in flight)",
                info.in_flight_compiles
            ),
        };
    }
    match daemon.stop(EXIT_WAIT) {
        Ok(true) => Retirement::Retired { pid },
        Ok(false) => Retirement::Kept {
            pid,
            reason: "it acknowledged shutdown and is still exiting".to_owned(),
        },
        Err(error) => Retirement::Kept {
            pid,
            reason: format!("it refused shutdown ({error})"),
        },
    }
}

/// [`retire`] for the endpoint a broker just failed to dial.
pub(crate) fn retire_at(session_endpoint: &str) -> Retirement {
    retire(ControlledDaemon::at(session_endpoint))
}
