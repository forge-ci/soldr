//! Bounded idle eventual purge + SQLite page reclamation across the split
//! concurrent WAL stores `events.sqlite3` and `builds.sqlite3` (soldr#4703).
//!
//! Runs inside daemon maintenance when no build holds the root lease and
//! yields immediately if an in-flight compile arrives or shutdown is requested.
//! Each domain store is opened and closed per step in concurrent WAL mode so
//! `EventBatcher`, `BuildSessionStart`, `logs`, and `sigterm_flush` are never
//! starved by maintenance pruning.

use std::time::SystemTime;

use crate::cache_lib::gc_policy::{
    DAEMON_BUILDS_FULL_AGE, DAEMON_BUILDS_MAX_ROWS, DAEMON_EVENTS_FULL_AGE, DAEMON_EVENTS_MAX_ROWS,
    DAEMON_EVENTS_PRESSURE_AGE,
};
use crate::cache_lib::state_store::{
    idle_wal_checkpoint_passive_in, idle_wal_truncate_if_oversized, is_busy_io, open_db,
    open_db_best_effort, reclaim_state_db_pages_in, BuildsDomain, CliStateDomain, CookDomain,
    DbDomain, DbPath, EventsDomain, StateDbHandle, TargetsDomain,
    IDLE_WAL_TRUNCATE_THRESHOLD_BYTES,
};
use crate::core::SoldrPaths;
use crate::daemon::db_prune::{prune_builds_chunk_in, prune_events_chunk_in, PruneBudget};
use crate::daemon::maintenance::{ComponentOutcome, MaintenanceKind, ShutdownSignal};

fn unix_millis(now: SystemTime) -> i64 {
    now.duration_since(SystemTime::UNIX_EPOCH)
        .map(|elapsed| i64::try_from(elapsed.as_millis()).unwrap_or(i64::MAX))
        .unwrap_or(0)
}

fn purge_one_telemetry_store<D: DbDomain>(
    db: StateDbHandle<D>,
    db_path: &DbPath<D>,
    label: &str,
    prune: impl FnOnce(&StateDbHandle<D>) -> Result<u64, String>,
    should_yield: &impl Fn() -> bool,
    outcome: &mut ComponentOutcome,
    errors: &mut Vec<String>,
) {
    match prune(&db) {
        Ok(removed) => outcome.items_removed = outcome.items_removed.saturating_add(removed),
        Err(error) => errors.push(format!("daemon_{label}: {error}")),
    }
    if !should_yield() {
        match reclaim_state_db_pages_in(&db, should_yield) {
            Ok(reclaim) => {
                outcome.bytes_reclaimed = outcome
                    .bytes_reclaimed
                    .saturating_add(reclaim.bytes_reclaimed);
            }
            Err(error) => errors.push(format!("{label}_page_reclaim: {error}")),
        }
    }
    if !should_yield() {
        if let Err(error) = idle_wal_checkpoint_passive_in(&db, should_yield) {
            errors.push(format!("{label}_wal_checkpoint: {error}"));
        }
    }
    // soldr#5833 (Adv-6.3): drop the open handle BEFORE truncating `-wal` so
    // our own handle never races or pins the WAL read mark against `TRUNCATE`.
    drop(db);
    if !should_yield() {
        // soldr#5768 (T6-2): confirmed-idle pass shrinks any dead high-water
        // `-wal` tail > 32 MiB via the single centralized truncate boundary.
        if let Err(error) = idle_wal_truncate_if_oversized(
            db_path.as_path(),
            IDLE_WAL_TRUNCATE_THRESHOLD_BYTES,
            should_yield,
        ) {
            errors.push(format!("{label}_wal_truncate: {error}"));
        }
    }
}

