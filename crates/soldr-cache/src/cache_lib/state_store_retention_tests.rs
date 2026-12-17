//! RED -> GREEN unit tests for `TableRetentionSpec` CI guard and SQLite
//! incremental/legacy page reclamation (soldr#4703).

use super::*;

use crate::cache_lib::state_store_retention::validate_table_retention_against;

#[test]
fn all_production_tables_have_retention_specs() {
    let builds = open_builds_db_in_memory().expect("open in-memory builds db");
    if let Err(errors) =
        validate_table_retention_against(&builds, "builds.sqlite3", BUILDS_RETENTION_SPECS)
    {
        panic!(
            "builds.sqlite3 retention guard failed:\n  {}",
            errors.join("\n  ")
        );
    }

    let events = open_events_db_in_memory().expect("open in-memory events db");
    if let Err(errors) =
        validate_table_retention_against(&events, "events.sqlite3", EVENTS_RETENTION_SPECS)
    {
        panic!(
            "events.sqlite3 retention guard failed:\n  {}",
            errors.join("\n  ")
        );
    }

    let targets = open_targets_db_in_memory().expect("open in-memory targets db");
    if let Err(errors) =
        validate_table_retention_against(&targets, "targets.sqlite3", TARGETS_RETENTION_SPECS)
    {
        panic!(
            "targets.sqlite3 retention guard failed:\n  {}",
            errors.join("\n  ")
        );
    }

    let cook = open_cook_db_in_memory().expect("open in-memory cook db");
    if let Err(errors) =
        validate_table_retention_against(&cook, "cook.sqlite3", COOK_RETENTION_SPECS)
    {
        panic!(
            "cook.sqlite3 retention guard failed:\n  {}",
            errors.join("\n  ")
        );
    }

    let cli_state = open_cli_state_db_in_memory().expect("open in-memory state db");
    if let Err(errors) = validate_table_retention(&cli_state) {
        panic!(
            "state.sqlite3 retention guard failed:\n  {}",
            errors.join("\n  ")
        );
    }
}

#[test]
fn unregistered_table_fails_retention_guard() {
    let db = open_events_db_in_memory().expect("open in-memory events db");
    db.execute_batch("CREATE TABLE foo (id INTEGER PRIMARY KEY, payload BLOB NOT NULL);")
        .expect("create unregistered table");
    let errors = validate_table_retention_against(&db, "events.sqlite3", EVENTS_RETENTION_SPECS)
        .expect_err("an unregistered table must fail the TableRetentionSpec CI guard");
    assert!(
        errors.iter().any(|message| message.contains("foo")),
        "expected error naming unregistered table `foo`, got: {errors:?}"
    );
}

#[test]
fn incremental_vacuum_shrinks_bloated_state_db_after_chunked_deletion() {
    let dir = kernal_api::fs::TemporaryDirectory::new().expect("tempdir");
    let db_path = dir.path().join("events.sqlite3");
    let db = open_events_db(&db_path).expect("open fresh db");

    // Seed ~4 MiB of payload across 1,024 rows so SQLite allocates >1,000 pages.
    let payload = vec![0xABu8; 4096];
    db.write_txn(REQUIRED_BUSY_TIMEOUT, |tx| {
        for id in 1..=1024_i64 {
            tx.execute(
                "INSERT INTO daemon_events(key, value, session_id) VALUES(?1, ?2, ?3)",
                rusqlite::params![id, &payload, 1_i64],
            )?;
        }
        Ok(())
    })
    .expect("seed events");
    let _: i32 = db
        .query_row("PRAGMA wal_checkpoint(TRUNCATE)", [], |row| row.get(0))
        .expect("checkpoint after seed");
    let bloated_size = std::fs::metadata(&db_path).expect("bloated meta").len();
    assert!(
        bloated_size > 2 * 1024 * 1024,
        "expected bloated DB > 2 MiB, got {bloated_size}"
    );

    // Delete 90% of rows in chunks, then run idle incremental vacuum passes.
    for _ in 0..5 {
        let deleted = db
            .execute(
                "DELETE FROM daemon_events WHERE key IN (
                     SELECT key FROM daemon_events WHERE key <= 920 ORDER BY key ASC LIMIT 250
                 )",
                [],
            )
            .expect("chunk delete");
        if deleted == 0 {
            break;
        }
    }

    let mut total_reclaimed_pages = 0_u64;
    for _ in 0..8 {
        let report = reclaim_state_db_pages_in(&db, &|| false).expect("reclaim");
        assert_eq!(report.auto_vacuum_mode, 2);
        assert!(!report.full_vacuum_ran);
        total_reclaimed_pages += report.pages_reclaimed;
        if report.freelist_after_pages == 0 {
            break;
        }
    }
    assert!(
        total_reclaimed_pages > 500,
        "expected >500 pages reclaimed, got {total_reclaimed_pages}"
    );
    let _: i32 = db
        .query_row("PRAGMA wal_checkpoint(TRUNCATE)", [], |row| row.get(0))
        .expect("checkpoint after reclaim");
    let shrunk_size = std::fs::metadata(&db_path).expect("shrunk meta").len();
    assert!(
        shrunk_size < bloated_size / 2,
        "expected DB to shrink by >50% after incremental_vacuum: before={bloated_size} after={shrunk_size}"
    );
}

