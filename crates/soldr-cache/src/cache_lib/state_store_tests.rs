use super::*;

#[test]
fn open_creates_domain_schemas_and_counts() {
    let dir = kernal_api::fs::TemporaryDirectory::new().expect("tempdir");
    let before = state_db_open_count();

    let builds =
        open_builds_db(&dir.path().join("nested").join("builds.sqlite3")).expect("open builds");
    assert_eq!(state_db_open_count(), before + 1);
    let count: i64 = builds
        .query_row("SELECT COUNT(*) FROM daemon_builds", [], |row| row.get(0))
        .expect("daemon_builds");
    assert_eq!(count, 0);

    let events =
        open_events_db(&dir.path().join("nested").join("events.sqlite3")).expect("open events");
    for table in ["daemon_events", "daemon_meta"] {
        let count: i64 = events
            .query_row(&format!("SELECT COUNT(*) FROM {table}"), [], |row| {
                row.get(0)
            })
            .expect(table);
        assert_eq!(count, 0, "{table} should exist and be empty");
    }

    let targets =
        open_targets_db(&dir.path().join("nested").join("targets.sqlite3")).expect("open targets");
    for table in [
        "target_registry_targets",
        "target_inventory",
        "private_soldr_roots",
    ] {
        let count: i64 = targets
            .query_row(&format!("SELECT COUNT(*) FROM {table}"), [], |row| {
                row.get(0)
            })
            .expect(table);
        assert_eq!(count, 0, "{table} should exist and be empty");
    }

    let cook = open_cook_db(&dir.path().join("nested").join("cook.sqlite3")).expect("open cook");
    let count: i64 = cook
        .query_row("SELECT COUNT(*) FROM cook_index_v2", [], |row| row.get(0))
        .expect("cook_index_v2");
    assert_eq!(count, 0);

    let cli_state = open_cli_state_db(&dir.path().join("nested").join("state.sqlite3"))
        .expect("open cli state");
    for table in ["cargo_debug_default_warning_repos", "meta"] {
        let count: i64 = cli_state
            .query_row(&format!("SELECT COUNT(*) FROM {table}"), [], |row| {
                row.get(0)
            })
            .expect(table);
        assert_eq!(count, 0, "{table} should exist and be empty");
    }
}

#[test]
fn concurrent_reader_and_writer_handles_coexist() {
    // The property redb could not give us: two live handles on one
    // file, reads served while another handle writes.
    let dir = kernal_api::fs::TemporaryDirectory::new().expect("tempdir");
    let db_path = dir.path().join("targets.sqlite3");
    let writer = open_targets_db(&db_path).expect("writer");
    let reader = open_targets_db(&db_path).expect("reader");
    writer
        .execute(
            "INSERT INTO target_registry_targets(key, value) VALUES(?1, ?2)",
            rusqlite::params!["/some/target", 42_i64],
        )
        .expect("write");
    let value: i64 = reader
        .query_row(
            "SELECT value FROM target_registry_targets WHERE key = ?1",
            ["/some/target"],
            |row| row.get(0),
        )
        .expect("read while writer handle is live");
    assert_eq!(value, 42);
}

#[test]
fn legacy_redb_sibling_is_removed_once() {
    let dir = kernal_api::fs::TemporaryDirectory::new().expect("tempdir");
    let legacy = dir.path().join("state.redb");
    std::fs::write(&legacy, b"old redb bytes").expect("seed legacy");
    let db_path = dir.path().join("state.sqlite3");
    let _handle = open_state_db(&db_path).expect("open");
    assert!(
        !legacy.exists(),
        "legacy redb store must be deleted on first sqlite open"
    );
}

