//! Cross-generation root-ownership resolution for broker routes,
//! `soldr daemon status`, and `soldr daemon stop` (forge-ci/soldr#4757).
//!
//! Per soldr#4339, `<SOLDR_CACHE_DIR>/cache/soldr-daemon/root-owner.lock` is
//! exclusive across all daemon generations, while each binary image computes a
//! distinct broker route name. When another live generation already owns the
//! root, this module lets:
//! - `soldr daemon status` report that live owner instead of lying `not running`
//! - `soldr daemon stop` shut down only that root's owner without tearing down
//!   unrelated scoped daemons via `soldr broker remove`
//! - compile front doors and SESSION clients adopt a protocol-compatible live
//!   owner (or fail fast with an actionable refusal) instead of spawning doomed
//!   daemon children that exit 1 with `AddrInUse`.

use std::io;
use std::path::Path;
use std::time::{Duration, Instant};

use crate::broker_control_transport::with_service_override;
use crate::core::{SoldrError, SoldrPaths};
use crate::daemon::client;
use crate::daemon::other_generations::{active_foreign_generation_owner, GenerationOwner};
use crate::daemon::protocol::{StatusInfo, PROTOCOL_VERSION};

/// Outcome of checking whether another live generation owns `paths.root`
/// before dialing or registering `own_service`.
#[derive(Debug)]
pub(crate) enum ForeignRouteResolution {
    /// No foreign live generation owns this root; proceed with `own_service`.
    UseOwn,
    /// A live foreign generation owns this root and speaks our exact
    /// [`PROTOCOL_VERSION`]; callers may route directly to `owner.generation`.
    AdoptForeign {
        owner: GenerationOwner,
        info: Box<StatusInfo>,
    },
    /// A live foreign generation owns this root but is incompatible or
    /// unreachable on control; fail fast instead of spawning doomed children.
    IncompatibleForeign {
        owner: GenerationOwner,
        reason: String,
    },
}

/// Inspect `paths` for a live foreign-generation owner before dialing or
/// registering `own_service`.
pub(crate) fn resolve_compile_route(
    paths: &SoldrPaths,
    own_service: &str,
) -> ForeignRouteResolution {
    resolve_compile_route_with(paths, own_service, |service| {
        let sock = client::default_sock_path(paths);
        with_service_override(service, || client::status(&sock))
    })
}

/// Bounded grace window when a foreign generation's claim is still visible on
/// disk while its broker route already reports `NotRunning` (e.g., immediately
/// after `setup-soldr/cook` finishes and its daemon is releasing `root-owner.lock`).
const FOREIGN_NOT_RUNNING_GRACE: Duration = Duration::from_secs(3);
const FOREIGN_NOT_RUNNING_POLL: Duration = Duration::from_millis(50);

fn resolve_compile_route_with(
    paths: &SoldrPaths,
    own_service: &str,
    probe_status: impl Fn(&str) -> Result<StatusInfo, client::ClientError>,
) -> ForeignRouteResolution {
    resolve_compile_route_with_grace(
        paths,
        own_service,
        FOREIGN_NOT_RUNNING_GRACE,
        FOREIGN_NOT_RUNNING_POLL,
        probe_status,
    )
}

