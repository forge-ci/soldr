//! Maintenance status and schedule-marker persistence helpers.

use std::path::{Path, PathBuf};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use crate::core::SoldrPaths;

use super::{read_status, status_path, MaintenanceStatus, FULL_ATTEMPT_MARKER, FULL_MARKER};

pub(super) fn maintenance_dir(paths: &SoldrPaths) -> PathBuf {
    paths.cache.join("soldr-daemon").join("maintenance")
}

/// Full-pass schedule directory for the store this daemon maintains.
///
/// soldr#3251: each daemon maintains only its own zccache version's store, so
/// the schedule is keyed by that version. A single root-wide marker let a daemon
/// of an old version, maintaining a 1 GiB store, reset the 24-hour clock for a
/// newer version's 216 GiB store that no full pass had touched in days.
pub(super) fn store_marker_dir(paths: &SoldrPaths) -> PathBuf {
    maintenance_dir(paths).join(zccache::core::config::versioned_subdir())
}

pub(super) fn full_marker_path(paths: &SoldrPaths) -> PathBuf {
    store_marker_dir(paths).join(FULL_MARKER)
}

pub(super) fn full_attempt_marker_path(paths: &SoldrPaths) -> PathBuf {
    store_marker_dir(paths).join(FULL_ATTEMPT_MARKER)
}

pub(super) fn read_last_full(paths: &SoldrPaths) -> Option<SystemTime> {
    let value = std::fs::read_to_string(full_marker_path(paths)).ok()?;
    let millis = value.trim().parse::<u64>().ok()?;
    Some(UNIX_EPOCH + Duration::from_millis(millis))
}

pub(super) fn read_last_full_attempt(paths: &SoldrPaths) -> Option<SystemTime> {
    let value = std::fs::read_to_string(full_attempt_marker_path(paths)).ok()?;
    let millis = value.trim().parse::<u64>().ok()?;
    Some(UNIX_EPOCH + Duration::from_millis(millis))
}

pub(super) fn record_last_full(paths: &SoldrPaths, now: SystemTime) -> std::io::Result<()> {
    let dir = store_marker_dir(paths);
    std::fs::create_dir_all(&dir)?;
    atomic_write(
        &full_marker_path(paths),
        format!("{}\n", unix_millis(now)).as_bytes(),
    )
}

pub(super) fn record_last_full_attempt(paths: &SoldrPaths, now: SystemTime) -> std::io::Result<()> {
    let dir = store_marker_dir(paths);
    std::fs::create_dir_all(&dir)?;
    atomic_write(
        &full_attempt_marker_path(paths),
        format!("{}\n", unix_millis(now)).as_bytes(),
    )
}

/// Write `status`, first carrying the last measured zccache usage forward
/// when this pass did not reach the store (soldr#3077).
///
/// A pass deferred by an active build writes a status with no zccache report.
/// Replacing the file with that erased the only record of how large the
/// artifact store is, so on a host that is usually building `soldr status`
/// showed no store size at all while `.staged-v2` held tens of GiB.
pub(super) fn persist_status(
    paths: &SoldrPaths,
    mut status: MaintenanceStatus,
) -> std::io::Result<MaintenanceStatus> {
    carry_forward_zccache_measurement(read_status(paths).as_ref(), &mut status);
    write_status(paths, &status)?;
    Ok(status)
}

/// Keep the previous pass's zccache report when this one has neither a fresh
/// report nor an error. A fresh report always wins, and a failed measurement
/// is reported as failed rather than hidden behind a stale number.
pub(super) fn carry_forward_zccache_measurement(
    previous: Option<&MaintenanceStatus>,
    status: &mut MaintenanceStatus,
) {
    if status.zccache.is_some() || status.zccache_error.is_some() {
        return;
    }
    let Some(previous) = previous else {
        return;
    };
    let Some(report) = previous.zccache.clone() else {
        return;
    };
    status.zccache = Some(report);
    // A status file written before the measured-at field existed still names
    // the pass that produced its report.
    status.zccache_measured_at_ms = previous
        .zccache_measured_at_ms
        .or(previous.successful_at_ms)
        .or(Some(previous.attempted_at_ms));
}

pub(super) fn write_status(paths: &SoldrPaths, status: &MaintenanceStatus) -> std::io::Result<()> {
    let body = serde_json::to_vec_pretty(status).map_err(std::io::Error::other)?;
    let path = status_path(paths);
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent)?;
    }
    atomic_write(&path, &body)
}

pub(super) fn atomic_write(path: &Path, body: &[u8]) -> std::io::Result<()> {
    let temp = path.with_extension(format!("{}.tmp", std::process::id()));
    std::fs::write(&temp, body)?;
    if let Err(error) = std::fs::rename(&temp, path) {
        if path.exists() {
            std::fs::remove_file(path)?;
            std::fs::rename(&temp, path)?;
        } else {
            return Err(error);
        }
    }
    Ok(())
}

pub(super) fn filesystem_space(path: &Path) -> (Option<u64>, Option<u64>) {
    let probe = path
        .ancestors()
        .find(|candidate| candidate.exists())
        .unwrap_or(path);
    (
        kernal_api::platform::resources::total_space(probe).ok(),
        kernal_api::platform::resources::available_space(probe).ok(),
    )
}

pub(super) fn unix_millis(now: SystemTime) -> i64 {
    now.duration_since(UNIX_EPOCH)
        .map(|duration| duration.as_millis() as i64)
        .unwrap_or(0)
}

impl MaintenanceStatus {
    /// Return every failing maintenance component as `(component_name, error_message)`
    /// in deterministic order so diagnostics never hide behind an unattributed summary
    /// (soldr#5671).
    pub fn failed_components(&self) -> Vec<(&'static str, &str)> {
        let mut failures = Vec::new();
        if let Some(error) = self.zccache_error.as_deref() {
            failures.push(("zccache", error));
        }
        for (name, outcome) in [
            ("cook", &self.cook),
            ("history", &self.history),
            ("pep517_targets", &self.pep517_targets),
            ("pep517_wheels", &self.pep517_wheels),
            ("trash", &self.trash),
            ("workspace_targets", &self.workspace_targets),
            ("daemon_events", &self.daemon_events),
            ("verdicts", &self.verdicts),
            ("legacy_zccache", &self.legacy_zccache),
            ("toolchain_store", &self.toolchain_store),
            ("dylint_libraries", &self.dylint_libraries),
            ("cargo_targets", &self.cargo_targets),
            ("retired_versions", &self.retired_versions),
            ("eager_prune", &self.eager_prune),
        ] {
            if let Some(error) = outcome.error.as_deref() {
                failures.push((name, error));
            }
        }
        failures
    }

    /// Format failing components as `"<name>: <error>; ..."`, or `None` if all succeeded.
    pub fn format_failed_components(&self) -> Option<String> {
        let failures = self.failed_components();
        if failures.is_empty() {
            return None;
        }
        Some(
            failures
                .into_iter()
                .map(|(name, error)| format!("{name}: {error}"))
                .collect::<Vec<_>>()
                .join("; "),
        )
    }
}