#[test]
fn is_busy_matches_database_busy_and_locked_only() {
    let busy = rusqlite::Error::SqliteFailure(
        rusqlite::ffi::Error {
            code: rusqlite::ErrorCode::DatabaseBusy,
            extended_code: 517,
        },
        None,
    );
    let locked = rusqlite::Error::SqliteFailure(
        rusqlite::ffi::Error {
            code: rusqlite::ErrorCode::DatabaseLocked,
            extended_code: 6,
        },
        None,
    );
    let other = rusqlite::Error::SqliteFailure(
        rusqlite::ffi::Error {
            code: rusqlite::ErrorCode::PermissionDenied,
            extended_code: 3,
        },
        None,
    );
    assert!(is_busy(&busy));
    assert!(is_busy(&locked));
    assert!(!is_busy(&other));
    assert!(!is_busy(&rusqlite::Error::QueryReturnedNoRows));
}

#[test]
fn describe_sqlite_error_names_busy_snapshot() {
    // soldr#3288: 517 (SQLITE_BUSY | 2<<8) is the instant, unwaitable
    // WAL-upgrade conflict; discarding it made this take a source
    // dive instead of a two-minute log read.
    let error = rusqlite::Error::SqliteFailure(
        rusqlite::ffi::Error {
            code: rusqlite::ErrorCode::DatabaseBusy,
            extended_code: 517,
        },
        None,
    );
    let text = describe_sqlite_error(&error);
    assert!(text.contains("517"), "{text}");
    assert!(text.contains("SQLITE_BUSY_SNAPSHOT"), "{text}");

    // Plain SQLITE_BUSY (5) must not be misnamed as the snapshot variant.
    let plain_busy = rusqlite::Error::SqliteFailure(
        rusqlite::ffi::Error {
            code: rusqlite::ErrorCode::DatabaseBusy,
            extended_code: 5,
        },
        None,
    );
    let plain_text = describe_sqlite_error(&plain_busy);
    assert!(plain_text.contains("SQLITE_BUSY"), "{plain_text}");
    assert!(!plain_text.contains("SQLITE_BUSY_SNAPSHOT"), "{plain_text}");
}

/// RED -> GREEN for soldr#3288/#3290: deterministically reproduces the
/// WAL-upgrade conflict rather than relying on volume or timing races.
///
/// `a` opens a transaction and reads (the shape every real read-then-write
/// site on this store has). While `a`'s transaction is still open, `b`
/// tries an autocommit write on a second handle to the same file.
///
/// * Under the old `BEGIN DEFERRED` default, `a`'s `BEGIN` takes no
///   lock, so `b`'s write proceeds and commits immediately — the
///   `recv_timeout` below returns `Ok` right away, and `a`'s later
///   write, which has to upgrade a now-stale read snapshot, fails with
///   `SQLITE_BUSY_SNAPSHOT` (rendered by rusqlite as "database is
///   locked", indistinguishable from a real timeout).
/// * Under `BEGIN IMMEDIATE` (this module's fix), `a`'s `BEGIN` takes
///   the write lock up front, so `b`'s write blocks behind it —
///   `recv_timeout` below times out — and `a`'s write and commit
///   succeed without contention. `b` then unblocks and succeeds too,
///   comfortably inside its own 5 s busy timeout.
#[test]
fn immediate_transaction_avoids_snapshot_busy_on_upgrade() {
    use std::sync::mpsc;
    use std::time::Duration;

    let dir = kernal_api::fs::TemporaryDirectory::new().expect("tempdir");
    let db_path = dir.path().join("events.sqlite3");

    let a = open_events_db(&db_path).expect("open a");
    let b = open_events_db(&db_path).expect("open b");

    let (done_tx, done_rx) = mpsc::channel();
    let mut writer_b_handle = None;
    let mut b_finished_early = false;
    let mut b_opt = Some(b);
    a.write_txn(REQUIRED_BUSY_TIMEOUT, |tx| {
        let _seen: i64 = tx
            .query_row("SELECT COUNT(*) FROM daemon_meta", [], |row| row.get(0))
            .expect("a's read, pinning a snapshot under the deferred-era shape");

        if let Some(b_conn) = b_opt.take() {
            let done_tx = done_tx.clone();
            writer_b_handle = Some(std::thread::spawn(move || {
                b_conn
                    .execute(
                        "INSERT INTO daemon_meta(key, value) VALUES(?1, ?2)",
                        rusqlite::params!["from-b", 2_i64],
                    )
                    .expect("b's autocommit write must eventually succeed");
                let _ = done_tx.send(());
            }));
        }

        // Give `b` ample time to commit if it can. Under BEGIN DEFERRED it can
        // (a holds no lock), so this returns early; under BEGIN IMMEDIATE b
        // is blocked behind a's write lock and this times out.
        b_finished_early = done_rx.recv_timeout(Duration::from_millis(400)).is_ok();

        // Attempt a's write *before* asserting on `b`, so that a regression
        // fails with the real production symptom — the exact error soldr#3288
        // hit in CI, extended code included — rather than a proxy assertion.
        if let Err(error) = tx.execute(
            "INSERT INTO daemon_meta(key, value) VALUES(?1, ?2)",
            rusqlite::params!["from-a", 1_i64],
        ) {
            panic!(
                "a's read-then-write upgrade failed: {} — this is soldr#3288's \
                 `database is locked` (b committed while a's transaction was open, \
                 the BEGIN DEFERRED shape)",
                describe_sqlite_error(&error)
            );
        }
        Ok(())
    })
    .expect("a commits");
    let writer_b = writer_b_handle.expect("writer_b spawned");
    assert!(
        !b_finished_early,
        "b's write must block behind a's still-open transaction under BEGIN IMMEDIATE"
    );

    writer_b.join().expect("b's thread must not panic");

    let count: i64 = a
        .query_row("SELECT COUNT(*) FROM daemon_meta", [], |row| row.get(0))
        .expect("count rows");
    assert_eq!(count, 2, "both a's and b's rows must be present");
}