#[test]
fn legacy_auto_vacuum_zero_db_vacuums_when_freelist_exceeds_threshold() {
    let dir = kernal_api::fs::TemporaryDirectory::new().expect("tempdir");
    let db_path = dir.path().join("events.sqlite3");

    // Create a legacy DB explicitly with auto_vacuum = 0 (NONE).
    {
        let raw = crate::cache_lib::sqlite_open::open_read_write(
            &db_path,
            std::time::Duration::from_secs(5),
        )
        .expect("raw open");
        raw.execute_batch(
            "PRAGMA auto_vacuum = NONE;
             CREATE TABLE daemon_events (key INTEGER PRIMARY KEY, value BLOB NOT NULL);",
        )
        .expect("legacy schema");
    }

    let db = open_events_db(&db_path).expect("open legacy db");
    let mode_before: i64 = db
        .query_row("PRAGMA auto_vacuum", [], |row| row.get(0))
        .expect("auto_vacuum before");
    assert_eq!(mode_before, 0, "existing legacy DB starts at auto_vacuum=0");

    let payload = vec![0xCDu8; 4096];
    db.write_txn(REQUIRED_BUSY_TIMEOUT, |tx| {
        for id in 1..=256_i64 {
            tx.execute(
                "INSERT INTO daemon_events(key, value, session_id) VALUES(?1, ?2, ?3)",
                rusqlite::params![id, &payload, 1_i64],
            )?;
        }
        Ok(())
    })
    .expect("seed");
    db.execute("DELETE FROM daemon_events WHERE key <= 240", [])
        .expect("delete");

    // Threshold 256 KiB triggers one-time legacy migration to INCREMENTAL + VACUUM.
    let report =
        reclaim_state_db_pages_with_limits(&db, 256, 256 * 1024, &|| false).expect("legacy vacuum");
    assert!(
        report.full_vacuum_ran,
        "expected one-time VACUUM on legacy DB"
    );
    assert_eq!(
        report.auto_vacuum_mode, 2,
        "DB must now be auto_vacuum=INCREMENTAL"
    );
    assert_eq!(report.freelist_after_pages, 0);
}

#[test]
fn reclaim_pages_preserves_domain_isolation_without_polluting_non_events_db() {
    let dir = kernal_api::fs::TemporaryDirectory::new().expect("tempdir");
    let builds_path = DbPath::<BuildsDomain>::new(dir.path().join("builds.sqlite3"));
    let _db = open_db(&builds_path).expect("init builds");
    let _report = reclaim_pages(&builds_path, &|| false).expect("reclaim builds");

    let ro = sqlite_open::open_read_only(builds_path.as_path(), REQUIRED_BUSY_TIMEOUT)
        .expect("open builds ro");
    let uv: i32 = ro
        .query_row("PRAGMA user_version", [], |row| row.get(0))
        .expect("read user_version");
    let mask = SchemaVersionMask::from_pragma(uv);
    assert!(mask.contains(SchemaVersionMask::BUILDS));
    assert!(
        !mask.contains(SchemaVersionMask::EVENTS),
        "reclaim_pages::<BuildsDomain> must not inject EVENTS_SCHEMA_BIT"
    );
}
