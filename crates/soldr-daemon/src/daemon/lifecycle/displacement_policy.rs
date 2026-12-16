//! Displacement drain + ephemeral-image policy (soldr#2436 phase 3):
//! the D7 drain budget and the D8 disposable-build-dir guard. Split from
//! `mod.rs` for the #2493 1,000-line production ceiling.

use crate::core::SoldrPaths;
use std::time::Duration;

pub(crate) const SOLDR_DAEMON_DISPLACE_ENV: &str = "SOLDR_DAEMON_DISPLACE";

/// Normal upper bound for an acknowledged graceful shutdown.
pub(crate) fn displacement_enabled() -> bool {
    match soldr_core::core::EnvKey::SoldrDaemonDisplace.var() {
        Ok(v) => {
            let v = v.trim();
            !(v.eq_ignore_ascii_case("off")
                || v == "0"
                || v.eq_ignore_ascii_case("false")
                || v.eq_ignore_ascii_case("no"))
        }
        Err(_) => true,
    }
}

/// True when the running daemon's published claim matches this build's
/// identity. The stable broker route already partitions daemon images by
/// package version and executable digest.
pub(crate) fn current_version_claim_matches(paths: &SoldrPaths) -> bool {
    let service = soldr_core::core::EnvKey::SoldrBrokerService.get_os();
    current_version_claim_matches_service(paths, service.as_deref())
}

pub(crate) fn current_version_claim_matches_service(
    paths: &SoldrPaths,
    service: Option<&std::ffi::OsStr>,
) -> bool {
    let Some(claim) = crate::daemon::backend_handle_adoption::read_broker_route_claim(paths)
        .ok()
        .flatten()
    else {
        return false;
    };
    let Some(service) = service else {
        #[cfg(debug_assertions)]
        if soldr_core::core::EnvKey::SoldrTestDirectDaemonControl
            .get_os()
            .is_some()
        {
            let current = std::env::current_exe()
                .ok()
                .and_then(|path| std::fs::canonicalize(path).ok());
            return current.is_some_and(|path| {
                std::fs::canonicalize(claim.exe_path).is_ok_and(|claim| claim == path)
            });
        }
        return false;
    };
    let expected_route = crate::daemon::service_definition::broker_owned_paths()
        .root
        .join("routes")
        .join(service);
    let expected_route = std::fs::canonicalize(&expected_route).unwrap_or(expected_route);
    std::fs::canonicalize(claim.exe_path).is_ok_and(|path| path.starts_with(expected_route))
}

/// D7 (soldr#2436): total wall-clock budget for an acknowledged
/// displacement drain before the kill fallback engages.
pub const DISPLACEMENT_DRAIN_TIMEOUT_ENV_VAR: &str = "SOLDR_DISPLACEMENT_DRAIN_TIMEOUT_SECS";
const DEFAULT_DISPLACEMENT_DRAIN_TIMEOUT: Duration = Duration::from_secs(120);

pub(crate) fn displacement_drain_timeout() -> Duration {
    soldr_core::core::EnvKey::SoldrDisplacementDrainTimeoutSecs
        .var()
        .ok()
        .and_then(|value| value.trim().parse::<u64>().ok())
        .filter(|seconds| *seconds > 0)
        .map(Duration::from_secs)
        .unwrap_or(DEFAULT_DISPLACEMENT_DRAIN_TIMEOUT)
}

/// D8 (soldr#2436): a soldr binary running from a disposable build
/// directory must never initiate displacement of a live daemon — the
/// pip/uv build-env copies vanish minutes later, and a daemon they
/// displaced-and-replaced would hold the root from a deleted image
/// (the soldr#1987 orphan). Using an existing daemon, or spawning one
/// when none exists, stays allowed.
pub const ALLOW_EPHEMERAL_DISPLACE_ENV_VAR: &str = "SOLDR_ALLOW_EPHEMERAL_DISPLACE";

pub(crate) fn exe_path_is_ephemeral(path: &str) -> bool {
    ["pip-build-env-", "uv-build-env", ".tmp"]
        .iter()
        .any(|marker| path.contains(marker))
}

pub(crate) fn ephemeral_displacement_blocked() -> bool {
    if soldr_core::core::EnvKey::SoldrAllowEphemeralDisplace
        .var()
        .map(|value| crate::core::flag_value(&value))
        .unwrap_or(false)
    {
        return false;
    }
    std::env::current_exe()
        .ok()
        .map(|exe| exe_path_is_ephemeral(&exe.to_string_lossy()))
        .unwrap_or(false)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn ephemeral_markers_match_disposable_build_dirs_only() {
        for path in [
            "/tmp/pip-build-env-a1b2/overlay/bin/soldr",
            r"C:\Users\u\AppData\Local\Temp\pip-build-env-xyz\Scripts\soldr.exe",
            "/home/u/.cache/uv/builds/uv-build-env-9f/bin/soldr",
            "/private/var/folders/x/T/build.tmp/soldr",
        ] {
            assert!(exe_path_is_ephemeral(path), "{path}");
        }
        for path in [
            "/usr/local/bin/soldr",
            r"C:\Users\u\.soldr\v0.9.1\shims\soldr.exe",
            "/home/u/dev/soldr/target/release/soldr",
        ] {
            assert!(!exe_path_is_ephemeral(path), "{path}");
        }
    }

    #[test]
    fn drain_budget_default_is_two_minutes() {
        assert_eq!(DEFAULT_DISPLACEMENT_DRAIN_TIMEOUT, Duration::from_secs(120));
    }
}
