//! Bounded idle eventual purge + SQLite page reclamation for `state.sqlite3`
//! (soldr#4703).
//!
//! Runs inside daemon maintenance when no build holds the root lease and
//! yields immediately if an in-flight compile arrives or shutdown is requested.

use std::path::Path;
use std::time::SystemTime;

use crate::cache_lib::gc_policy::{
    DAEMON_BUILDS_FULL_AGE, DAEMON_BUILDS_MAX_ROWS, DAEMON_EVENTS_FULL_AGE, DAEMON_EVENTS_MAX_ROWS,
    DAEMON_EVENTS_PRESSURE_AGE, UNIT_MEMORY_HISTORY_MAX_ROWS,
};
use crate::cache_lib::state_store::{open_state_db, reclaim_state_db_pages_in};
use crate::core::SoldrPaths;
use crate::daemon::db_prune::{prune_builds_chunk_in, prune_events_chunk_in, PruneBudget};
use crate::daemon::maintenance::{ComponentOutcome, MaintenanceKind, ShutdownSignal};
use crate::daemon::unit_memory_history::prune_unit_memory_chunk_in;

fn unix_millis(now: SystemTime) -> i64 {
    now.duration_since(SystemTime::UNIX_EPOCH)
        .map(|elapsed| i64::try_from(elapsed.as_millis()).unwrap_or(i64::MAX))
        .unwrap_or(0)
}

/// Run one bounded idle purge tick across `daemon_events`, `daemon_builds`,
/// `unit_memory_history`, and SQLite freelist reclamation using a single
/// opened `StateDbHandle`.
pub(super) fn run_idle_state_db_purge(
    paths: &SoldrPaths,
    db_path: &Path,
    kind: MaintenanceKind,
    now: SystemTime,
    under_pressure: bool,
    shutdown: &ShutdownSignal,
) -> ComponentOutcome {
    if !db_path.exists() {
        return ComponentOutcome::default();
    }
    let should_yield = || {
        shutdown.is_requested()
            || crate::daemon::inflight_compiles::count() > 0
            || crate::cache_lib::build_active::any_waiting(paths)
    };
    if should_yield() {
        return ComponentOutcome::default();
    }
    let db = match open_state_db(db_path) {
        Ok(db) => db,
        Err(error) => {
            return ComponentOutcome {
                error: Some(error.to_string()),
                ..ComponentOutcome::default()
            };
        }
    };

    let now_ms = unix_millis(now);
    let event_age = if under_pressure && kind == MaintenanceKind::Pressure {
        DAEMON_EVENTS_PRESSURE_AGE
    } else {
        DAEMON_EVENTS_FULL_AGE
    };
    let event_cutoff_ms = now_ms.saturating_sub(event_age.as_millis() as i64);
    let build_cutoff_ms = now_ms.saturating_sub(DAEMON_BUILDS_FULL_AGE.as_millis() as i64);

    let mut outcome = ComponentOutcome::default();
    let mut errors = Vec::new();

    match prune_events_chunk_in(
        &db,
        event_cutoff_ms,
        Some(DAEMON_EVENTS_MAX_ROWS),
        &PruneBudget::events_default(),
        &should_yield,
    ) {
        Ok(report) => outcome.items_removed = outcome.items_removed.saturating_add(report.removed),
        Err(error) => errors.push(format!("daemon_events: {error}")),
    }

    if !should_yield() {
        match prune_builds_chunk_in(
            &db,
            build_cutoff_ms,
            DAEMON_BUILDS_MAX_ROWS,
            &PruneBudget::builds_default(),
            &should_yield,
        ) {
            Ok(report) => {
                outcome.items_removed = outcome.items_removed.saturating_add(report.removed);
            }
            Err(error) => errors.push(format!("daemon_builds: {error}")),
        }
    }

    if !should_yield() {
        match prune_unit_memory_chunk_in(
            &db,
            UNIT_MEMORY_HISTORY_MAX_ROWS,
            &PruneBudget::unit_memory_default(),
            &should_yield,
        ) {
            Ok(report) => {
                outcome.items_removed = outcome.items_removed.saturating_add(report.removed);
            }
            Err(error) => errors.push(format!("unit_memory_history: {error}")),
        }
    }

    if !should_yield() {
        match reclaim_state_db_pages_in(&db, &should_yield) {
            Ok(reclaim) => {
                outcome.bytes_reclaimed = outcome
                    .bytes_reclaimed
                    .saturating_add(reclaim.bytes_reclaimed);
            }
            Err(error) => errors.push(format!("page_reclaim: {error}")),
        }
    }

    // soldr#4704: idle-only non-blocking WAL checkpoint (yields immediately if
    // a compile arrives so compiles never stall behind checkpointing).
    if !should_yield() {
        if let Err(error) =
            crate::cache_lib::state_store::idle_wal_checkpoint_passive_in(&db, &should_yield)
        {
            errors.push(format!("wal_checkpoint: {error}"));
        }
    }

    if !errors.is_empty() {
        outcome.error = Some(errors.join("; "));
    }
    outcome
}

/// Sweep `<paths.root>/verdicts/` when the policy plan includes `"verdicts"`.
pub(super) fn run_verdicts_sweep(
    paths: &SoldrPaths,
    now: SystemTime,
    policy_actions: &[crate::cache_lib::gc_policy::EvictionAction],
) -> ComponentOutcome {
    let Some(action) = policy_actions
        .iter()
        .find(|action| action.category_id == "verdicts")
    else {
        return ComponentOutcome::default();
    };
    let verdicts = crate::cache_lib::verdict_gc::sweep(
        paths,
        now,
        action
            .older_than
            .unwrap_or(crate::cache_lib::gc_policy::VERDICTS_FULL_AGE),
        action.size_cap,
        action.keep_newest,
    );
    ComponentOutcome {
        items_removed: verdicts.removed,
        bytes_reclaimed: verdicts.bytes_reclaimed,
        error: (verdicts.failed > 0)
            .then(|| format!("{} verdict deletion errors", verdicts.failed)),
    }
}