fn resolve_compile_route_with_grace(
    paths: &SoldrPaths,
    own_service: &str,
    not_running_grace: Duration,
    poll_interval: Duration,
    probe_status: impl Fn(&str) -> Result<StatusInfo, client::ClientError>,
) -> ForeignRouteResolution {
    let deadline = Instant::now() + not_running_grace;
    loop {
        let Some(owner) = active_foreign_generation_owner(paths, own_service) else {
            return ForeignRouteResolution::UseOwn;
        };
        // If our own generation also has a live claim on this root, prefer our own.
        if crate::daemon::other_generations::live_generation_owners(paths)
            .iter()
            .any(|entry| entry.generation == own_service)
        {
            return ForeignRouteResolution::UseOwn;
        }
        match probe_status(&owner.generation) {
            Ok(info) if info.version == PROTOCOL_VERSION => {
                return ForeignRouteResolution::AdoptForeign {
                    owner,
                    info: Box::new(info),
                };
            }
            Ok(info) => {
                return ForeignRouteResolution::IncompatibleForeign {
                    owner,
                    reason: format!(
                        "protocol mismatch (active daemon protocol={}, this cli protocol={})",
                        info.version, PROTOCOL_VERSION
                    ),
                };
            }
            Err(client::ClientError::NotRunning) if Instant::now() < deadline => {
                // An exiting foreign generation (for example right after
                // `setup-soldr/cook` completes) can transiently show a live
                // claim while its broker route is already `NotRunning`. Poll
                // briefly for the claim to clear before refusing.
                std::thread::sleep(poll_interval);
            }
            Err(err) => {
                let reason = describe_unreachable_foreign_owner(paths, &owner, &err);
                return ForeignRouteResolution::IncompatibleForeign { owner, reason };
            }
        }
    }
}

fn describe_unreachable_foreign_owner(
    paths: &SoldrPaths,
    owner: &GenerationOwner,
    err: &client::ClientError,
) -> String {
    let lock_status = crate::daemon::lifecycle::RootOwnershipGuard::lock_status(paths);
    let exe_exists = owner.exe.exists();
    let broker_socket = crate::broker_identity::ResolvedBrokerEndpoint::resolve()
        .map(|endpoint| {
            if endpoint.bind_endpoint == endpoint.logical_socket_path {
                endpoint.bind_endpoint
            } else {
                format!(
                    "{} (logical {})",
                    endpoint.bind_endpoint, endpoint.logical_socket_path
                )
            }
        })
        .unwrap_or_else(|_| "<unresolved>".to_string());
    describe_unreachable_foreign_owner_with(err, lock_status, exe_exists, &broker_socket)
}

fn describe_unreachable_foreign_owner_with(
    err: &client::ClientError,
    lock_status: crate::daemon::lifecycle::RootLockStatus,
    exe_exists: bool,
    broker_socket: &str,
) -> String {
    if matches!(err, client::ClientError::NotRunning) {
        if lock_status == crate::daemon::lifecycle::RootLockStatus::Held && exe_exists {
            return format!(
                "active root owner is not reachable on this broker ({err:?}; \
                 root-owner.lock={}, owner_exe_exists={exe_exists}, \
                 caller_broker={broker_socket} — likely owned by a live daemon managed \
                 by a different broker instance)",
                lock_status.as_str(),
            );
        }
        return format!(
            "active root owner is not reachable for adoption ({err:?}; \
             root-owner.lock={}, owner_exe_exists={exe_exists}, \
             caller_broker={broker_socket} — possible stale or recycled-PID claim)",
            lock_status.as_str(),
        );
    }
    format!(
        "active root owner is not reachable for adoption ({err:?}; \
         root-owner.lock={}, owner_exe_exists={exe_exists}, \
         caller_broker={broker_socket})",
        lock_status.as_str(),
    )
}

pub(crate) fn incompatible_foreign_owner_message(
    paths: &SoldrPaths,
    owner: &GenerationOwner,
    reason: &str,
) -> String {
    format!(
        "soldr root ownership is held by another live generation on {}: \
         route {} (pid {}, image {}): {reason}. \
         Run `soldr daemon status` to inspect it, `soldr daemon stop` to stop it cleanly, \
         or set SOLDR_CACHE_DIR=<scratch dir> for an isolated root (soldr#4757).",
        paths.root.display(),
        owner.generation,
        owner.pid,
        owner.exe.display(),
    )
}