#[test]
fn fresh_state_db_enables_incremental_auto_vacuum() {
    let dir = kernal_api::fs::TemporaryDirectory::new().expect("tempdir");
    let db_path = dir.path().join("state.sqlite3");
    let handle = open_state_db(&db_path).expect("open");
    let mode: i64 = handle
        .query_row("PRAGMA auto_vacuum", [], |row| row.get(0))
        .expect("pragma auto_vacuum");
    assert_eq!(
        mode, 2,
        "fresh state.sqlite3 must enable PRAGMA auto_vacuum = INCREMENTAL (2)"
    );
}

/// RED -> GREEN for soldr#4684: concurrent cold opens on a brand-new
/// `state.sqlite3` (e.g. daemon startup racing `TargetRegistry::open`
/// against `UnitMemoryHistory::load_stored` or `EventBatcher`) must never
/// fail with `SQLITE_BUSY` while transitioning journal_mode=WAL and
/// creating the initial schema.
#[test]
fn concurrent_cold_opens_on_fresh_store_never_fail_with_sqlite_busy() {
    use std::sync::Arc;

    const ROUNDS: usize = 8;
    const THREADS: usize = 12;

    for round in 0..ROUNDS {
        let dir = kernal_api::fs::TemporaryDirectory::new().expect("tempdir");
        let db_path = dir.path().join("targets.sqlite3");
        let barrier = Arc::new(crate::platform::wait::Barrier::new(THREADS));
        let mut handles = Vec::with_capacity(THREADS);
        for thread_idx in 0..THREADS {
            let db_path = db_path.clone();
            let barrier = Arc::clone(&barrier);
            handles.push(std::thread::spawn(move || {
                barrier
                    .wait_for(crate::platform::wait::HELPER_JOIN)
                    .expect("barrier wait");
                open_targets_db(&db_path).map_err(|error| (round, thread_idx, error))
            }));
        }
        for handle in handles {
            match crate::platform::wait::join_for(handle, crate::platform::wait::HELPER_JOIN)
                .expect("opener thread must join within budget")
            {
                Ok(_db) => {}
                Err((round, thread_idx, error)) => {
                    panic!(
                        "concurrent cold open failed (round {round}, thread {thread_idx}): {error}"
                    );
                }
            }
        }
    }
}

