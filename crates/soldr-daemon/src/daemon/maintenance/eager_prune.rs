//! Build-safe, per-target-locked eager keep-latest pruning of idle Cargo
//! `target/` directories (soldr#3809, soldr#4489 Spec §1).
//!
//! Runs on a 15-minute throttle marker under `<maintenance_dir>/last-eager-prune-v1`,
//! both on normal passes (after the host-wide maintenance lease is released)
//! and on `build_active`-deferred passes. Never acquires `root-maintenance.lock`:
//! each target takes its own non-blocking per-target try-lock
//! ([`crate::cache_lib::target_lease::try_lock_target_for_gc`]) and skips
//! immediately if a build holds or starts waiting on that target.

use std::fs;
use std::io::Write as _;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use crate::cache_lib::log_rotate::open_append_rotated;
use crate::cache_lib::path_safety::is_link_or_reparse;
use crate::cache_lib::prune_target::{
    collect_profile_roots, prune_target_with_lease, PruneTargetOptions,
};
use crate::cache_lib::state_store::{DbPath, TargetsDomain};
use crate::cache_lib::target_lease::{try_lock_target_for_gc, TargetGcLockOutcome};
use crate::cache_lib::target_registry::TargetRegistry;
use crate::core::SoldrPaths;
use kernal_api::log::tracing;

use super::{atomic_write, maintenance_dir, unix_millis, ComponentOutcome};

/// Minimum cadence between automatic daemon eager-prune passes (15 minutes).
pub(super) const EAGER_PRUNE_INTERVAL: Duration = Duration::from_secs(15 * 60);

/// Per-pass wall-clock budget so a single daemon tick stays bounded.
const EAGER_PRUNE_PASS_BUDGET: Duration = Duration::from_secs(30);

const EAGER_PRUNE_MARKER: &str = "last-eager-prune-v1";
const AUTO_GC_LOG_MAX_BYTES: u64 = 10 * 1024 * 1024;

pub(super) fn marker_path(paths: &SoldrPaths) -> PathBuf {
    maintenance_dir(paths).join(EAGER_PRUNE_MARKER)
}

pub(super) fn read_last_eager_prune(paths: &SoldrPaths) -> Option<SystemTime> {
    let value = fs::read_to_string(marker_path(paths)).ok()?;
    let millis = value.trim().parse::<u64>().ok()?;
    Some(UNIX_EPOCH + Duration::from_millis(millis))
}

pub(super) fn record_last_eager_prune(paths: &SoldrPaths, now: SystemTime) -> std::io::Result<()> {
    let path = marker_path(paths);
    if let Some(dir) = path.parent() {
        fs::create_dir_all(dir)?;
    }
    atomic_write(&path, format!("{}\n", unix_millis(now)).as_bytes())
}

pub(super) fn is_due(paths: &SoldrPaths, now: SystemTime) -> bool {
    read_last_eager_prune(paths).is_none_or(|last| {
        now.duration_since(last).unwrap_or(EAGER_PRUNE_INTERVAL) >= EAGER_PRUNE_INTERVAL
    })
}

/// Run eager keep-latest pruning over registered idle `target/` directories
/// when overdue or forced. Never holds `root-maintenance.lock`.
pub(super) fn run_if_due(
    paths: &SoldrPaths,
    db_path: &DbPath<TargetsDomain>,
    now: SystemTime,
    force: bool,
    should_stop: &dyn Fn() -> bool,
) -> ComponentOutcome {
    run_with_budget(
        paths,
        db_path,
        now,
        force,
        EAGER_PRUNE_PASS_BUDGET,
        should_stop,
    )
}