/// Resolve the broker service name for a SESSION compile in `session_transport`.
/// Adopts a protocol-compatible live foreign owner on the same root, or fails
/// fast without spawning a doomed generation-B daemon child.
pub(crate) fn resolve_session_service_name() -> io::Result<String> {
    let own = crate::daemon::backend_handle_adoption::broker_service_name()?;
    // Respect explicit SOLDR_BROKER_SERVICE handed down by the front door.
    if crate::core::EnvKey::SoldrBrokerService
        .var()
        .ok()
        .is_some_and(|v| !v.is_empty())
    {
        return Ok(own);
    }
    let Ok(paths) = SoldrPaths::new() else {
        return Ok(own);
    };
    match resolve_compile_route(&paths, &own) {
        ForeignRouteResolution::UseOwn => Ok(own),
        ForeignRouteResolution::AdoptForeign { owner, .. } => Ok(owner.generation),
        ForeignRouteResolution::IncompatibleForeign { owner, reason } => Err(io::Error::new(
            io::ErrorKind::AddrInUse,
            incompatible_foreign_owner_message(&paths, &owner, &reason),
        )),
    }
}

/// Fallback for `soldr daemon status` when the caller's own image-keyed route
/// returned `NotRunning`. Returns `Ok(true)` if a live foreign generation owns
/// `paths.root` and was reported.
pub(crate) fn handle_foreign_daemon_status(
    paths: &SoldrPaths,
    sock: &Path,
    json: bool,
) -> Result<bool, SoldrError> {
    let own = crate::daemon::backend_handle_adoption::broker_service_name().unwrap_or_default();
    let Some(owner) = active_foreign_generation_owner(paths, &own) else {
        return Ok(false);
    };
    match with_service_override(&owner.generation, || client::status(sock)) {
        Ok(info) => {
            if json {
                println!(
                    "{}",
                    serde_json::json!({
                        "running": true,
                        "foreign_generation": true,
                        "route": owner.generation,
                        "image": owner.exe,
                        "pid": info.pid,
                        "generation": info.generation,
                        "uptime_secs": info.uptime_secs,
                        "protocol_version": info.version,
                        "root": paths.root,
                    })
                );
            } else {
                crate::daemon_status_render::render(&info, paths, false);
                println!(
                    "  owner note: foreign generation route {} (image {}) owns {}",
                    owner.generation,
                    owner.exe.display(),
                    paths.root.display()
                );
            }
        }
        Err(_) => {
            if json {
                println!(
                    "{}",
                    serde_json::json!({
                        "running": true,
                        "foreign_generation": true,
                        "reachable": false,
                        "route": owner.generation,
                        "pid": owner.pid,
                        "image": owner.exe,
                        "root": paths.root,
                    })
                );
            } else {
                println!(
                    "soldr-daemon: active foreign generation {} (pid={}, image={}) owns {} \
                     (control RPC unreachable; run `soldr daemon stop` to stop it)",
                    owner.generation,
                    owner.pid,
                    owner.exe.display(),
                    paths.root.display(),
                );
            }
        }
    }
    Ok(true)
}

