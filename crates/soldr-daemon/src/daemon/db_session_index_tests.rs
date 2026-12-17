//! soldr#4354: per-session event reads go through `daemon_events.session_id`.

use super::*;

fn event(session: Option<u64>, kind: EventKind, ts_ms: i64, duration_us: Option<u64>) -> Event {
    Event {
        ts_ms,
        session_id: session,
        kind,
        crate_name: Some(format!("crate_{ts_ms}")),
        duration_us,
        target_dir: None,
        exit_code: None,
    }
}

fn store() -> (kernal_api::fs::TemporaryDirectory, DbPath<EventsDomain>) {
    let dir = kernal_api::fs::TemporaryDirectory::new().expect("tempdir");
    let path = DbPath::<EventsDomain>::new(dir.path().join("events.sqlite3"));
    ensure_events_initialized(&path).expect("init");
    (dir, path)
}

#[test]
fn session_reads_never_decode_other_sessions_rows() {
    let (_dir, path) = store();
    append_event(&path, &event(Some(7), EventKind::CompileEnd, 1, Some(10))).expect("append");
    append_event(&path, &event(Some(7), EventKind::CompileEnd, 2, Some(30))).expect("append");
    let db = open_events_handle(&path).expect("open");
    // A row of another session that is not even decodable: a full-table scan
    // would fail on it, the indexed read never touches it.
    db.execute(
        "INSERT INTO daemon_events(key, value, session_id) VALUES(?1, ?2, ?3)",
        params![1_000_000_i64, vec![0xffu8, 0xff, 0xff], 8_i64],
    )
    .expect("insert foreign row");

    let events = list_events_for_session_in(&db, 7).expect("list");
    assert_eq!(events.iter().map(|e| e.ts_ms).collect::<Vec<_>>(), [1, 2]);
    assert_eq!(
        aggregate_session_in(&db, 7).expect("aggregate"),
        (2, Some(30), Some("crate_2".to_string()))
    );
    let indexed: i64 = db
        .query_row(
            "SELECT COUNT(*) FROM daemon_events WHERE session_id = 7",
            [],
            |row| row.get(0),
        )
        .expect("count");
    assert_eq!(indexed, 2);
}

#[test]
fn legacy_unindexed_rows_are_read_then_backfilled() {
    let (_dir, path) = store();
    let db = open_events_handle(&path).expect("open");
    // Rows as an older binary writes them: no session_id column value.
    for (key, ev) in [
        (1_i64, event(Some(5), EventKind::CompileEnd, 1, Some(4))),
        (2, event(Some(6), EventKind::CompileEnd, 2, Some(9))),
        (3, event(None, EventKind::SessionStart, 3, None)),
    ] {
        db.execute(
            "INSERT INTO daemon_events(key, value) VALUES(?1, ?2)",
            params![key, prost_tagged_bytes(&wire::event_to_wire(&ev))],
        )
        .expect("legacy insert");
    }
    assert_eq!(list_events_for_session_in(&db, 5).expect("list").len(), 1);

    assert_eq!(backfill_event_sessions(&path).expect("backfill"), 3);
    assert_eq!(backfill_event_sessions(&path).expect("idempotent"), 0);
    let unindexed: i64 = db
        .query_row(
            "SELECT COUNT(*) FROM daemon_events WHERE session_id IS NULL",
            [],
            |row| row.get(0),
        )
        .expect("count");
    assert_eq!(unindexed, 0);
    assert_eq!(
        list_events_for_session_in(&db, 5).expect("list")[0].ts_ms,
        1
    );
    assert_eq!(
        list_events_for_session_in(&db, 6).expect("list")[0].ts_ms,
        2
    );
}

#[test]
fn a_store_without_the_column_is_migrated_on_open() {
    let dir = kernal_api::fs::TemporaryDirectory::new().expect("tempdir");
    let path = DbPath::<EventsDomain>::new(dir.path().join("events.sqlite3"));
    {
        let conn = crate::cache_lib::sqlite_open::open_read_write(
            path.as_path(),
            crate::cache_lib::sqlite_open::DEFAULT_BUSY_TIMEOUT,
        )
        .expect("raw open");
        conn.execute_batch(
            "CREATE TABLE daemon_events (key INTEGER PRIMARY KEY, value BLOB NOT NULL);",
        )
        .expect("old schema");
    }
    append_event(&path, &event(Some(3), EventKind::CompileEnd, 1, Some(1))).expect("append");
    let db = open_events_handle(&path).expect("reopen");
    assert_eq!(list_events_for_session_in(&db, 3).expect("list").len(), 1);
}

#[test]
fn prune_events_older_than_is_chunk_bounded_for_large_tables() {
    let (_dir, path) = store();
    let db = open_events_handle(&path).expect("open");
    let old_bytes = prost_tagged_bytes(&wire::event_to_wire(&event(
        Some(1),
        EventKind::CompileEnd,
        1_000,
        Some(10),
    )));
    let new_bytes = prost_tagged_bytes(&wire::event_to_wire(&event(
        Some(2),
        EventKind::CompileEnd,
        10_000,
        Some(10),
    )));
    db.write_txn(crate::cache_lib::sqlite_open::DEFAULT_BUSY_TIMEOUT, |tx| {
        for id in 1..=21_000_i64 {
            let (bytes, sess) = if id <= 15_000 {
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
    drop(db);

    let removed_first_tick = prune_events_older_than(&path, 5_000).expect("prune tick 1");
    assert!(
        removed_first_tick > 0 && removed_first_tick <= 5_000,
        "one prune tick must delete in bounded chunks (<= 5_000 rows), got {removed_first_tick}"
    );
}
