//! The daemon's `target/` eviction, kept apart from the pass that schedules it.

use super::*;
use crate::cache_lib::target_lease::BuildsInRoot;

/// The daemon's periodic `target/` eviction pass.
///
/// Snapshot-and-release, scan/delete, then bounded bookkeeping (#2224).
/// SQLite connections no longer own redb's exclusive whole-file lock.
/// Keeping the filesystem phase outside database work still prevents an
/// unbounded scan or deletion from extending a write transaction; an open
/// connection by itself does not exclude other readers or writers.
pub(super) fn sweep_workspace_targets(
    paths: &SoldrPaths,
    config: &crate::core::SoldrConfig,
    kind: MaintenanceKind,
    held: Option<&MaintenanceLease>,
    give_way: &dyn Fn() -> bool,
) -> ComponentOutcome {
    let db_path = crate::cache_lib::targets_db_path(paths);
    let options = GcOptions {
        older_than_seconds: if kind == MaintenanceKind::Full {
            FULL_STALE_AGE.as_secs()
        } else {
            PRESSURE_STALE_AGE.as_secs()
        }
        .max(config.auto_gc.min_age_secs),
        larger_than_bytes: 0,
        dev_roots: configured_gc_roots(config),
        dry_run: false,
    };
    // Phase 1 — open, snapshot the rows, drop the handle before returning.
    let report = match gc::scan_released(&db_path, &options) {
        Ok(report) => report,
        Err(error) => {
            return ComponentOutcome {
                error: Some(error.to_string()),
                ..ComponentOutcome::default()
            };
        }
    };
    // Phase 2 — sizing and recursive deletion, with no database handle
    // held. The long, unbounded part of the sweep lives entirely here.
    fs_phase_barrier();
    let outcomes: Vec<_> = report
        .candidates
        .into_iter()
        .take_while(|_| !give_way() && !crate::cache_lib::build_active::any_waiting(paths))
        .map(|candidate| {
            let builds = held.map_or(BuildsInRoot::AnyKeeps, BuildsInRoot::Held);
            gc::delete_candidate_dir(paths, candidate, builds)
        })
        .collect();
    // Phase 3 — bounded reopen: every directory is already gone, so this
    // is one write txn per deleted row and nothing else.
    let registry = match TargetRegistry::open(&db_path) {
        Ok(registry) => registry,
        Err(error) => {
            return ComponentOutcome {
                error: Some(error.to_string()),
                ..ComponentOutcome::default()
            };
        }
    };
    let applied = gc::apply_purge_outcomes(&registry, outcomes);
    drop(registry);
    match applied {
        Ok(report) => ComponentOutcome {
            items_removed: report.succeeded_count as u64,
            bytes_reclaimed: report.reclaimed_bytes,
            error: (report.failed_count > 0)
                .then(|| format!("{} workspace target deletion errors", report.failed_count)),
        },
        Err(error) => ComponentOutcome {
            error: Some(error.to_string()),
            ..ComponentOutcome::default()
        },
    }
}