#[test]
fn split_domain_stores_operate_concurrently_without_cross_domain_blocking() {
    let dir = kernal_api::fs::TemporaryDirectory::new().expect("tempdir");
    let builds_path = dir.path().join("builds.sqlite3");
    let events_path = dir.path().join("events.sqlite3");
    let targets_path = dir.path().join("targets.sqlite3");
    let cook_path = dir.path().join("cook.sqlite3");
    let cli_state_path = dir.path().join("state.sqlite3");

    // Hold an active write transaction on `events.sqlite3` and prove that
    // `builds.sqlite3`, `targets.sqlite3`, `cook.sqlite3`, `state.sqlite3`,
    // AND a concurrent WAL reader on `events.sqlite3` all proceed without
    // blocking or returning SQLITE_BUSY.
    let events_writer = open_events_db(&events_path).expect("open events writer");
    let events_reader = open_events_db(&events_path).expect("open events reader");
    events_writer
        .write_txn(REQUIRED_BUSY_TIMEOUT, |events_tx| {
            events_tx
                .execute(
                    "INSERT INTO daemon_meta(key, value) VALUES('next_event_id', 10)",
                    [],
                )
                .expect("write events in tx");

            // WAL reader on events.sqlite3 is never blocked by an open writer tx.
            let _: i64 = events_reader
                .query_row("SELECT COUNT(*) FROM daemon_events", [], |row| row.get(0))
                .expect("concurrent WAL read on events.sqlite3");

            // Independent domain writers never block on events.sqlite3's write tx,
            // and every shared state DB runs in `locking_mode = normal` (soldr#5085).
            let assert_normal_locking = |db: &sqlite_open::WalReadWriteConn| {
                let mode: String = db
                    .query_row("PRAGMA locking_mode", [], |row| row.get(0))
                    .expect("query locking_mode");
                assert_eq!(mode.to_ascii_lowercase(), "normal");
            };
            assert_normal_locking(&events_writer);

            let builds = open_builds_db_best_effort(&builds_path).expect("builds unblocked");
            assert_normal_locking(&builds);
            builds
                .execute(
                    "INSERT INTO daemon_builds(key, value, started_at_ms) VALUES(?1, ?2, ?3)",
                    rusqlite::params![1_i64, b"build".as_slice(), 1_000_i64],
                )
                .expect("builds write unblocked while events write tx is open");

            let targets = open_targets_db_best_effort(&targets_path).expect("targets unblocked");
            assert_normal_locking(&targets);
            targets
                .execute(
                    "INSERT INTO target_registry_targets(key, value) VALUES(?1, ?2)",
                    rusqlite::params!["/work/target", 123_i64],
                )
                .expect("targets write unblocked");

            let cook = open_cook_db(&cook_path).expect("cook unblocked");
            assert_normal_locking(&cook);
            cook.execute(
                "INSERT INTO cook_index_v2(key, value) VALUES(?1, ?2)",
                rusqlite::params![b"k".as_slice(), b"v".as_slice()],
            )
            .expect("cook write unblocked");

            let cli = open_cli_state_db(&cli_state_path).expect("cli state unblocked");
            assert_normal_locking(&cli);
            cli.execute(
                "INSERT INTO meta(key, value) VALUES(?1, ?2)",
                rusqlite::params!["schema", 1_i64],
            )
            .expect("cli state write unblocked");

            Ok(())
        })
        .expect("commit events tx");
}

