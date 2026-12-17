//! RED -> GREEN unit tests for O(log N) chunked `daemon_events` purge and
//! bounded `daemon_builds` purge (soldr#4703).

use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

use rusqlite::{params, Connection};

use super::*;
use crate::cache_lib::state_store::{open_builds_db_in_memory, open_events_db_in_memory};
use crate::daemon::db::{Event, EventKind};
use crate::daemon::protocol::BuildRecord;
use crate::daemon::wire::{self, prost_tagged_bytes};

fn seed_events(
    db: &StateDbHandle<EventsDomain>,
    total: i64,
    old_count: i64,
    old_ts: i64,
    new_ts: i64,
) {
    let old_bytes = prost_tagged_bytes(&wire::event_to_wire(&Event {
        ts_ms: old_ts,
        session_id: Some(1),
        kind: EventKind::CompileEnd,
        crate_name: Some("old_crate".into()),
        duration_us: Some(50),
        target_dir: None,
        exit_code: None,
    }));
    let new_bytes = prost_tagged_bytes(&wire::event_to_wire(&Event {
        ts_ms: new_ts,
        session_id: Some(2),
        kind: EventKind::CompileEnd,
        crate_name: Some("new_crate".into()),
        duration_us: Some(50),
        target_dir: None,
        exit_code: None,
    }));
    db.write_txn(crate::cache_lib::sqlite_open::DEFAULT_BUSY_TIMEOUT, |tx| {
        for id in 1..=total {
            let (bytes, sess) = if id <= old_count {
                (&old_bytes, 1_i64)
            } else {
                (&new_bytes, 2_i64)
            };
            tx.execute(
                "INSERT INTO daemon_events(key, value, session_id) VALUES(?1, ?2, ?3)",
                params![id, bytes, sess],
            )?;
        }
        Ok(())
    })
    .expect("seed events");
}

fn count_rows(db: &Connection, table: &str) -> u64 {
    db.query_row(&format!("SELECT COUNT(*) FROM {table}"), [], |row| {
        row.get::<_, i64>(0)
    })
    .expect("count") as u64
}

#[test]
fn binary_search_event_purge_converges_in_bounded_chunks_with_log_n_lookups() {
    let db = open_events_db_in_memory().expect("in-memory events db");
    // >20,000 synthetic rows: 15,000 old (ts=1_000) + 6,000 new (ts=10_000).
    seed_events(&db, 21_000, 15_000, 1_000, 10_000);

    let budget = PruneBudget {
        max_rows_per_tick: 5_000,
        sub_chunk_rows: 1_000,
        max_duration: Duration::from_secs(5),
    };

    let mut total_removed = 0_u64;
    let mut ticks = 0_u32;
    loop {
        ticks += 1;
        let report =
            prune_events_chunk_in(&db, 5_000, Some(200_000), &budget, &|| false).expect("prune");
        assert!(
            report.lookups <= 25,
            "binary search must stay O(log N) (<=25 probes), got {}",
            report.lookups
        );
        assert!(
            report.removed <= 5_000,
            "tick {ticks} removed {} rows, exceeding 5_000 cap",
            report.removed
        );
        total_removed += report.removed;
        if !report.has_more {
            break;
        }
        assert!(ticks < 10, "purge failed to converge within 10 ticks");
    }

    assert_eq!(total_removed, 15_000);
    assert_eq!(count_rows(&db, "daemon_events"), 6_000);
    assert_eq!(
        ticks, 3,
        "15,000 old rows at 5,000/tick converges in 3 ticks"
    );
}