/// Fallback for `soldr daemon stop` when the caller's own image-keyed route
/// returned `NotRunning`. Stops only the live foreign generation holding
/// `paths.root`, preserving unrelated scoped daemons on the shared broker.
pub(crate) fn handle_foreign_daemon_stop(
    paths: &SoldrPaths,
    sock: &Path,
) -> Result<bool, SoldrError> {
    let own = crate::daemon::backend_handle_adoption::broker_service_name().unwrap_or_default();
    let Some(owner) = active_foreign_generation_owner(paths, &own) else {
        return Ok(false);
    };
    match with_service_override(&owner.generation, || client::shutdown(sock)) {
        Ok(responder) => {
            let deadline = Instant::now() + crate::daemon::lifecycle::GRACEFUL_SHUTDOWN_WAIT_TIMEOUT;
            while Instant::now() < deadline
                && crate::daemon::other_generations::pid_is_alive(responder.pid)
            {
                std::thread::sleep(Duration::from_millis(50));
            }
            if !crate::daemon::other_generations::pid_is_alive(responder.pid) {
                println!(
                    "soldr-daemon: stopped foreign generation {} (pid {})",
                    owner.generation, responder.pid
                );
                Ok(true)
            } else {
                Err(SoldrError::Other(format!(
                    "foreign daemon generation {} (pid {}) acknowledged shutdown but is still \
                     exiting after {}s; it was not force-killed",
                    owner.generation,
                    responder.pid,
                    crate::daemon::lifecycle::GRACEFUL_SHUTDOWN_WAIT_TIMEOUT.as_secs(),
                )))
            }
        }
        Err(err) => Err(SoldrError::Other(format!(
            "foreign daemon generation {} (pid {}, image {}) owns {} and could not be stopped \
             via control RPC ({err:?}); run `soldr broker remove` only if stopping all shared-broker daemons is acceptable",
            owner.generation,
            owner.pid,
            owner.exe.display(),
            paths.root.display(),
        ))),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use prost::Message as _;

    fn write_claim(paths: &SoldrPaths, generation: &str) -> u32 {
        let daemon =
            crate::daemon::backend_handle_adoption::current_daemon_process(paths, Some(30))
                .expect("daemon identity");
        let dir = crate::cache_lib::soldr_daemon_dir(paths)
            .join("generations")
            .join(generation);
        std::fs::create_dir_all(&dir).unwrap();
        let mut buf = Vec::new();
        daemon.to_proto().encode(&mut buf).unwrap();
        std::fs::write(dir.join("broker-route-claim.pb"), buf).unwrap();
        daemon.pid
    }

    fn status_with_protocol(version: u32, pid: u32) -> StatusInfo {
        StatusInfo {
            version,
            pid,
            generation: 1,
            uptime_secs: 5,
            request_count: 1,
            cook_stats: None,
            compile_backend: crate::daemon::protocol::COMPILE_BACKEND_EMBEDDED.into(),
            compile_jobs: 4,
            compile_jobs_source: "test".into(),
            in_flight_compiles: Some(0),
            maintenance_active: Some(false),
            admission: None,
        }
    }

    #[test]
    fn adopts_protocol_compatible_foreign_generation_without_spawning() {
        let tmp = kernal_api::fs::TemporaryDirectory::new().unwrap();
        let paths = SoldrPaths::with_root(tmp.path().join("root"));
        let pid = write_claim(&paths, "soldr-daemon-gen-a");

        let resolution = resolve_compile_route_with(&paths, "soldr-daemon-gen-b", |service| {
            assert_eq!(service, "soldr-daemon-gen-a");
            Ok(status_with_protocol(PROTOCOL_VERSION, pid))
        });
        match resolution {
            ForeignRouteResolution::AdoptForeign { owner, .. } => {
                assert_eq!(owner.generation, "soldr-daemon-gen-a");
                assert_eq!(owner.pid, pid);
            }
            other => panic!("expected AdoptForeign, got {other:?}"),
        }
    }

    #[test]
    fn fails_fast_on_incompatible_foreign_generation_instead_of_spawning() {
        let tmp = kernal_api::fs::TemporaryDirectory::new().unwrap();
        let paths = SoldrPaths::with_root(tmp.path().join("root"));
        let pid = write_claim(&paths, "soldr-daemon-gen-a");

        let resolution = resolve_compile_route_with(&paths, "soldr-daemon-gen-b", |service| {
            assert_eq!(service, "soldr-daemon-gen-a");
            Ok(status_with_protocol(PROTOCOL_VERSION + 1, pid))
        });
        match resolution {
            ForeignRouteResolution::IncompatibleForeign { owner, reason } => {
                assert_eq!(owner.generation, "soldr-daemon-gen-a");
                assert!(reason.contains("protocol mismatch"), "{reason}");
            }
            other => panic!("expected IncompatibleForeign, got {other:?}"),
        }
    }

    #[test]
    fn uses_own_route_when_no_foreign_live_owner_exists() {
        let tmp = kernal_api::fs::TemporaryDirectory::new().unwrap();
        let paths = SoldrPaths::with_root(tmp.path().join("root"));
        let resolution = resolve_compile_route_with(&paths, "soldr-daemon-gen-b", |_| {
            panic!("should not probe when no foreign owner exists");
        });
        assert!(matches!(resolution, ForeignRouteResolution::UseOwn));
    }

    #[test]
    fn retries_transient_not_running_until_exiting_foreign_claim_clears() {
        let tmp = kernal_api::fs::TemporaryDirectory::new().unwrap();
        let paths = SoldrPaths::with_root(tmp.path().join("root"));
        write_claim(&paths, "soldr-daemon-gen-a");
        let claim_path = crate::cache_lib::soldr_daemon_dir(&paths)
            .join("generations")
            .join("soldr-daemon-gen-a")
            .join("broker-route-claim.pb");
        let probes = std::cell::Cell::new(0usize);

        let resolution = resolve_compile_route_with_grace(
            &paths,
            "soldr-daemon-gen-b",
            Duration::from_millis(200),
            Duration::from_millis(5),
            |service| {
                assert_eq!(service, "soldr-daemon-gen-a");
                let count = probes.get() + 1;
                probes.set(count);
                if count == 2 {
                    std::fs::remove_file(&claim_path).unwrap();
                }
                Err(client::ClientError::NotRunning)
            },
        );
        assert!(
            matches!(resolution, ForeignRouteResolution::UseOwn),
            "expected UseOwn once exiting foreign claim cleared, got {resolution:?}"
        );
        assert_eq!(probes.get(), 2);
    }

    #[test]
    fn not_running_diagnostic_distinguishes_different_broker_from_stale_claim() {
        use crate::daemon::lifecycle::RootLockStatus;

        let different_broker = describe_unreachable_foreign_owner_with(
            &client::ClientError::NotRunning,
            RootLockStatus::Held,
            true,
            "/tmp/s4/soldr-broker.sock",
        );
        assert!(
            different_broker.contains("different broker instance"),
            "{different_broker}"
        );
        assert!(
            different_broker.contains("root-owner.lock=held"),
            "{different_broker}"
        );
        assert!(
            different_broker.contains("owner_exe_exists=true"),
            "{different_broker}"
        );
        assert!(
            different_broker.contains("caller_broker=/tmp/s4/soldr-broker.sock"),
            "{different_broker}"
        );

        let stale_claim = describe_unreachable_foreign_owner_with(
            &client::ClientError::NotRunning,
            RootLockStatus::Absent,
            false,
            "/tmp/s4/soldr-broker.sock",
        );
        assert!(
            stale_claim.contains("stale or recycled-PID claim"),
            "{stale_claim}"
        );
        assert!(
            stale_claim.contains("root-owner.lock=absent"),
            "{stale_claim}"
        );
        assert!(
            stale_claim.contains("owner_exe_exists=false"),
            "{stale_claim}"
        );
    }

    #[test]
    fn resolves_not_running_with_held_lock_and_diagnostic_fields() {
        let tmp = kernal_api::fs::TemporaryDirectory::new().unwrap();
        let paths = SoldrPaths::with_root(tmp.path().join("root"));
        write_claim(&paths, "soldr-daemon-gen-a");
        let _guard = crate::daemon::lifecycle::RootOwnershipGuard::try_acquire(&paths)
            .expect("io ok")
            .expect("lock acquired");

        let resolution = resolve_compile_route_with_grace(
            &paths,
            "soldr-daemon-gen-b",
            Duration::from_millis(20),
            Duration::from_millis(5),
            |_| Err(client::ClientError::NotRunning),
        );
        match resolution {
            ForeignRouteResolution::IncompatibleForeign { owner, reason } => {
                assert_eq!(owner.generation, "soldr-daemon-gen-a");
                assert!(reason.contains("root-owner.lock=held"), "{reason}");
                assert!(reason.contains("owner_exe_exists=true"), "{reason}");
                assert!(reason.contains("caller_broker="), "{reason}");
                assert!(reason.contains("different broker instance"), "{reason}");
            }
            other => panic!("expected IncompatibleForeign, got {other:?}"),
        }
    }
}