#[test]
fn state_store_skips_ddl_on_already_initialized_open_and_recovers_corrupt_db() {
    let dir = kernal_api::fs::TemporaryDirectory::new().expect("tempdir");
    let targets_path = dir.path().join("targets.sqlite3");

    // Initialize once.
    {
        let db = open_targets_db(&targets_path).expect("initial open");
        let uv: i32 = db
            .query_row("PRAGMA user_version", [], |row| row.get(0))
            .expect("user_version");
        assert_eq!(
            uv,
            SchemaVersionMask::default()
                .with(SchemaVersionMask::TARGETS)
                .to_pragma()
        );
    }

    // Hold a BEGIN IMMEDIATE write transaction on one handle; a second opener
    // on the already-initialized DB must succeed immediately without DDL write
    // contention (soldr#5081).
    {
        let writer = open_targets_db(&targets_path).expect("writer");
        writer
            .write_txn(REQUIRED_BUSY_TIMEOUT, |_tx| {
                let reader = open_targets_db_best_effort(&targets_path)
                    .expect("reopen initialized DB must not require DDL write lock");
                let count: i64 = reader
                    .query_row("SELECT COUNT(*) FROM target_registry_targets", [], |r| {
                        r.get(0)
                    })
                    .expect("read while writer holds lock");
                assert_eq!(count, 0);
                Ok(())
            })
            .expect("hold write lock");
    }

    // Overwrite targets.sqlite3 with garbage; open_targets_db must quarantine
    // and recreate automatically (soldr#5084).
    std::fs::write(&targets_path, b"corrupted-by-power-loss").expect("corrupt db");
    let recovered = open_targets_db(&targets_path).expect("recover corrupt targets.sqlite3");
    recovered
        .execute(
            "INSERT INTO target_registry_targets(key, value) VALUES(?1, ?2)",
            rusqlite::params!["/recovered", 1_i64],
        )
        .expect("write recovered DB");
}

#[test]
fn fresh_targets_and_cook_dbs_migrate_rows_from_legacy_state_sqlite() {
    let dir = kernal_api::fs::TemporaryDirectory::new().expect("tempdir");
    let legacy_path = dir.path().join("state.sqlite3");
    {
        let raw = sqlite_open::open_read_write(&legacy_path, Duration::from_secs(5))
            .expect("open legacy");
        ensure_targets_schema(&raw).expect("targets tables in legacy");
        ensure_cook_schema(&raw).expect("cook table in legacy");
        raw.execute(
            "INSERT INTO target_registry_targets(key, value) VALUES(?1, ?2)",
            rusqlite::params!["/legacy/target", 77_i64],
        )
        .expect("seed legacy target");
        raw.execute(
            "INSERT INTO cook_index_v2(key, value) VALUES(?1, ?2)",
            rusqlite::params![b"legacy-key".as_slice(), b"legacy-val".as_slice()],
        )
        .expect("seed legacy cook");
    }

    let targets = open_targets_db(&dir.path().join("targets.sqlite3")).expect("open targets");
    let val: i64 = targets
        .query_row(
            "SELECT value FROM target_registry_targets WHERE key = '/legacy/target'",
            [],
            |row| row.get(0),
        )
        .expect("migrated target row");
    assert_eq!(val, 77);

    let cook = open_cook_db(&dir.path().join("cook.sqlite3")).expect("open cook");
    let cook_val: Vec<u8> = cook
        .query_row(
            "SELECT value FROM cook_index_v2 WHERE key = ?1",
            rusqlite::params![b"legacy-key".as_slice()],
            |row| row.get(0),
        )
        .expect("migrated cook row");
    assert_eq!(cook_val, b"legacy-val");
}