/// Run one bounded idle purge tick across `events.sqlite3` (`daemon_events`)
/// and `builds.sqlite3` (`daemon_builds`), plus incremental page reclamation
/// and passive WAL checkpointing on each store independently.
pub(super) fn run_idle_state_db_purge(
    paths: &SoldrPaths,
    builds_db_path: &DbPath<BuildsDomain>,
    kind: MaintenanceKind,
    now: SystemTime,
    under_pressure: bool,
    shutdown: &ShutdownSignal,
) -> ComponentOutcome {
    let events_db_path = crate::cache_lib::events_db(paths);
    let targets_db_path = crate::cache_lib::targets_db(paths);
    let cook_db_path = crate::cache_lib::cook_db(paths);
    let cli_state_db_path = crate::cache_lib::cli_state_db(paths);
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
            || crate::daemon::inflight_compiles::count_for_root(&paths.root) > 0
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
        match open_db::<EventsDomain>(&events_db_path) {
            Ok(db) => purge_one_telemetry_store(
                db,
                &events_db_path,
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
        match open_db::<BuildsDomain>(builds_db_path) {
            Ok(db) => purge_one_telemetry_store(
                db,
                builds_db_path,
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
    targets_db_path: &DbPath<TargetsDomain>,
    cook_db_path: &DbPath<CookDomain>,
    cli_state_db_path: &DbPath<CliStateDomain>,
    should_yield: &impl Fn() -> bool,
    outcome: &mut ComponentOutcome,
    errors: &mut Vec<String>,
) {
    checkpoint_auxiliary_wal_store("targets", targets_db_path, should_yield, outcome, errors);
    checkpoint_auxiliary_wal_store("cook", cook_db_path, should_yield, outcome, errors);
    checkpoint_auxiliary_wal_store("state", cli_state_db_path, should_yield, outcome, errors);
}

fn checkpoint_auxiliary_wal_store<D: DbDomain>(
    label: &str,
    db_path: &DbPath<D>,
    should_yield: &impl Fn() -> bool,
    outcome: &mut ComponentOutcome,
    errors: &mut Vec<String>,
) {
    // soldr#5081, soldr#5768 (T6-2): passively checkpoint, reclaim freed pages,
    // and truncate oversized dead WAL tails (> 32 MiB) when confirmed idle.
    if db_path.exists() && !should_yield() {
        match open_db::<D>(db_path) {
            Ok(db) => {
                if let Ok(reclaim) = reclaim_state_db_pages_in(&db, should_yield) {
                    outcome.bytes_reclaimed = outcome
                        .bytes_reclaimed
                        .saturating_add(reclaim.bytes_reclaimed);
                }
                if let Err(error) = idle_wal_checkpoint_passive_in(&db, should_yield) {
                    errors.push(format!("{label}_wal_checkpoint: {error}"));
                }
                drop(db);
                if !should_yield() {
                    if let Err(error) = idle_wal_truncate_if_oversized(
                        db_path.as_path(),
                        IDLE_WAL_TRUNCATE_THRESHOLD_BYTES,
                        should_yield,
                    ) {
                        errors.push(format!("{label}_wal_truncate: {error}"));
                    }
                }
            }
            Err(error) => errors.push(format!("{label}: {error}")),
        }
    }
}

/// Build-safe non-blocking `PRAGMA wal_checkpoint(PASSIVE)` across every
/// existing SQLite state store (soldr#5768, T6-1).
///
/// `PASSIVE` checkpoints never acquire exclusive locks and yield natively to
/// active WAL readers in SQLite, making them safe to run inside `build_safe_gc`
/// while builds hold `build_active`.
pub(super) fn checkpoint_all_wal_stores_passive(
    paths: &SoldrPaths,
    builds_db_path: &DbPath<BuildsDomain>,
    should_yield: &dyn Fn() -> bool,
) -> ComponentOutcome {
    let mut errors = Vec::new();
    let events_db_path = crate::cache_lib::events_db(paths);
    let targets_db_path = crate::cache_lib::targets_db(paths);
    let cook_db_path = crate::cache_lib::cook_db(paths);
    let cli_state_db_path = crate::cache_lib::cli_state_db(paths);
    checkpoint_one_passive("events", &events_db_path, should_yield, &mut errors);
    checkpoint_one_passive("builds", builds_db_path, should_yield, &mut errors);
    checkpoint_one_passive("targets", &targets_db_path, should_yield, &mut errors);
    checkpoint_one_passive("cook", &cook_db_path, should_yield, &mut errors);
    checkpoint_one_passive("state", &cli_state_db_path, should_yield, &mut errors);
    ComponentOutcome {
        error: (!errors.is_empty()).then(|| errors.join("; ")),
        ..ComponentOutcome::default()
    }
}

fn checkpoint_one_passive<D: DbDomain>(
    label: &str,
    db_path: &DbPath<D>,
    should_yield: &dyn Fn() -> bool,
    errors: &mut Vec<String>,
) {
    if !db_path.exists() || should_yield() {
        return;
    }
    // soldr#5833 (Adv-6.13): use short best-effort busy timeout (50 ms) during
    // build-safe passive checkpoints and treat transient SQLITE_BUSY as a
    // clean yield so active builds are never stalled for 5 seconds.
    match open_db_best_effort::<D>(db_path) {
        Ok(db) => {
            if let Err(error) = idle_wal_checkpoint_passive_in(&db, should_yield) {
                if !crate::cache_lib::state_store::is_busy(&error) {
                    errors.push(format!("{label}_wal_checkpoint: {error}"));
                }
            }
        }
        Err(error) if is_busy_io(&error) => {}
        Err(error) => errors.push(format!("{label}: {error}")),
    }
}

/// Sweep `<paths.root>/verdicts/` when the policy plan includes `"verdicts"`.
pub(super) fn run_verdicts_sweep(
    paths: &SoldrPaths,
    now: SystemTime,
    policy_actions: &[crate::cache_lib::gc_policy::EvictionAction],
    shutdown: &ShutdownSignal,
) -> ComponentOutcome {
    let Some(action) = policy_actions
        .iter()
        .find(|action| action.category_id == crate::cache_lib::gc_policy::GcCategoryId::Verdicts)
    else {
        return ComponentOutcome::default();
    };
    let verdicts = crate::cache_lib::verdict_gc::sweep_yielding(
        paths,
        now,
        action
            .older_than
            .unwrap_or(crate::cache_lib::gc_policy::VERDICTS_FULL_AGE),
        action.size_cap,
        action.keep_newest,
        &|| shutdown.is_requested(),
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
            &DbPath::<BuildsDomain>::new(builds_path),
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

    /// soldr#5130 regression: `maintenance::run_once` must prune `builds.sqlite3`
    /// without opening `targets.sqlite3` as a builds store or injecting
    /// `daemon_builds` / `BUILDS_SCHEMA_BIT` into `targets.sqlite3`.
    #[test]
    fn run_once_prunes_builds_db_without_polluting_targets_db() {
        use std::sync::Arc;
        use std::time::{Duration, UNIX_EPOCH};

        let runtime = kernal_api::rt::tokio::runtime::Builder::new_multi_thread()
            .worker_threads(2)
            .enable_all()
            .build()
            .expect("runtime");
        runtime.block_on(async {
            let temp = kernal_api::fs::TemporaryDirectory::new().expect("tempdir");
            let paths = SoldrPaths::with_root(temp.path().join("owned"));
            std::fs::create_dir_all(&paths.root).expect("root");
            let builds_path = crate::cache_lib::builds_db_path(&paths);
            let targets_path = crate::cache_lib::targets_db_path(&paths);

            {
                let builds_db = open_builds_db(&builds_path).expect("open builds");
                upsert_build_in(
                    &builds_db,
                    &BuildRecord {
                        session_id: 77,
                        repo_root: "/repo".into(),
                        started_at_ms: 1_000,
                        ended_at_ms: Some(1_500),
                        exit_code: Some(0),
                        total_wall_ms: Some(500),
                        crate_count: 1,
                        slowest_crate_us: Some(500),
                        slowest_crate_name: Some("demo".into()),
                        cache_summary: None,
                        log_paths: None,
                        miss_reasons: Vec::new(),
                    },
                )
                .expect("seed old build");
                let _targets_db = open_targets_db(&targets_path).expect("open empty targets");
            }

            let service = Arc::new(
                crate::zccache_embedded::SoldrZccacheService::start(&paths)
                    .await
                    .expect("start embedded zccache service"),
            );
            let context = crate::daemon::maintenance::MaintenanceContext {
                paths: paths.clone(),
                db_path: crate::cache_lib::builds_db(&paths),
                compile_service: Arc::clone(&service),
                shutdown: Arc::new(ShutdownSignal::default()),
                activity: crate::daemon::maintenance::MaintenanceActivity::default(),
            };

            let now = UNIX_EPOCH + Duration::from_secs(60 * 60 * 24 * 365);
            let status =
                crate::daemon::maintenance::run_once(&context, MaintenanceKind::Full, now).await;
            assert_eq!(status.daemon_events.error, None, "{status:?}");
            assert_eq!(
                status.daemon_events.items_removed, 1,
                "old row in builds.sqlite3 must be pruned"
            );

            let builds_ro = crate::cache_lib::sqlite_open::open_read_only(
                &builds_path,
                crate::cache_lib::sqlite_open::DEFAULT_BUSY_TIMEOUT,
            )
            .expect("open builds ro");
            let remaining_builds: i64 = builds_ro
                .query_row("SELECT COUNT(*) FROM daemon_builds", [], |row| row.get(0))
                .expect("count builds");
            assert_eq!(remaining_builds, 0, "builds.sqlite3 must be pruned to 0");

            let targets_ro = crate::cache_lib::sqlite_open::open_read_only(
                &targets_path,
                crate::cache_lib::sqlite_open::DEFAULT_BUSY_TIMEOUT,
            )
            .expect("open targets ro");
            let has_daemon_builds: i64 = targets_ro
                .query_row(
                    "SELECT COUNT(*) FROM sqlite_master WHERE type = 'table' AND name = 'daemon_builds'",
                    [],
                    |row| row.get(0),
                )
                .expect("check targets sqlite_master");
            assert_eq!(
                has_daemon_builds, 0,
                "targets.sqlite3 must NOT gain daemon_builds table"
            );
            let targets_uv: i32 = targets_ro
                .query_row("PRAGMA user_version", [], |row| row.get(0))
                .expect("targets user_version");
            assert_eq!(
                targets_uv & 1,
                0,
                "targets.sqlite3 user_version ({targets_uv:#x}) must NOT have BUILDS_SCHEMA_BIT set"
            );

            drop(context);
            if let Ok(service) = Arc::try_unwrap(service) {
                service
                    .shutdown(zccache::embedded::ShutdownMode::Graceful)
                    .await
                    .expect("shutdown");
            }
        });
    }

    #[test]
    fn idle_purge_yields_only_for_inflight_compiles_in_its_own_root() {
        let dir = kernal_api::fs::TemporaryDirectory::new().expect("tempdir");
        let paths = SoldrPaths::with_root(dir.path().join("owned"));
        let other_root = dir.path().join("other");
        std::fs::create_dir_all(&paths.root).expect("root");
        let builds_path = crate::cache_lib::builds_db_path(&paths);
        let events_path = crate::cache_lib::events_db_path(&paths);
        {
            let events_db = open_events_db(&events_path).expect("open events");
            append_event_in(
                &events_db,
                &Event {
                    ts_ms: 1_000,
                    session_id: Some(1),
                    kind: EventKind::CompileEnd,
                    crate_name: Some("crate_0".into()),
                    duration_us: Some(500),
                    target_dir: Some("/work/target".into()),
                    exit_code: Some(0),
                },
            )
            .expect("seed old event");
        }

        let shutdown = ShutdownSignal::default();
        let now = SystemTime::UNIX_EPOCH + std::time::Duration::from_secs(60 * 60 * 24 * 365);

        // An in-flight compile in the SAME root must pause idle purge.
        let same_root_guard = crate::daemon::inflight_compiles::register_for_root(
            paths.root.clone(),
            Some("same-root/1".into()),
            None,
        );
        let paused = run_idle_state_db_purge(
            &paths,
            &DbPath::<BuildsDomain>::new(builds_path.clone()),
            MaintenanceKind::Full,
            now,
            false,
            &shutdown,
        );
        assert_eq!(
            paused.items_removed, 0,
            "same-root compile must yield purge"
        );
        drop(same_root_guard);

        // Compiles in another root or unscoped test guards must NOT block purge.
        let _other_root_guard = crate::daemon::inflight_compiles::register_for_root(
            other_root,
            Some("other-root/1".into()),
            None,
        );
        let _unscoped_guard =
            crate::daemon::inflight_compiles::register(Some("unscoped/1".into()), None);
        let purged = run_idle_state_db_purge(
            &paths,
            &DbPath::<BuildsDomain>::new(builds_path),
            MaintenanceKind::Full,
            now,
            false,
            &shutdown,
        );
        assert_eq!(purged.error, None, "{purged:?}");
        assert_eq!(
            purged.items_removed, 1,
            "unrelated in-flight compiles must not block purge of another root"
        );
    }
}
