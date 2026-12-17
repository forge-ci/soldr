//! Bounded idle eventual purge + SQLite page reclamation across the split
//! concurrent WAL stores `events.sqlite3` and `builds.sqlite3` (soldr#4703).
//!
//! Runs inside daemon maintenance when no build holds the root lease and
//! yields immediately if an in-flight compile arrives or shutdown is requested.
//! Each domain store is opened and closed per step in concurrent WAL mode so
//! `EventBatcher`, `BuildSessionStart`, `logs`, and `sigterm_flush` are never
//! starved by maintenance pruning.

use std::path::Path;
use std::time::SystemTime;

use crate::cache_lib::gc_policy::{
    DAEMON_BUILDS_FULL_AGE, DAEMON_BUILDS_MAX_ROWS, DAEMON_EVENTS_FULL_AGE, DAEMON_EVENTS_MAX_ROWS,
    DAEMON_EVENTS_PRESSURE_AGE,
};
use crate::cache_lib::state_store::{
    idle_wal_checkpoint_passive_in, open_builds_db, open_events_db, reclaim_state_db_pages_in,
};
use crate::core::SoldrPaths;
use crate::daemon::db_prune::{prune_builds_chunk_in, prune_events_chunk_in, PruneBudget};
use crate::daemon::maintenance::{ComponentOutcome, MaintenanceKind, ShutdownSignal};

fn unix_millis(now: SystemTime) -> i64 {
    now.duration_since(SystemTime::UNIX_EPOCH)
        .map(|elapsed| i64::try_from(elapsed.as_millis()).unwrap_or(i64::MAX))
        .unwrap_or(0)
}

fn purge_one_telemetry_store(
    db: &crate::cache_lib::state_store::StateDbHandle,
    label: &str,
    prune: impl FnOnce(&crate::cache_lib::state_store::StateDbHandle) -> Result<u64, String>,
    should_yield: &impl Fn() -> bool,
    outcome: &mut ComponentOutcome,
    errors: &mut Vec<String>,
) {
    match prune(db) {
        Ok(removed) => outcome.items_removed = outcome.items_removed.saturating_add(removed),
        Err(error) => errors.push(format!("daemon_{label}: {error}")),
    }
    if !should_yield() {
        match reclaim_state_db_pages_in(db, should_yield) {
            Ok(reclaim) => {
                outcome.bytes_reclaimed = outcome
                    .bytes_reclaimed
                    .saturating_add(reclaim.bytes_reclaimed);
            }
            Err(error) => errors.push(format!("{label}_page_reclaim: {error}")),
        }
    }
    if !should_yield() {
        if let Err(error) = idle_wal_checkpoint_passive_in(db, should_yield) {
            errors.push(format!("{label}_wal_checkpoint: {error}"));
        }
    }
}

