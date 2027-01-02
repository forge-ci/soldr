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
    /// Its route admits only the owner's package version, so every Hello on
    /// it must send `wanted_version` (soldr#5210).
    AdoptForeign {
        owner: GenerationOwner,
        #[expect(
            clippy::allow_attributes,
            reason = "read in Debug diagnostics and cfg(test) assertions"
        )]
        #[allow(
            dead_code,
            reason = "carries foreign daemon StatusInfo for diagnostics and tests"
        )]
        info: Box<StatusInfo>,
        wanted_version: String,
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
    resolve_compile_route_with(
        paths,
        own_service,
        |service| {
            let sock = client::default_sock_path(paths);
            with_service_override(service, || client::status(&sock))
        },
        route_admitted_version,
    )
}

/// The package version `service`'s registered route admits, read from its
/// `.servicedef.v2`. Fallback for an owner that predates
/// [`StatusInfo::package_version`] (soldr#5210).
fn route_admitted_version(service: &str) -> Option<String> {
    crate::daemon::service_definition::route_admitted_version(
        &running_process::broker::protocol_v2::service_definition_dir_v2(),
        service,
    )
}

/// The owner's package version: what it reports, else what its route admits.
fn owner_package_version(
    info: &StatusInfo,
    service: &str,
    route_version: impl Fn(&str) -> Option<String>,
) -> Option<String> {
    info.package_version
        .clone()
        .filter(|version| !version.is_empty())
        .or_else(|| route_version(service))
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
    route_version: impl Fn(&str) -> Option<String>,
) -> ForeignRouteResolution {
    resolve_compile_route_with_grace(
        paths,
        own_service,
        FOREIGN_NOT_RUNNING_GRACE,
        FOREIGN_NOT_RUNNING_POLL,
        probe_status,
        route_version,
    )
}

