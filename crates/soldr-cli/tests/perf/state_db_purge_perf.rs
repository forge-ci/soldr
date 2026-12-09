//! Explicit-only performance proofs for soldr#4703:
//! 1. O(log N) binary-search + bounded chunked `daemon_events` purge vs the
//!    retired O(N) full-table decode + single-transaction row-by-row pruner.
//! 2. Bounded `unit_memory_history::load_recent_in` (8,192 newest rows) vs
//!    unbounded `load_all_in` full-table scan on a bloated table.

use std::time::{Duration, Instant};

use prost::Message as _;
use rusqlite::{params, Connection};
use soldr_cli::cache_lib::state_store::open_state_db_in_memory;
use soldr_cli::core::wire::{prost_tagged_bytes, proto::WireUnitMemory, REDB_TAG_PROST};
use soldr_cli::daemon::db::{Event, EventKind};
use soldr_cli::daemon::db_prune::{prune_events_chunk_in, PruneBudget};
use soldr_cli::daemon::unit_memory_history::{load_all_in, load_recent_in, MAX_IN_MEMORY_UNITS};
use soldr_cli::daemon::wire;

fn seed_events(db: &Connection, total: i64, old_count: i64) {
    let old_bytes = prost_tagged_bytes(&wire::event_to_wire(&Event {
        ts_ms: 1_000,
        session_id: Some(1),
        kind: EventKind::CompileEnd,
        crate_name: Some("old_crate".into()),
        duration_us: Some(250),
        target_dir: Some("/work/target".into()),
        exit_code: Some(0),
    }));
    let new_bytes = prost_tagged_bytes(&wire::event_to_wire(&Event {
        ts_ms: 100_000,
        session_id: Some(2),
        kind: EventKind::CompileEnd,
        crate_name: Some("new_crate".into()),
        duration_us: Some(250),
        target_dir: Some("/work/target".into()),
        exit_code: Some(0),
    }));
    let tx = db.unchecked_transaction().expect("tx");
    for id in 1..=total {
        let (bytes, sess) = if id <= old_count {
            (&old_bytes, 1_i64)
        } else {
            (&new_bytes, 2_i64)
        };
        tx.execute(
            "INSERT INTO daemon_events(key, value, session_id) VALUES(?1, ?2, ?3)",
            params![id, bytes, sess],
        )
        .expect("seed event");
    }
    tx.commit().expect("commit");
}

/// Faithful reproduction of the pre-#4703 O(N) RAM-bomb pruner: reads every
/// row in `daemon_events`, prost-decodes every blob, and deletes matching rows
/// one-by-one in a single transaction.
fn legacy_on_prune_events(db: &Connection, cutoff_ms: i64) -> u64 {
    let rows: Vec<(i64, Vec<u8>)> = {
        let mut stmt = db
            .prepare("SELECT key, value FROM daemon_events")
            .expect("prepare");
        stmt.query_map([], |row| Ok((row.get(0)?, row.get::<_, Vec<u8>>(1)?)))
            .expect("query")
            .collect::<Result<Vec<_>, _>>()
            .expect("collect")
    };
    let mut to_delete = Vec::new();
    for (id, bytes) in rows {
        let (&REDB_TAG_PROST, rest) = bytes.split_first().expect("tag") else {
            panic!("missing tag");
        };
        let wire_ev = wire::proto::WireEvent::decode(rest).expect("decode");
        if wire_ev.ts_ms < cutoff_ms {
            to_delete.push(id);
        }
    }
    let tx = db.unchecked_transaction().expect("tx");
    let mut removed = 0_u64;
    for id in &to_delete {
        removed += tx
            .execute("DELETE FROM daemon_events WHERE key = ?1", params![id])
            .expect("delete") as u64;
    }
    tx.commit().expect("commit");
    removed
}