#[test]
fn multi_domain_shared_path_converges_without_ddl_ping_pong_and_uses_normal_locking() {
    let dir = kernal_api::fs::TemporaryDirectory::new().expect("tempdir");

    // Verify all 5 domain openers report `PRAGMA locking_mode == normal` (soldr#5096).
    let check_normal = |filename: &str, db: &sqlite_open::WalReadWriteConn| {
        let locking_mode: String = db
            .query_row("PRAGMA locking_mode", [], |r| r.get(0))
            .expect("read locking_mode");
        assert_eq!(
            locking_mode.to_ascii_lowercase(),
            "normal",
            "{filename} must never open with locking_mode=EXCLUSIVE (soldr#5096)"
        );
    };
    check_normal(
        "builds.sqlite3",
        &open_builds_db(&dir.path().join("builds.sqlite3")).expect("open builds"),
    );
    check_normal(
        "events.sqlite3",
        &open_events_db(&dir.path().join("events.sqlite3")).expect("open events"),
    );
    check_normal(
        "targets.sqlite3",
        &open_targets_db(&dir.path().join("targets.sqlite3")).expect("open targets"),
    );
    check_normal(
        "cook.sqlite3",
        &open_cook_db(&dir.path().join("cook.sqlite3")).expect("open cook"),
    );
    check_normal(
        "state.sqlite3",
        &open_cli_state_db(&dir.path().join("state.sqlite3")).expect("open cli_state"),
    );

    // Open two domains on the same scratch DB path (plus verify upgrade from a
    // legacy flat #5088 `user_version = 103` value): both domain bits must be
    // preserved so subsequent opens under an active write lock never ping-pong
    // on DDL (soldr#5096).
    let shared = dir.path().join("shared.sqlite3");
    {
        let targets = open_targets_db(&shared).expect("init targets on shared");
        targets
            .execute_batch("PRAGMA user_version = 103;")
            .expect("simulate pre-#5096 flat user_version");
    }
    let _targets = open_targets_db(&shared).expect("upgrade targets bit");
    let _cli = open_cli_state_db(&shared).expect("add cli_state bit");
    let uv: i32 = _cli
        .query_row("PRAGMA user_version", [], |r| r.get(0))
        .expect("read combined user_version");
    assert_eq!(
        uv,
        SchemaVersionMask::default()
            .with(SchemaVersionMask::TARGETS)
            .with(SchemaVersionMask::CLI_STATE)
            .to_pragma()
    );

    let writer = open_targets_db(&shared).expect("open writer");
    writer
        .write_txn(REQUIRED_BUSY_TIMEOUT, |_tx| {
            let reopened_targets =
                open_targets_db_best_effort(&shared).expect("targets warm reopen must skip DDL");
            let reopened_cli =
                open_state_db_best_effort(&shared).expect("cli_state warm reopen must skip DDL");
            let _: i64 = reopened_targets
                .query_row("SELECT COUNT(*) FROM target_registry_targets", [], |r| {
                    r.get(0)
                })
                .expect("read targets under write lock");
            let _: i64 = reopened_cli
                .query_row("SELECT COUNT(*) FROM meta", [], |r| r.get(0))
                .expect("read cli_state under write lock");
            Ok(())
        })
        .expect("hold BEGIN IMMEDIATE write lock");
}

#[test]
fn schema_version_mask_handles_legacy_user_version_105_and_preserves_multi_domain_or() {
    // Pre-#5096 flat integer versions (101..=105 / 0x65..=0x69) lack the 0x100
    // marker bit and must decode as empty so open upgrades cleanly once.
    for legacy in [0, 1, 101, 103, 105, -1, i32::MAX] {
        let mask = SchemaVersionMask::from_pragma(legacy);
        assert_eq!(mask.bits(), 0, "legacy raw={legacy} must decode empty");
        assert!(!mask.contains(SchemaVersionMask::BUILDS));
        assert!(!mask.contains(SchemaVersionMask::EVENTS));
        assert!(!mask.contains(SchemaVersionMask::TARGETS));
        assert!(!mask.contains(SchemaVersionMask::COOK));
        assert!(!mask.contains(SchemaVersionMask::CLI_STATE));
    }

    // Upgrading from legacy 105 stamps the marker + requested domain bit.
    let after_builds = SchemaVersionMask::from_pragma(105).with(SchemaVersionMask::BUILDS);
    assert!(after_builds.contains(SchemaVersionMask::BUILDS));
    assert!(!after_builds.contains(SchemaVersionMask::TARGETS));
    assert_eq!(after_builds.to_pragma(), 0x0101);

    // Multi-domain OR preserves prior domain bits when round-tripped through PRAGMA.
    let round_tripped = SchemaVersionMask::from_pragma(after_builds.to_pragma());
    let combined = round_tripped
        .with(SchemaVersionMask::TARGETS)
        .with(SchemaVersionMask::CLI_STATE);
    assert!(combined.contains(SchemaVersionMask::BUILDS));
    assert!(combined.contains(SchemaVersionMask::TARGETS));
    assert!(combined.contains(SchemaVersionMask::CLI_STATE));
    assert!(!combined.contains(SchemaVersionMask::EVENTS));
    assert!(!combined.contains(SchemaVersionMask::COOK));
    assert_eq!(combined.to_pragma(), 0x0100 | 0x01 | 0x04 | 0x10);
}