/// Run one bounded idle purge tick across `events.sqlite3` (`daemon_events`)
/// and `builds.sqlite3` (`daemon_builds`), plus incremental page reclamation
/// and passive WAL checkpointing on each store independently.
pub(super) fn run_idle_state_db_purge(
    paths: &SoldrPaths,
    builds_db_path: &Path,
    kind: MaintenanceKind,
    now: SystemTime,
    under_pressure: bool,
    shutdown: &ShutdownSignal,
) -> ComponentOutcome {
    let events_db_path = crate::cache_lib::events_db_path(paths);
    let targets_db_path = crate::cache_lib::targets_db_path(paths);
    let cook_db_path = crate::cache_lib::cook_db_path(paths);
    let cli_state_db_path = crate::cache_lib::state_db_path(paths);
    if !builds_db_path.exists()
        && !events_db_path.exists()
        && !targets_db_path.exists()
        && !cook_db_path.exists()
        && !cli_state_db_path.exists()
    {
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

    if events_db_path.exists() && !should_yield() {
        match open_events_db(&events_db_path) {
            Ok(db) => purge_one_telemetry_store(
                &db,
                "events",
                |db| {
                    prune_events_chunk_in(
                        db,
                        event_cutoff_ms,
                        Some(DAEMON_EVENTS_MAX_ROWS),
                        &PruneBudget::events_default(),
                        &should_yield,
                    )
                    .map(|r| r.removed)
                    .map_err(|e| e.to_string())
                },
                &should_yield,
                &mut outcome,
                &mut errors,
            ),
            Err(error) => errors.push(format!("daemon_events: {error}")),
        }
    }

    if builds_db_path.exists() && !should_yield() {
        match open_builds_db(builds_db_path) {
            Ok(db) => purge_one_telemetry_store(
                &db,
                "builds",
                |db| {
                    prune_builds_chunk_in(
                        db,
                        build_cutoff_ms,
                        DAEMON_BUILDS_MAX_ROWS,
                        &PruneBudget::builds_default(),
                        &should_yield,
                    )
                    .map(|r| r.removed)
                    .map_err(|e| e.to_string())
                },
                &should_yield,
                &mut outcome,
                &mut errors,
            ),
            Err(error) => errors.push(format!("daemon_builds: {error}")),
        }
    }

    checkpoint_auxiliary_wal_stores(
        &targets_db_path,
        &cook_db_path,
        &cli_state_db_path,
        &should_yield,
        &mut outcome,
        &mut errors,
    );

    if !errors.is_empty() {
        outcome.error = Some(errors.join("; "));
    }
    outcome
}

fn checkpoint_auxiliary_wal_stores(
    targets_db_path: &Path,
    cook_db_path: &Path,
    cli_state_db_path: &Path,
    should_yield: &impl Fn() -> bool,
    outcome: &mut ComponentOutcome,
    errors: &mut Vec<String>,
) {
    type StateDbOpener = fn(&Path) -> std::io::Result<crate::cache_lib::state_store::StateDbHandle>;

    // soldr#5081: passively checkpoint and reclaim freed pages on the remaining
    // WAL stores (`targets.sqlite3`, `cook.sqlite3`, `state.sqlite3`) so their
    // `-wal` files stay bounded when `wal_autocheckpoint=0` is active.
    let stores: [(&str, &Path, StateDbOpener); 3] = [
        (
            "targets",
            targets_db_path,
            crate::cache_lib::state_store::open_targets_db,
        ),
        (
            "cook",
            cook_db_path,
            crate::cache_lib::state_store::open_cook_db,
        ),
        (
            "state",
            cli_state_db_path,
            crate::cache_lib::state_store::open_cli_state_db,
        ),
    ];
    for (label, db_path, opener) in stores {
        if db_path.exists() && !should_yield() {
            match opener(db_path) {
                Ok(db) => {
                    if let Ok(reclaim) =
                        crate::cache_lib::state_store::reclaim_state_db_pages_in(&db, should_yield)
                    {
                        outcome.bytes_reclaimed = outcome
                            .bytes_reclaimed
                            .saturating_add(reclaim.bytes_reclaimed);
                    }
                    if let Err(error) =
                        crate::cache_lib::state_store::idle_wal_checkpoint_passive_in(
                            &db,
                            should_yield,
                        )
                    {
                        errors.push(format!("{label}_wal_checkpoint: {error}"));
                    }
                }
                Err(error) => errors.push(format!("{label}: {error}")),
            }
        }
    }
}

/// Sweep `<paths.root>/verdicts/` when the policy plan includes `"verdicts"`.
pub(super) fn run_verdicts_sweep(
    paths: &SoldrPaths,
    now: SystemTime,
    policy_actions: &[crate::cache_lib::gc_policy::EvictionAction],
) -> ComponentOutcome {
    let Some(action) = policy_actions
        .iter()
        .find(|action| action.category_id == crate::cache_lib::gc_policy::GcCategoryId::Verdicts)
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

#[cfg(test)]
mod tests {
    use super::*;
    use crate::cache_lib::state_store::{
        open_builds_db, open_cook_db, open_events_db, open_targets_db,
    };
    use crate::daemon::db::{append_event_in, upsert_build_in, Event, EventKind};
    use crate::daemon::protocol::BuildRecord;
    use crate::daemon::unit_memory_history::UnitMemoryKv;

    #[test]
    fn idle_purge_prunes_events_and_builds_independently_while_sibling_domains_stay_concurrent() {
        let dir = kernal_api::fs::TemporaryDirectory::new().expect("tempdir");
        let paths = SoldrPaths::with_root(dir.path().join("soldr"));
        std::fs::create_dir_all(&paths.root).expect("root");
        let builds_path = crate::cache_lib::builds_db_path(&paths);
        let events_path = crate::cache_lib::events_db_path(&paths);
        let targets_path = crate::cache_lib::targets_db_path(&paths);
        let cook_path = crate::cache_lib::cook_db_path(&paths);
        let unit_kv_dir = crate::cache_lib::unit_memory_kv_dir(&paths);

        {
            let events_db = open_events_db(&events_path).expect("open events");
            for i in 0..64_i64 {
                append_event_in(
                    &events_db,
                    &Event {
                        ts_ms: 1_000 + i,
                        session_id: Some(1),
                        kind: EventKind::CompileEnd,
                        crate_name: Some(format!("crate_{i}")),
                        duration_us: Some(500),
                        target_dir: Some("/work/target".into()),
                        exit_code: Some(0),
                    },
                )
                .expect("seed old event");
            }
            let builds_db = open_builds_db(&builds_path).expect("open builds");
            upsert_build_in(
                &builds_db,
                &BuildRecord {
                    session_id: 1,
                    repo_root: "/repo".into(),
                    started_at_ms: 1_000,
                    ended_at_ms: Some(1_500),
                    exit_code: Some(0),
                    total_wall_ms: Some(500),
                    crate_count: 64,
                    slowest_crate_us: Some(500),
                    slowest_crate_name: Some("crate_0".into()),
                    cache_summary: None,
                    log_paths: None,
                    miss_reasons: Vec::new(),
                },
            )
            .expect("seed old build");
        }

        // Concurrent sibling domain writers + WAL readers must all succeed
        // cleanly alongside `run_idle_state_db_purge`.
        let t_targets = targets_path.clone();
        let t_cook = cook_path.clone();
        let t_kv = unit_kv_dir.clone();
        let t_builds = builds_path.clone();
        let t_events = events_path.clone();
        let sibling_handle = std::thread::spawn(move || {
            let targets = open_targets_db(&t_targets).expect("open targets");
            targets
                .execute(
                    "INSERT INTO target_registry_targets(key, value) VALUES(?1, ?2)",
                    rusqlite::params!["/work/target", 999_i64],
                )
                .expect("write targets");
            let cook = open_cook_db(&t_cook).expect("open cook");
            cook.execute(
                "INSERT INTO cook_index_v2(key, value) VALUES(?1, ?2)",
                rusqlite::params![b"k".as_slice(), b"v".as_slice()],
            )
            .expect("write cook");
            let kv = UnitMemoryKv::open(&t_kv).expect("open kv");
            kv.record("demo/1", 16 * 1024 * 1024, 32 * 1024 * 1024, 5_000)
                .expect("write kv");
            let builds = open_builds_db(&t_builds).expect("concurrent builds read");
            let _: i64 = builds
                .query_row("SELECT COUNT(*) FROM daemon_builds", [], |row| row.get(0))
                .expect("read builds");
            let events = open_events_db(&t_events).expect("concurrent events read");
            let _: i64 = events
                .query_row("SELECT COUNT(*) FROM daemon_events", [], |row| row.get(0))
                .expect("read events");
        });

        let shutdown = ShutdownSignal::default();
        let now = SystemTime::UNIX_EPOCH + std::time::Duration::from_secs(60 * 60 * 24 * 365);
        let outcome = run_idle_state_db_purge(
            &paths,
            &builds_path,
            MaintenanceKind::Full,
            now,
            false,
            &shutdown,
        );
        sibling_handle
            .join()
            .expect("sibling writers must not fail");
        assert_eq!(outcome.error, None, "purge outcome had error: {outcome:?}");
        assert_eq!(outcome.items_removed, 65);
    }
}