#[test]
fn event_purge_enforces_hard_row_cap_even_when_all_rows_are_recent() {
    let db = open_events_db_in_memory().expect("in-memory events db");
    seed_events(&db, 22_000, 0, 1_000, 100_000);

    let budget = PruneBudget {
        max_rows_per_tick: 5_000,
        sub_chunk_rows: 1_000,
        max_duration: Duration::from_secs(5),
    };

    let mut ticks = 0_u32;
    loop {
        ticks += 1;
        let report =
            prune_events_chunk_in(&db, 50_000, Some(10_000), &budget, &|| false).expect("prune");
        assert!(report.removed <= 5_000);
        if !report.has_more {
            break;
        }
        assert!(ticks < 10);
    }

    assert_eq!(count_rows(&db, "daemon_events"), 10_000);
    let min_remaining: i64 = db
        .query_row("SELECT MIN(key) FROM daemon_events", [], |row| row.get(0))
        .expect("min key");
    assert_eq!(min_remaining, 12_001, "must keep newest 10,000 rows");
}

#[test]
fn event_purge_yields_immediately_when_compile_arrives() {
    let db = open_events_db_in_memory().expect("in-memory events db");
    seed_events(&db, 10_000, 10_000, 1_000, 10_000);

    let active_compile = AtomicBool::new(true);
    let report = prune_events_chunk_in(
        &db,
        5_000,
        Some(200_000),
        &PruneBudget::events_default(),
        &|| active_compile.load(Ordering::Relaxed),
    )
    .expect("yielded prune");
    assert!(report.yielded);
    assert_eq!(report.removed, 0);
    assert_eq!(count_rows(&db, "daemon_events"), 10_000);
}

#[test]
fn daemon_builds_purge_converges_to_row_cap_and_age_limit_in_bounded_chunks() {
    let db = open_builds_db_in_memory().expect("in-memory builds db");
    db.write_txn(crate::cache_lib::sqlite_open::DEFAULT_BUSY_TIMEOUT, |tx| {
        // Seed 6,500 builds: 500 legacy rows with NULL started_at_ms (old),
        // 1,000 indexed old builds, and 5,000 recent builds.
        for i in 1..=6_500_u64 {
            let started_at_ms = if i <= 1_500 {
                1_000 + i as i64
            } else {
                100_000 + i as i64
            };
            let record = BuildRecord {
                session_id: i,
                repo_root: "/repo".into(),
                started_at_ms,
                ended_at_ms: Some(started_at_ms + 50),
                exit_code: Some(0),
                total_wall_ms: Some(50),
                crate_count: 1,
                slowest_crate_us: None,
                slowest_crate_name: None,
                cache_summary: None,
                log_paths: None,
                miss_reasons: Vec::new(),
            };
            let bytes = prost_tagged_bytes(&wire::build_record_to_wire(&record));
            if i <= 500 {
                // Simulate legacy rows without the started_at_ms column populated.
                tx.execute(
                    "INSERT INTO daemon_builds(key, value) VALUES(?1, ?2)",
                    params![i as i64, bytes],
                )?;
            } else {
                tx.execute(
                    "INSERT INTO daemon_builds(key, value, started_at_ms) VALUES(?1, ?2, ?3)",
                    params![i as i64, bytes, started_at_ms],
                )?;
            }
        }
        Ok(())
    })
    .expect("seed builds");

    let budget = PruneBudget {
        max_rows_per_tick: 1_000,
        sub_chunk_rows: 1_000,
        max_duration: Duration::from_secs(5),
    };

    // Cutoff keeps rows >= 50_000 (5,000 recent rows), cap = 4_500 rows.
    let mut ticks = 0_u32;
    loop {
        ticks += 1;
        let report =
            prune_builds_chunk_in(&db, 50_000, 4_500, &budget, &|| false).expect("prune builds");
        assert!(
            report.removed <= 1_000,
            "tick {ticks} removed {} rows, exceeding 1_000 cap",
            report.removed
        );
        if !report.has_more {
            break;
        }
        assert!(ticks < 10, "builds purge failed to converge");
    }

    assert_eq!(count_rows(&db, "daemon_builds"), 4_500);
    let min_started: i64 = db
        .query_row("SELECT MIN(started_at_ms) FROM daemon_builds", [], |row| {
            row.get(0)
        })
        .expect("min started");
    assert_eq!(min_started, 102_001, "must retain newest 4,500 builds");
}