pub(super) fn run_with_budget(
    paths: &SoldrPaths,
    db_path: &DbPath<TargetsDomain>,
    now: SystemTime,
    force: bool,
    pass_budget: Duration,
    should_stop: &dyn Fn() -> bool,
) -> ComponentOutcome {
    if should_stop() || (!force && !is_due(paths, now)) {
        return ComponentOutcome::default();
    }

    let config = match paths.load_config() {
        Ok(cfg) => cfg,
        Err(error) => {
            return ComponentOutcome {
                error: Some(format!("invalid_config: {error}")),
                ..ComponentOutcome::default()
            };
        }
    };
    if !config.prune.enabled {
        return ComponentOutcome::default();
    }

    // Snapshot registered targets and release the SQLite handle before doing
    // any filesystem work (soldr#2224).
    let rows = if db_path.exists() {
        match TargetRegistry::open(db_path.as_path()).and_then(|registry| registry.list()) {
            Ok(rows) => rows,
            Err(error) => {
                return ComponentOutcome {
                    error: Some(format!("target_registry_list: {error}")),
                    ..ComponentOutcome::default()
                };
            }
        }
    } else {
        Vec::new()
    };

    let now_unix = now
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs() as i64)
        .unwrap_or(0);
    let idle_secs = config.prune.idle_secs;
    let deadline = Instant::now() + pass_budget;
    let mut outcome = ComponentOutcome::default();
    let mut failed_targets = 0u64;

    for row in rows {
        if should_stop() {
            return outcome;
        }
        if Instant::now() >= deadline {
            log_target_event(
                paths,
                now_unix,
                &row.path,
                "skipped:time_budget",
                0,
                now_unix.saturating_sub(row.last_used),
            );
            break;
        }
        prune_one_target(
            paths,
            &row.path,
            row.last_used,
            now_unix,
            idle_secs,
            deadline,
            should_stop,
            &mut outcome,
            &mut failed_targets,
        );
    }

    if failed_targets > 0 {
        outcome.error = Some(format!("{failed_targets} eager prune target error(s)"));
    }
    if !should_stop() {
        if let Err(error) = record_last_eager_prune(paths, now) {
            tracing::warn!(%error, "could not record eager prune timestamp");
            if outcome.error.is_none() {
                outcome.error = Some(format!("record_eager_prune_marker: {error}"));
            }
        }
    }
    outcome
}

fn check_real_target_dir(target_dir: &Path) -> Result<(), &'static str> {
    match fs::symlink_metadata(target_dir) {
        Ok(meta) if meta.is_dir() && !is_link_or_reparse(&meta) => Ok(()),
        Ok(_) => Err("skipped:not_real_dir"),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Err("skipped:missing"),
        Err(_) => Err("skipped:stat_failed"),
    }
}

#[expect(
    clippy::too_many_arguments,
    reason = "internal per-target helper split from run_with_budget"
)]
fn prune_one_target(
    paths: &SoldrPaths,
    target_dir: &Path,
    registry_last_used: i64,
    now_unix: i64,
    idle_secs: u64,
    deadline: Instant,
    should_stop: &dyn Fn() -> bool,
    outcome: &mut ComponentOutcome,
    failed_targets: &mut u64,
) {
    if let Err(skip_reason) = check_real_target_dir(target_dir) {
        log_target_event(
            paths,
            now_unix,
            target_dir,
            skip_reason,
            0,
            now_unix.saturating_sub(registry_last_used),
        );
        return;
    }

    let last_build = effective_last_build_unix(target_dir, registry_last_used, now_unix, idle_secs);
    let idle_age_secs = now_unix.saturating_sub(last_build);
    if idle_age_secs < idle_secs as i64 {
        log_target_event(
            paths,
            now_unix,
            target_dir,
            "skipped:idle_below_threshold",
            0,
            idle_age_secs,
        );
        return;
    }

    let gc_lease = match try_lock_target_for_gc(paths, target_dir) {
        Ok(TargetGcLockOutcome::Acquired(lease)) => lease,
        Ok(TargetGcLockOutcome::Busy(reason)) => {
            log_target_event(
                paths,
                now_unix,
                target_dir,
                &format!("skipped:{}", reason.as_code()),
                0,
                idle_age_secs,
            );
            return;
        }
        Err(error) => {
            tracing::warn!(
                target = %target_dir.display(),
                %error,
                "eager target prune lock probe failed"
            );
            log_target_event(
                paths,
                now_unix,
                target_dir,
                "skipped:lock_probe_failed",
                0,
                idle_age_secs,
            );
            return;
        }
    };

    let opts = PruneTargetOptions {
        target_dir: target_dir.to_path_buf(),
        dry_run: false,
        keep_latest: true,
    };
    match prune_target_with_lease(&opts, &gc_lease, &|| {
        should_stop() || Instant::now() >= deadline
    }) {
        Ok(report) => {
            outcome.items_removed = outcome.items_removed.saturating_add(report.deleted as u64);
            outcome.bytes_reclaimed = outcome
                .bytes_reclaimed
                .saturating_add(report.reclaimed_bytes);
            let action = if report.aborted {
                "pruned_aborted"
            } else {
                "pruned"
            };
            log_target_event(
                paths,
                now_unix,
                target_dir,
                action,
                report.reclaimed_bytes,
                idle_age_secs,
            );
        }
        Err(error) => {
            *failed_targets += 1;
            tracing::warn!(
                target = %target_dir.display(),
                %error,
                "eager target prune failed"
            );
            log_target_event(
                paths,
                now_unix,
                target_dir,
                "skipped:prune_error",
                0,
                idle_age_secs,
            );
        }
    }
    drop(gc_lease);
}