fn resolve_compile_route_with_grace(
    paths: &SoldrPaths,
    own_service: &str,
    not_running_grace: Duration,
    poll_interval: Duration,
    probe_status: impl Fn(&str) -> Result<StatusInfo, client::ClientError>,
    route_version: impl Fn(&str) -> Option<String>,
) -> ForeignRouteResolution {
    let deadline = Instant::now() + not_running_grace;
    loop {
        let Some(owner) = active_foreign_generation_owner(paths, Some(own_service)) else {
            return ForeignRouteResolution::UseOwn;
        };
        // If our own generation also has a live claim on this root, prefer our own.
        if crate::daemon::other_generations::live_generation_owners(paths)
            .iter()
            .any(|entry| entry.service_name() == Some(own_service))
        {
            return ForeignRouteResolution::UseOwn;
        }
        match probe_status(owner.generation()) {
            Ok(info) => {
                let owner_version =
                    owner_package_version(&info, owner.generation(), &route_version);
                let own_version = crate::broker_route_version::own_version();
                if info.version != PROTOCOL_VERSION {
                    return ForeignRouteResolution::IncompatibleForeign {
                        owner,
                        reason: format!(
                            "protocol mismatch: the root owner is soldr {} (daemon protocol {}), \
                             this is soldr {own_version} (protocol {PROTOCOL_VERSION})",
                            owner_version.as_deref().unwrap_or("of an unknown version"),
                            info.version,
                        ),
                    };
                }
                let Some(wanted_version) = owner_version else {
                    return ForeignRouteResolution::IncompatibleForeign {
                        owner,
                        reason: format!(
                            "the root owner speaks protocol {PROTOCOL_VERSION} like this soldr \
                             {own_version}, but its package version is unknown (it reports none \
                             and its route has no readable service definition), so its route \
                             cannot be asked for"
                        ),
                    };
                };
                return ForeignRouteResolution::AdoptForeign {
                    owner,
                    info: Box::new(info),
                    wanted_version,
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
    let exe_exists = owner.exe.as_path().exists();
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
         Run `soldr daemon status` to inspect it, `soldr daemon stop` when it is idle to \
         stop it cleanly (it drains in-flight compiles first) so this soldr can own the root, \
         or set SOLDR_CACHE_DIR=<scratch dir> for an isolated root (soldr#4757, soldr#5210).",
        paths.root.display(),
        owner.generation(),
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
        ForeignRouteResolution::AdoptForeign {
            owner,
            wanted_version,
            ..
        } => {
            crate::broker_route_version::remember_adopted_route(
                owner.generation(),
                &wanted_version,
            );
            Ok(owner.generation().to_owned())
        }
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
    let own = crate::daemon::backend_handle_adoption::broker_service_name().ok();
    let Some(owner) = active_foreign_generation_owner(paths, own.as_deref()) else {
        return Ok(false);
    };
    match with_service_override(owner.generation(), || client::status(sock)) {
        Ok(mut info) => {
            // soldr#5210: report the owner's version, never this CLI's.
            info.package_version =
                owner_package_version(&info, owner.generation(), route_admitted_version);
            if json {
                println!(
                    "{}",
                    serde_json::json!({
                        "running": true,
                        "foreign_generation": true,
                        "route": owner.generation(),
                        "image": owner.exe.as_path(),
                        "pid": info.pid,
                        "generation": info.generation,
                        "uptime_secs": info.uptime_secs,
                        "protocol_version": info.version,
                        "pkg_version": info.package_version,
                        "root": paths.root,
                    })
                );
            } else {
                crate::daemon_status_render::render(&info, paths, false);
                println!(
                    "  owner note: foreign generation route {} (image {}) owns {}",
                    owner.generation(),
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
                        "route": owner.generation(),
                        "pid": owner.pid.get(),
                        "image": owner.exe.as_path(),
                        "root": paths.root,
                    })
                );
            } else {
                println!(
                    "soldr-daemon: active foreign generation {} (pid={}, image={}) owns {} \
                     (control RPC unreachable; run `soldr daemon stop` to stop it)",
                    owner.generation(),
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
    let own = crate::daemon::backend_handle_adoption::broker_service_name().ok();
    let Some(owner) = active_foreign_generation_owner(paths, own.as_deref()) else {
        return Ok(false);
    };
    match with_service_override(owner.generation(), || client::shutdown(sock)) {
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
                    owner.generation(),
                    responder.pid
                );
                Ok(true)
            } else {
                Err(SoldrError::Other(format!(
                    "foreign daemon generation {} (pid {}) acknowledged shutdown but is still \
                     exiting after {}s; it was not force-killed",
                    owner.generation(),
                    responder.pid,
                    crate::daemon::lifecycle::GRACEFUL_SHUTDOWN_WAIT_TIMEOUT.as_secs(),
                )))
            }
        }
        Err(err) => Err(SoldrError::Other(format!(
            "foreign daemon generation {} (pid {}, image {}) owns {} and could not be stopped \
             via control RPC ({err:?}); run `soldr broker remove` only if stopping all shared-broker daemons is acceptable",
            owner.generation(),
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

    fn no_servicedef(_service: &str) -> Option<String> {
        None
    }

    fn status_with_package(version: u32, pid: u32, package: Option<&str>) -> StatusInfo {
        StatusInfo {
            package_version: package.map(str::to_string),
            ..status_with_protocol(version, pid)
        }
    }

    fn adopted_version(resolution: ForeignRouteResolution) -> String {
        match resolution {
            ForeignRouteResolution::AdoptForeign {
                owner,
                wanted_version,
                ..
            } => {
                assert_eq!(owner.generation(), "soldr-daemon-gen-a");
                wanted_version
            }
            other @ (ForeignRouteResolution::UseOwn
            | ForeignRouteResolution::IncompatibleForeign { .. }) => {
                panic!("expected AdoptForeign, got {other:?}")
            }
        }
    }

    /// soldr#5210: a 0.9.69-style client on a root a 0.9.68-style daemon
    /// owns, same protocol, asks the owner's route for the owner's version
    /// (the only one its servicedef admits), not its own.
    #[test]
    fn adopting_an_older_package_owner_wants_the_owner_version() {
        let tmp = kernal_api::fs::TemporaryDirectory::new().unwrap();
        let paths = SoldrPaths::with_root(tmp.path().join("root"));
        let pid = write_claim(&paths, "soldr-daemon-gen-a");
        let resolution = resolve_compile_route_with(
            &paths,
            "soldr-daemon-gen-b",
            |_| {
                Ok(status_with_package(
                    PROTOCOL_VERSION,
                    pid,
                    Some("0.0.1-older-5210"),
                ))
            },
            no_servicedef,
        );
        assert_eq!(adopted_version(resolution), "0.0.1-older-5210");
    }

    /// soldr#5210, the other direction: an older client on a root a newer
    /// owner holds, same protocol.
    #[test]
    fn adopting_a_newer_package_owner_wants_the_owner_version() {
        let tmp = kernal_api::fs::TemporaryDirectory::new().unwrap();
        let paths = SoldrPaths::with_root(tmp.path().join("root"));
        let pid = write_claim(&paths, "soldr-daemon-gen-a");
        let resolution = resolve_compile_route_with(
            &paths,
            "soldr-daemon-gen-b",
            |_| Ok(status_with_package(PROTOCOL_VERSION, pid, Some("99.0.0"))),
            no_servicedef,
        );
        assert_eq!(adopted_version(resolution), "99.0.0");
    }

    /// An owner that predates `StatusInfo::package_version` (0.9.68 and 0.9.69
    /// as released) is still adoptable: its route's servicedef names the
    /// version it admits.
    #[test]
    fn owner_predating_package_version_is_adopted_by_its_servicedef_version() {
        let tmp = kernal_api::fs::TemporaryDirectory::new().unwrap();
        let paths = SoldrPaths::with_root(tmp.path().join("root"));
        let pid = write_claim(&paths, "soldr-daemon-gen-a");
        let resolution = resolve_compile_route_with(
            &paths,
            "soldr-daemon-gen-b",
            |_| Ok(status_with_package(PROTOCOL_VERSION, pid, None)),
            |service| {
                assert_eq!(service, "soldr-daemon-gen-a");
                Some("0.9.68+patch.afb40697c387".to_string())
            },
        );
        assert_eq!(adopted_version(resolution), "0.9.68+patch.afb40697c387");
    }

    /// Without any way to learn the owner's version there is nothing to ask
    /// its route for: fail fast before any Hello, naming this soldr.
    #[test]
    fn owner_of_unknown_package_version_fails_fast() {
        let tmp = kernal_api::fs::TemporaryDirectory::new().unwrap();
        let paths = SoldrPaths::with_root(tmp.path().join("root"));
        let pid = write_claim(&paths, "soldr-daemon-gen-a");
        let resolution = resolve_compile_route_with(
            &paths,
            "soldr-daemon-gen-b",
            |_| Ok(status_with_package(PROTOCOL_VERSION, pid, None)),
            no_servicedef,
        );
        match resolution {
            ForeignRouteResolution::IncompatibleForeign { reason, .. } => {
                assert!(reason.contains("package version is unknown"), "{reason}");
                assert!(
                    reason.contains(crate::broker_route_version::own_version()),
                    "{reason}"
                );
            }
            other @ (ForeignRouteResolution::UseOwn
            | ForeignRouteResolution::AdoptForeign { .. }) => {
                panic!("expected IncompatibleForeign, got {other:?}")
            }
        }
    }

    /// Incompatible protocols still fail fast, and the message names both
    /// package versions and the remedy (soldr#5210 option B).
    #[test]
    fn protocol_mismatch_names_both_versions_and_the_remedy() {
        let tmp = kernal_api::fs::TemporaryDirectory::new().unwrap();
        let paths = SoldrPaths::with_root(tmp.path().join("root"));
        let pid = write_claim(&paths, "soldr-daemon-gen-a");
        let resolution = resolve_compile_route_with(
            &paths,
            "soldr-daemon-gen-b",
            |_| {
                Ok(status_with_package(
                    PROTOCOL_VERSION + 1,
                    pid,
                    Some("0.0.1-older-5210"),
                ))
            },
            no_servicedef,
        );
        let ForeignRouteResolution::IncompatibleForeign { owner, reason } = resolution else {
            panic!("expected IncompatibleForeign, got {resolution:?}");
        };
        let message = incompatible_foreign_owner_message(&paths, &owner, &reason);
        for needle in [
            "0.0.1-older-5210",
            crate::broker_route_version::own_version(),
            "soldr daemon stop",
            "SOLDR_CACHE_DIR",
        ] {
            assert!(message.contains(needle), "missing {needle:?} in {message}");
        }
    }

    fn status_with_protocol(version: u32, pid: u32) -> StatusInfo {
        StatusInfo {
            version,
            pid,
            generation: 1,
            uptime_secs: 5,
            request_count: 1,
            cook_stats: None,
            compile_backend: crate::daemon::protocol::CompileBackend::Embedded,
            compile_jobs: 4,
            compile_jobs_source: "test".into(),
            in_flight_compiles: Some(0),
            maintenance_active: Some(false),
            admission: None,
            package_version: Some(crate::broker_route_version::own_version().to_string()),
            active_resident_leases: Some(0),
            has_active_build_lease: Some(false),
            handles: None,
        }
    }

    #[test]
    fn adopts_protocol_compatible_foreign_generation_without_spawning() {
        let tmp = kernal_api::fs::TemporaryDirectory::new().unwrap();
        let paths = SoldrPaths::with_root(tmp.path().join("root"));
        let pid = write_claim(&paths, "soldr-daemon-gen-a");

        let resolution = resolve_compile_route_with(
            &paths,
            "soldr-daemon-gen-b",
            |service| {
                assert_eq!(service, "soldr-daemon-gen-a");
                Ok(status_with_protocol(PROTOCOL_VERSION, pid))
            },
            no_servicedef,
        );
        match resolution {
            ForeignRouteResolution::AdoptForeign { owner, .. } => {
                assert_eq!(owner.generation(), "soldr-daemon-gen-a");
                assert_eq!(owner.pid.get(), pid);
            }
            other @ (ForeignRouteResolution::UseOwn
            | ForeignRouteResolution::IncompatibleForeign { .. }) => {
                panic!("expected AdoptForeign, got {other:?}")
            }
        }
    }

    #[test]
    fn fails_fast_on_incompatible_foreign_generation_instead_of_spawning() {
        let tmp = kernal_api::fs::TemporaryDirectory::new().unwrap();
        let paths = SoldrPaths::with_root(tmp.path().join("root"));
        let pid = write_claim(&paths, "soldr-daemon-gen-a");

        let resolution = resolve_compile_route_with(
            &paths,
            "soldr-daemon-gen-b",
            |service| {
                assert_eq!(service, "soldr-daemon-gen-a");
                Ok(status_with_protocol(PROTOCOL_VERSION + 1, pid))
            },
            no_servicedef,
        );
        match resolution {
            ForeignRouteResolution::IncompatibleForeign { owner, reason } => {
                assert_eq!(owner.generation(), "soldr-daemon-gen-a");
                assert!(reason.contains("protocol mismatch"), "{reason}");
            }
            other @ (ForeignRouteResolution::UseOwn
            | ForeignRouteResolution::AdoptForeign { .. }) => {
                panic!("expected IncompatibleForeign, got {other:?}")
            }
        }
    }

    #[test]
    fn uses_own_route_when_no_foreign_live_owner_exists() {
        let tmp = kernal_api::fs::TemporaryDirectory::new().unwrap();
        let paths = SoldrPaths::with_root(tmp.path().join("root"));
        let resolution = resolve_compile_route_with(
            &paths,
            "soldr-daemon-gen-b",
            |_| {
                panic!("should not probe when no foreign owner exists");
            },
            no_servicedef,
        );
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
            no_servicedef,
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
            |_| None,
        );
        match resolution {
            ForeignRouteResolution::IncompatibleForeign { owner, reason } => {
                assert_eq!(owner.generation(), "soldr-daemon-gen-a");
                assert!(reason.contains("root-owner.lock=held"), "{reason}");
                assert!(reason.contains("owner_exe_exists=true"), "{reason}");
                assert!(reason.contains("caller_broker="), "{reason}");
                assert!(reason.contains("different broker instance"), "{reason}");
            }
            other @ (ForeignRouteResolution::UseOwn
            | ForeignRouteResolution::AdoptForeign { .. }) => {
                panic!("expected IncompatibleForeign, got {other:?}")
            }
        }
    }
}
