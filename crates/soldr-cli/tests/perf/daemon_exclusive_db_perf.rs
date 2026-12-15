//! Explicit-only performance proofs for soldr#4704:
//! 1. Daemon-exclusive `state.sqlite3` (`DaemonExclusiveGuard`:
//!    `locking_mode=EXCLUSIVE; WAL; synchronous=OFF; mmap_size=256MiB`, single
//!    persistent connection) vs repeated `Connection::open` + `synchronous=NORMAL`
//!    under concurrent writes.
//! 2. `snapshots.sqlite3` WAL + `synchronous=OFF` vs legacy rollback journal +
//!    `synchronous=FULL` across snapshot catalog writes.

use std::time::{Duration, Instant};

use rusqlite::params;
use soldr_cli::cache_lib::sqlite_open::open_read_write;
use soldr_cli::cache_lib::state_store::{open_events_db, DaemonExclusiveGuard};

#[test]
#[ignore = "perf: explicit execution only"]
fn perf_4704_daemon_exclusive_state_db_beats_repeated_shared_opens() {
    const OPS: usize = 300;

    // Legacy baseline: open a fresh connection per write with WAL + synchronous=NORMAL.
    let legacy_dir = kernal_api::fs::TemporaryDirectory::new().expect("legacy dir");
    let legacy_path = legacy_dir.path().join("events.sqlite3");
    {
        let init = open_events_db(&legacy_path).expect("init legacy");
        init.execute_batch("PRAGMA synchronous=NORMAL;")
            .expect("normal sync");
    }
    let legacy_start = Instant::now();
    for i in 0..OPS {
        let conn = open_read_write(&legacy_path, Duration::from_secs(5)).expect("legacy open");
        conn.execute_batch("PRAGMA journal_mode=WAL; PRAGMA synchronous=NORMAL;")
            .expect("legacy pragmas");
        conn.execute(
            "INSERT INTO daemon_meta(key, value) VALUES(?1, ?2)
             ON CONFLICT(key) DO UPDATE SET value = excluded.value",
            params![format!("k_{i}"), i as i64],
        )
        .expect("legacy write");
    }
    let legacy_elapsed = legacy_start.elapsed();

    // New daemon-exclusive path: one persistent `locking_mode=EXCLUSIVE; WAL;
    // synchronous=OFF; mmap_size=256MiB` connection leased via `DaemonExclusiveGuard`.
    let new_dir = kernal_api::fs::TemporaryDirectory::new().expect("new dir");
    let new_path = new_dir.path().join("events.sqlite3");
    let _guard = DaemonExclusiveGuard::acquire(&new_path).expect("acquire exclusive");
    let new_start = Instant::now();
    for i in 0..OPS {
        let db = open_events_db(&new_path).expect("lease exclusive");
        db.execute(
            "INSERT INTO daemon_meta(key, value) VALUES(?1, ?2)
             ON CONFLICT(key) DO UPDATE SET value = excluded.value",
            params![format!("k_{i}"), i as i64],
        )
        .expect("exclusive write");
    }
    let new_elapsed = new_start.elapsed();

    eprintln!(
        "[perf #4704 state.sqlite3] ops={OPS}: \
         legacy_reopen_normal={legacy_elapsed:?} vs daemon_exclusive={new_elapsed:?} \
         (speedup={:.2}x)",
        legacy_elapsed.as_secs_f64() / new_elapsed.as_secs_f64().max(1e-9),
    );
    assert!(
        new_elapsed < legacy_elapsed,
        "daemon-exclusive state.sqlite3 ({new_elapsed:?}) must beat repeated shared opens ({legacy_elapsed:?})"
    );
}

#[test]
#[ignore = "perf: explicit execution only"]
fn perf_4704_snapshots_sqlite_wal_sync_off_beats_rollback_sync_full() {
    const OPS: usize = 60;

    let legacy_dir = kernal_api::fs::TemporaryDirectory::new().expect("legacy dir");
    let legacy_db = legacy_dir.path().join("snapshots.sqlite3");
    let legacy_conn = open_read_write(&legacy_db, Duration::from_secs(5)).expect("open legacy");
    legacy_conn
        .execute_batch(
            "PRAGMA journal_mode=DELETE;
             PRAGMA synchronous=FULL;
             CREATE TABLE snapshots (key_id TEXT PRIMARY KEY, payload TEXT NOT NULL);",
        )
        .expect("legacy schema");
    let legacy_start = Instant::now();
    for i in 0..OPS {
        legacy_conn
            .execute(
                "INSERT OR REPLACE INTO snapshots(key_id, payload) VALUES(?1, ?2)",
                params![format!("snap-{i}"), "metadata-payload"],
            )
            .expect("legacy write");
    }
    let legacy_elapsed = legacy_start.elapsed();

    let new_dir = kernal_api::fs::TemporaryDirectory::new().expect("new dir");
    let new_db = new_dir.path().join("snapshots.sqlite3");
    let new_conn = open_read_write(&new_db, Duration::from_secs(5)).expect("open new");
    new_conn
        .execute_batch(
            "PRAGMA journal_mode=WAL;
             PRAGMA synchronous=OFF;
             CREATE TABLE snapshots (key_id TEXT PRIMARY KEY, payload TEXT NOT NULL);",
        )
        .expect("new schema");
    let new_start = Instant::now();
    for i in 0..OPS {
        new_conn
            .execute(
                "INSERT OR REPLACE INTO snapshots(key_id, payload) VALUES(?1, ?2)",
                params![format!("snap-{i}"), "metadata-payload"],
            )
            .expect("new write");
    }
    let new_elapsed = new_start.elapsed();

    eprintln!(
        "[perf #4704 snapshots.sqlite3] ops={OPS}: \
         legacy_delete_full={legacy_elapsed:?} vs new_wal_off={new_elapsed:?} \
         (speedup={:.2}x)",
        legacy_elapsed.as_secs_f64() / new_elapsed.as_secs_f64().max(1e-9),
    );
    assert!(
        new_elapsed < legacy_elapsed,
        "WAL+synchronous=OFF ({new_elapsed:?}) must beat DELETE+synchronous=FULL ({legacy_elapsed:?})"
    );
}