/// Effective last-build timestamp (unix seconds) for `target_dir`: the maximum
/// of the registry `last_used` record and recent `.cargo-lock` /
/// `.fingerprint/*/invoked.timestamp` file mtimes. Short-circuits as soon as
/// any signal proves the target is newer than `now_unix - idle_secs`.
pub(super) fn effective_last_build_unix(
    target_dir: &Path,
    registry_last_used: i64,
    now_unix: i64,
    idle_secs: u64,
) -> i64 {
    let cutoff = now_unix.saturating_sub(idle_secs as i64);
    let mut newest = registry_last_used;
    if newest > cutoff {
        return newest;
    }

    for kind in crate::cache_lib::cargo_lock::CargoLockKind::ALL {
        if let Some(ts) = file_mtime_unix(&target_dir.join(kind.file_name())) {
            newest = newest.max(ts);
            if newest > cutoff {
                return newest;
            }
        }
    }

    for profile_root in collect_profile_roots(target_dir) {
        for kind in crate::cache_lib::cargo_lock::CargoLockKind::ALL {
            if let Some(ts) = file_mtime_unix(&profile_root.join(kind.file_name())) {
                newest = newest.max(ts);
                if newest > cutoff {
                    return newest;
                }
            }
        }
        let fp_dir = profile_root.join(".fingerprint");
        let Ok(entries) = fs::read_dir(&fp_dir) else {
            continue;
        };
        for entry in entries.flatten() {
            let entry_path = entry.path();
            if let Ok(meta) = fs::symlink_metadata(&entry_path) {
                if is_link_or_reparse(&meta) || !meta.is_dir() {
                    continue;
                }
            } else {
                continue;
            }
            if let Some(ts) = file_mtime_unix(&entry_path.join("invoked.timestamp")) {
                newest = newest.max(ts);
                if newest > cutoff {
                    return newest;
                }
            }
        }
    }
    newest
}

fn file_mtime_unix(path: &Path) -> Option<i64> {
    let meta = fs::symlink_metadata(path).ok()?;
    if is_link_or_reparse(&meta) || !meta.is_file() {
        return None;
    }
    let modified = meta.modified().ok()?;
    let secs = modified.duration_since(UNIX_EPOCH).ok()?.as_secs() as i64;
    Some(secs)
}

fn log_target_event(
    paths: &SoldrPaths,
    now_unix: i64,
    target_dir: &Path,
    action: &str,
    bytes: u64,
    idle_age_secs: i64,
) {
    tracing::info!(
        event = "eager_prune",
        target = %target_dir.display(),
        action,
        bytes,
        idle_age_secs,
        "eager target prune"
    );
    let log_path = crate::cache_lib::auto_gc_log_path(paths);
    if let Ok(mut file) = open_append_rotated(&log_path, AUTO_GC_LOG_MAX_BYTES) {
        let _ = writeln!(
            file,
            "{now_unix} eager-prune target={} action={action} bytes={bytes} idle_age_secs={idle_age_secs}",
            target_dir.display()
        );
    }
}

#[cfg(test)]
#[path = "eager_prune_tests.rs"]
mod tests;