#[test]
#[ignore = "perf: explicit execution only"]
fn perf_4703_chunked_binary_search_event_purge_beats_legacy_full_scan() {
    const TOTAL_ROWS: i64 = 30_000;
    const OLD_ROWS: i64 = 20_000;

    let legacy_db = open_state_db_in_memory().expect("legacy db");
    seed_events(&legacy_db, TOTAL_ROWS, OLD_ROWS);
    let legacy_start = Instant::now();
    let legacy_removed = legacy_on_prune_events(&legacy_db, 50_000);
    let legacy_elapsed = legacy_start.elapsed();
    assert_eq!(legacy_removed, OLD_ROWS as u64);

    let new_db = open_state_db_in_memory().expect("new db");
    seed_events(&new_db, TOTAL_ROWS, OLD_ROWS);
    let budget = PruneBudget {
        max_rows_per_tick: 5_000,
        sub_chunk_rows: 1_000,
        max_duration: Duration::from_secs(5),
    };
    let tick_start = Instant::now();
    let first_tick =
        prune_events_chunk_in(&new_db, 50_000, Some(200_000), &budget, &|| false).expect("tick 1");
    let tick_elapsed = tick_start.elapsed();

    let total_start = Instant::now();
    let mut total_removed = first_tick.removed;
    let mut ticks = 1_u32;
    let mut still_more = first_tick.has_more;
    while still_more {
        ticks += 1;
        let report = prune_events_chunk_in(&new_db, 50_000, Some(200_000), &budget, &|| false)
            .expect("tick");
        total_removed += report.removed;
        still_more = report.has_more;
    }
    let total_new_elapsed = tick_elapsed + total_start.elapsed();

    eprintln!(
        "[perf #4703 daemon_events] rows={TOTAL_ROWS} old={OLD_ROWS}: \
         legacy_O_N={legacy_elapsed:?} vs new_first_tick={tick_elapsed:?} \
         (lookups={}, total_all_{ticks}_ticks={total_new_elapsed:?}, \
         tick_speedup={:.2}x, total_speedup={:.2}x)",
        first_tick.lookups,
        legacy_elapsed.as_secs_f64() / tick_elapsed.as_secs_f64().max(1e-9),
        legacy_elapsed.as_secs_f64() / total_new_elapsed.as_secs_f64().max(1e-9),
    );

    assert_eq!(total_removed, OLD_ROWS as u64);
    assert!(
        first_tick.lookups <= 20,
        "binary search must stay O(log N) (<=20 probes), got {}",
        first_tick.lookups
    );
    assert!(
        tick_elapsed < legacy_elapsed,
        "new single idle tick ({tick_elapsed:?}) must be faster than legacy O(N) prune ({legacy_elapsed:?})"
    );
    assert!(
        total_new_elapsed < legacy_elapsed,
        "new full drain across all ticks ({total_new_elapsed:?}) must also beat legacy O(N) decode+delete ({legacy_elapsed:?})"
    );
}

#[test]
#[ignore = "perf: explicit execution only"]
fn perf_4703_bounded_unit_memory_startup_load_beats_unbounded_full_scan() {
    const TOTAL_UNITS: i64 = 40_000;
    let db = open_state_db_in_memory().expect("db");
    {
        let tx = db.unchecked_transaction().expect("tx");
        for i in 1..=TOTAL_UNITS {
            let key = format!("crate_{i}/meta_{i:06}");
            let bytes = prost_tagged_bytes(&WireUnitMemory {
                peak_rss_bytes: 32 * 1024 * 1024,
                tree_peak_rss_bytes: 64 * 1024 * 1024,
                updated_ms: i * 100,
                samples: 3,
            });
            tx.execute(
                "INSERT INTO unit_memory_history(key, value, updated_ms) VALUES(?1, ?2, ?3)",
                params![key, bytes, i * 100],
            )
            .expect("seed unit");
        }
        tx.commit().expect("commit");
    }

    let legacy_start = Instant::now();
    let all = load_all_in(&db).expect("load_all_in");
    let legacy_elapsed = legacy_start.elapsed();
    assert_eq!(all.len(), TOTAL_UNITS as usize);

    let new_start = Instant::now();
    let bounded = load_recent_in(&db, MAX_IN_MEMORY_UNITS).expect("load_recent_in");
    let new_elapsed = new_start.elapsed();
    assert_eq!(bounded.len(), MAX_IN_MEMORY_UNITS);

    eprintln!(
        "[perf #4703 unit_memory_history] rows={TOTAL_UNITS}: \
         legacy_load_all={legacy_elapsed:?} vs bounded_load_recent({MAX_IN_MEMORY_UNITS})={new_elapsed:?} \
         (speedup={:.2}x)",
        legacy_elapsed.as_secs_f64() / new_elapsed.as_secs_f64().max(1e-9),
    );

    assert!(
        new_elapsed < legacy_elapsed,
        "bounded startup load ({new_elapsed:?}) must beat full-table load ({legacy_elapsed:?})"
    );
}