fn find_forbidden_sqlite_pragmas(source: &str) -> Vec<(usize, &'static str)> {
    let mut hits = Vec::new();
    for (idx, line) in source.lines().enumerate() {
        let trimmed = line.trim_start();
        if trimmed.starts_with("//") {
            continue;
        }
        let compact: String = trimmed
            .chars()
            .filter(|c| !c.is_whitespace())
            .collect::<String>()
            .to_ascii_lowercase();
        if compact.contains("locking_mode=exclusive")
            || (compact.contains("\"locking_mode\"") && compact.contains("\"exclusive\""))
        {
            hits.push((idx + 1, "locking_mode=EXCLUSIVE"));
        }
        if compact.contains("wal_checkpoint(truncate)") {
            hits.push((idx + 1, "wal_checkpoint(TRUNCATE)"));
        }
    }
    hits
}

#[test]
fn static_guard_scanner_catches_exclusive_and_truncate_and_ignores_comments() {
    let synthetic = "\
// PRAGMA locking_mode = EXCLUSIVE;
// PRAGMA wal_checkpoint(TRUNCATE);
let ok = \"PRAGMA wal_checkpoint(PASSIVE)\";
let bad1 = \"PRAGMA locking_mode = EXCLUSIVE\";
let bad2 = \"PRAGMA wal_checkpoint(TRUNCATE)\";
conn.pragma_update(None, \"locking_mode\", \"EXCLUSIVE\")?;
";
    let hits = find_forbidden_sqlite_pragmas(synthetic);
    assert_eq!(
        hits,
        vec![
            (4, "locking_mode=EXCLUSIVE"),
            (5, "wal_checkpoint(TRUNCATE)"),
            (6, "locking_mode=EXCLUSIVE"),
        ]
    );
}

fn runtime_workspace_root() -> std::path::PathBuf {
    if let Some(path) = crate::core::EnvKey::SoldrTestWorkspaceRoot.get_os() {
        return std::path::PathBuf::from(path);
    }
    if let Ok(current_dir) = std::env::current_dir() {
        for ancestor in current_dir.ancestors() {
            if ancestor.join("Cargo.toml").is_file()
                && ancestor.join("crates/soldr-cache/Cargo.toml").is_file()
            {
                return ancestor.to_path_buf();
            }
        }
    }
    panic!("could not resolve workspace root from SOLDR_TEST_WORKSPACE_ROOT or current_dir");
}

#[test]
fn no_production_sqlite_store_sets_locking_mode_exclusive_or_wal_checkpoint_truncate() {
    let crates_root = runtime_workspace_root().join("crates");
    let mut stack = vec![crates_root];
    let mut scanned = 0usize;
    let mut offenders = Vec::new();
    while let Some(dir) = stack.pop() {
        let Ok(entries) = std::fs::read_dir(&dir) else {
            continue;
        };
        for entry in entries.flatten() {
            let path = entry.path();
            if path.is_dir() {
                if path.file_name().and_then(|n| n.to_str()) != Some("tests") {
                    stack.push(path);
                }
                continue;
            }
            if path.extension().and_then(|e| e.to_str()) != Some("rs") {
                continue;
            }
            if path
                .file_name()
                .and_then(|n| n.to_str())
                .is_some_and(|n| n.ends_with("_tests.rs"))
            {
                continue;
            }
            let Ok(content) = std::fs::read_to_string(&path) else {
                continue;
            };
            scanned += 1;
            // Skip inline `#[cfg(test)] mod tests { ... }` tails inside production files.
            let prod_prefix = content.split("\n#[cfg(test)]").next().unwrap_or(&content);
            let is_centralized_idle_truncate_boundary = path
                .ends_with("soldr-cache/src/cache_lib/sqlite_open.rs")
                || path.ends_with("soldr-cache\\src\\cache_lib\\sqlite_open.rs");
            let mut allowed_truncate_hits = 0usize;
            for (line, kind) in find_forbidden_sqlite_pragmas(prod_prefix) {
                if kind == "wal_checkpoint(TRUNCATE)" && is_centralized_idle_truncate_boundary {
                    allowed_truncate_hits += 1;
                    if allowed_truncate_hits == 1 {
                        continue;
                    }
                }
                offenders.push(format!("{}:{line} ({kind})", path.display()));
            }
        }
    }
    assert!(
        scanned > 0,
        "static SQLite pragma guard must scan production source files"
    );
    assert!(
        offenders.is_empty(),
        "production Rust sources must not set SQLite locking_mode=EXCLUSIVE or \
         wal_checkpoint(TRUNCATE) outside sqlite_open::idle_wal_truncate_if_oversized \
         (soldr#5096, soldr#5768): {offenders:?}"
    );
}

/// RED -> GREEN for soldr#5768 (T6-1 & T6-2): connections opened via
/// `open_db` must enable bounded non-blocking PASSIVE auto-checkpointing and
/// `PRAGMA journal_size_limit`, keeping `-wal` bounded under sustained writes
/// while concurrent readers never hit `SQLITE_BUSY`.
#[test]
fn state_store_connections_configure_bounded_wal_autocheckpoint_and_journal_limit() {
    let dir = kernal_api::fs::TemporaryDirectory::new().expect("tempdir");
    let db_path = dir.path().join("targets.sqlite3");
    let wal_path = dir.path().join("targets.sqlite3-wal");
    let writer = open_targets_db(&db_path).expect("open targets");
    let reader = open_targets_db(&db_path).expect("open reader");

    let journal_limit: i64 = writer
        .query_row("PRAGMA journal_size_limit", [], |row| row.get(0))
        .expect("pragma journal_size_limit");
    assert_eq!(
        journal_limit, WAL_JOURNAL_SIZE_LIMIT_BYTES,
        "every state store connection must set PRAGMA journal_size_limit=16MiB"
    );

    if soldr_platform::durability::DurabilityMode::current()
        != soldr_platform::durability::DurabilityMode::Strict
    {
        let autockpt: i64 = writer
            .query_row("PRAGMA wal_autocheckpoint", [], |row| row.get(0))
            .expect("pragma wal_autocheckpoint");
        assert_eq!(
            autockpt, WAL_AUTOCHECKPOINT_PAGES,
            "non-strict connections must keep bounded non-blocking wal_autocheckpoint"
        );
    }

    // Sustain >16 MiB of raw writes across 3,000 committed batches while
    // periodically reading from a concurrent handle; `-wal` must stay bounded
    // rather than growing monotonically past 16 MiB.
    let big_path_prefix = "x".repeat(2_048);
    for i in 0..3_000_i64 {
        let key = format!("/{big_path_prefix}/target-{i}");
        writer
            .write_txn(REQUIRED_BUSY_TIMEOUT, |tx| {
                tx.execute(
                    "INSERT INTO target_registry_targets(key, value) VALUES(?1, ?2) \
                     ON CONFLICT(key) DO UPDATE SET value = excluded.value",
                    rusqlite::params![key, i],
                )?;
                Ok(())
            })
            .expect("commit batch");
        if i % 250 == 0 {
            let count: i64 = reader
                .query_row("SELECT COUNT(*) FROM target_registry_targets", [], |row| {
                    row.get(0)
                })
                .expect("concurrent reader must never hit SQLITE_BUSY");
            assert!(count >= i + 1);
        }
    }

    let wal_bytes = std::fs::metadata(&wal_path).map_or(0, |m| m.len());
    assert!(
        wal_bytes <= WAL_JOURNAL_SIZE_LIMIT_BYTES as u64,
        "sustained commits must keep -wal bounded <= 16 MiB, got {wal_bytes} bytes"
    );
}
