use super::*;
use std::sync::Arc;

#[test]
fn open_wal_with_setup_survives_concurrent_cold_opens() {
    const ROUNDS: usize = 8;
    const THREADS: usize = 12;

    for round in 0..ROUNDS {
        let dir = kernal_api::fs::TemporaryDirectory::new().expect("tempdir");
        let db_path = dir.path().join("concurrent.sqlite3");
        let barrier = Arc::new(crate::platform::wait::Barrier::new(THREADS));
        let mut handles = Vec::with_capacity(THREADS);
        for thread_idx in 0..THREADS {
            let db_path = db_path.clone();
            let barrier = Arc::clone(&barrier);
            handles.push(std::thread::spawn(move || {
                barrier
                    .wait_for(crate::platform::wait::HELPER_JOIN)
                    .expect("barrier wait");
                open_wal_with_setup(&db_path, DEFAULT_BUSY_TIMEOUT, |conn| {
                    conn.execute_batch(
                        "CREATE TABLE IF NOT EXISTS items (
                             id INTEGER PRIMARY KEY,
                             label TEXT NOT NULL
                         );
                         CREATE INDEX IF NOT EXISTS items_label ON items(label);",
                    )
                })
                .map_err(|error| (round, thread_idx, describe_sqlite_error(&error)))
            }));
        }
        for handle in handles {
            if let Err((round, thread_idx, error)) =
                crate::platform::wait::join_for(handle, crate::platform::wait::HELPER_JOIN)
                    .expect("opener thread must join within budget")
            {
                panic!(
                    "concurrent open_wal_with_setup failed \
                     (round {round}, thread {thread_idx}): {error}"
                );
            }
        }
    }
}

#[test]
fn open_read_only_reads_existing_and_refuses_writes() {
    let dir = kernal_api::fs::TemporaryDirectory::new().expect("tempdir");
    let db_path = dir.path().join("ro.sqlite3");
    {
        let conn = open_wal_with_setup(&db_path, DEFAULT_BUSY_TIMEOUT, |conn| {
            conn.execute_batch("CREATE TABLE IF NOT EXISTS kv (k TEXT PRIMARY KEY, v INTEGER);")
        })
        .expect("create db");
        conn.execute("INSERT INTO kv(k, v) VALUES('a', 42)", [])
            .expect("seed row");
    }
    let ro = open_read_only(&db_path, Duration::from_millis(500)).expect("open read-only");
    let value: i64 = ro
        .query_row("SELECT v FROM kv WHERE k = 'a'", [], |row| row.get(0))
        .expect("read row");
    assert_eq!(value, 42);
    let write_result = ro
        .prepare("INSERT INTO kv(k, v) VALUES('b', 99)")
        .and_then(|mut stmt| stmt.execute([]));
    assert!(
        write_result.is_err(),
        "read-only handle must reject writes even via prepared statement"
    );
}

#[test]
fn retry_on_busy_with_zero_budget_attempts_once_without_sleeping() {
    let mut attempts = 0usize;
    let err = retry_on_busy(Duration::ZERO, || {
        attempts += 1;
        Err::<(), _>(rusqlite::Error::SqliteFailure(
            rusqlite::ffi::Error::new(rusqlite::ffi::SQLITE_BUSY),
            None,
        ))
    })
    .expect_err("must return busy error");
    assert!(is_busy(&err));
    assert_eq!(attempts, 1);
}

#[test]
fn retry_write_txn_retries_transient_busy_and_commits() {
    let dir = kernal_api::fs::TemporaryDirectory::new().expect("tempdir");
    let db_path = dir.path().join("retry_write.sqlite3");
    let conn = open_wal_with_setup(&db_path, DEFAULT_BUSY_TIMEOUT, |conn| {
        conn.execute_batch("CREATE TABLE IF NOT EXISTS kv (k TEXT PRIMARY KEY, v INTEGER);")
    })
    .expect("open db");

    let mut calls = 0usize;
    retry_write_txn(&conn, Duration::from_secs(2), |tx| {
        calls += 1;
        if calls < 3 {
            return Err(rusqlite::Error::SqliteFailure(
                rusqlite::ffi::Error::new(rusqlite::ffi::SQLITE_BUSY),
                None,
            ));
        }
        tx.execute("INSERT INTO kv(k, v) VALUES('ok', 7)", [])?;
        Ok(())
    })
    .expect("retry_write_txn should succeed on 3rd attempt");
    assert_eq!(calls, 3);
    let value: i64 = conn
        .query_row("SELECT v FROM kv WHERE k = 'ok'", [], |row| row.get(0))
        .expect("read committed row");
    assert_eq!(value, 7);
}

#[test]
fn open_with_setup_or_recover_quarantines_corrupt_db_and_recreates() {
    let dir = kernal_api::fs::TemporaryDirectory::new().expect("tempdir");
    let db_path = dir.path().join("corrupt.sqlite3");
    std::fs::write(&db_path, b"not a valid sqlite database header at all!").expect("seed");
    std::fs::write(sidecar_path(&db_path, "-wal"), b"garbage wal").expect("seed wal");

    let conn = open_wal_with_setup_or_recover(&db_path, DEFAULT_BUSY_TIMEOUT, |conn| {
        conn.execute_batch("CREATE TABLE IF NOT EXISTS items (id INTEGER PRIMARY KEY);")
    })
    .expect("corrupt DB must recover cleanly");
    conn.execute("INSERT INTO items(id) VALUES(1)", [])
        .expect("write recovered DB");
    assert!(
        sidecar_path(&db_path, ".corrupt").exists(),
        "corrupt original should be quarantined"
    );
}

#[test]
fn is_corruption_distinguishes_corruption_from_busy_and_permissions() {
    let corrupt = rusqlite::Error::SqliteFailure(
        rusqlite::ffi::Error::new(rusqlite::ffi::SQLITE_CORRUPT),
        None,
    );
    let notadb = rusqlite::Error::SqliteFailure(
        rusqlite::ffi::Error::new(rusqlite::ffi::SQLITE_NOTADB),
        None,
    );
    let busy =
        rusqlite::Error::SqliteFailure(rusqlite::ffi::Error::new(rusqlite::ffi::SQLITE_BUSY), None);
    let perm =
        rusqlite::Error::SqliteFailure(rusqlite::ffi::Error::new(rusqlite::ffi::SQLITE_PERM), None);
    assert!(is_corruption(&corrupt));
    assert!(is_corruption(&notadb));
    assert!(!is_corruption(&busy));
    assert!(!is_corruption(&perm));
}

#[test]
fn idle_wal_checkpoint_passive_yields_when_active_and_checkpoints_when_idle() {
    let dir = kernal_api::fs::TemporaryDirectory::new().expect("tempdir");
    let db_path = dir.path().join("ckpt.sqlite3");
    let conn = open_wal_with_setup(&db_path, DEFAULT_BUSY_TIMEOUT, |conn| {
        conn.execute_batch("CREATE TABLE IF NOT EXISTS kv (k TEXT PRIMARY KEY);")
    })
    .expect("open db");
    assert!(!idle_wal_checkpoint_passive_in(&conn, &|| true).expect("yield"));
    assert!(idle_wal_checkpoint_passive_in(&conn, &|| false).expect("checkpoint"));
}

/// RED -> GREEN for soldr#5768 (T6-2): `idle_wal_checkpoint_passive_in`
/// backfills frames without shrinking an oversized `-wal` high-water tail,
/// whereas `idle_wal_truncate_if_oversized` truncates `-wal` safely when
/// idle and yields without blocking when a concurrent reader holds a read
/// snapshot.
#[test]
fn idle_wal_truncate_if_oversized_shrinks_dead_tail_and_yields_to_readers() {
    let dir = kernal_api::fs::TemporaryDirectory::new().expect("tempdir");
    let db_path = dir.path().join("oversized.sqlite3");
    let wal_path = sidecar_path(&db_path, "-wal");
    let writer = open_wal_with_setup(&db_path, DEFAULT_BUSY_TIMEOUT, |conn| {
        conn.execute_batch(
            "PRAGMA wal_autocheckpoint = 0; \
             CREATE TABLE IF NOT EXISTS blob_kv (k INTEGER PRIMARY KEY, v BLOB);",
        )
    })
    .expect("open writer");
    writer
        .set_db_config(
            rusqlite::config::DbConfig::SQLITE_DBCONFIG_NO_CKPT_ON_CLOSE,
            true,
        )
        .expect("no ckpt on close");

    // Grow the WAL past 2 MiB with autocheckpoint disabled to simulate a
    // high-water tail left after a heavy write burst.
    let payload = vec![0xAB_u8; 4_096];
    writer
        .write_txn(DEFAULT_BUSY_TIMEOUT, |tx| {
            let mut stmt = tx.prepare_cached("INSERT INTO blob_kv(k, v) VALUES(?1, ?2)")?;
            for i in 0..600_i64 {
                stmt.execute(rusqlite::params![i, payload.as_slice()])?;
            }
            Ok(())
        })
        .expect("seed burst");
    let wal_before = std::fs::metadata(&wal_path).expect("wal exists").len();
    assert!(
        wal_before > 2 * 1024 * 1024,
        "expected oversized WAL before checkpoint, got {wal_before}"
    );

    // PASSIVE checkpoint backfills into the main DB but leaves the dead
    // high-water tail pinned on disk.
    assert!(idle_wal_checkpoint_passive_in(&writer, &|| false).expect("passive"));
    let wal_after_passive = std::fs::metadata(&wal_path).expect("wal exists").len();
    assert!(
        wal_after_passive >= wal_before,
        "PASSIVE checkpoint does not shrink -wal tail ({wal_after_passive} vs {wal_before})"
    );

    // Yield check prevents touching the DB when active.
    assert!(
        !idle_wal_truncate_if_oversized(&db_path, 512 * 1024, &|| true)
            .expect("yield returns false")
    );

    // Concurrent reader holding a read snapshot pinned to an older WAL frame
    // (before a newer write commits) causes clean non-blocking yield
    // (`Ok(false)`) without blocking or erroring.
    let reader = open_read_only(&db_path, DEFAULT_BUSY_TIMEOUT).expect("open reader");
    let reader_blocked_truncate = reader
        .with_read_snapshot(|ro| {
            let count: i64 = ro.query_row("SELECT COUNT(*) FROM blob_kv", [], |row| row.get(0))?;
            assert_eq!(count, 600);
            // Commit one more frame while `ro` holds its pre-write snapshot
            // so SQLite cannot reset/truncate the WAL past `ro`'s read mark.
            writer.write_txn(DEFAULT_BUSY_TIMEOUT, |tx| {
                tx.execute(
                    "INSERT INTO blob_kv(k, v) VALUES(?1, ?2)",
                    rusqlite::params![601_i64, payload.as_slice()],
                )?;
                Ok(())
            })?;
            idle_wal_truncate_if_oversized(&db_path, 512 * 1024, &|| false)
        })
        .expect("truncate under active reader must yield cleanly");
    assert!(
        !reader_blocked_truncate,
        "truncate must yield rather than block an active WAL reader"
    );
    drop(reader);

    // With readers gone and idle, oversized `-wal` shrinks to <= threshold (0).
    let truncated = idle_wal_truncate_if_oversized(&db_path, 512 * 1024, &|| false)
        .expect("idle truncate succeeds");
    assert!(truncated, "idle truncate should succeed when uncontended");
    let wal_after_truncate = std::fs::metadata(&wal_path).map_or(0, |m| m.len());
    assert!(
        wal_after_truncate <= 512 * 1024,
        "expected truncated WAL <= 512 KiB, got {wal_after_truncate}"
    );
    drop(writer);
}

#[test]
fn open_with_setup_or_recover_fails_closed_when_recovery_lock_is_held() {
    let dir = kernal_api::fs::TemporaryDirectory::new().expect("tempdir");
    let db_path = dir.path().join("locked_corrupt.sqlite3");
    let garbage = b"not a valid sqlite database header!";
    std::fs::write(&db_path, garbage).expect("seed corrupt db");

    // Hold `<db>.recover.lock` exclusively from another handle; recovery
    // must fail closed without quarantining or deleting `<db>` (soldr#5095).
    let lock_path = recovery_lock_path(&db_path);
    let lock_file = std::fs::OpenOptions::new()
        .create(true)
        .read(true)
        .write(true)
        .truncate(false)
        .open(&lock_path)
        .expect("open lockfile");
    let _held =
        kernal_api::platform::fs::try_lock_exclusive_owned(lock_file).expect("hold recovery lock");

    let err = open_wal_with_setup_or_recover(&db_path, Duration::from_millis(25), |conn| {
        conn.execute_batch("CREATE TABLE IF NOT EXISTS items (id INTEGER PRIMARY KEY);")
    })
    .expect_err("must fail closed while recovery lock is held");
    assert!(
        is_corruption(&err),
        "expected original corruption error, got: {err}"
    );
    assert!(
        db_path.exists(),
        "corrupt DB must not be moved or deleted without holding recovery lock"
    );
    assert_eq!(std::fs::read(&db_path).expect("read untouched db"), garbage);
    assert!(
        !sidecar_path(&db_path, ".corrupt").exists(),
        "must not create .corrupt sidecar without holding recovery lock"
    );
}

#[test]
fn open_with_setup_or_recover_does_not_quarantine_on_sqlite_busy() {
    let dir = kernal_api::fs::TemporaryDirectory::new().expect("tempdir");
    let db_path = dir.path().join("busy.sqlite3");

    let holder = open_wal_with_setup(&db_path, DEFAULT_BUSY_TIMEOUT, |conn| {
        conn.execute_batch("CREATE TABLE IF NOT EXISTS kv (k TEXT PRIMARY KEY);")
    })
    .expect("init db");
    holder
        .execute("INSERT INTO kv(k) VALUES('keep')", [])
        .expect("seed row");

    // Hold an active IMMEDIATE write transaction so a zero-budget write
    // setup fails immediately with SQLITE_BUSY (soldr#5095).
    holder
        .write_txn(DEFAULT_BUSY_TIMEOUT, |tx| {
            tx.execute("INSERT INTO kv(k) VALUES('in-flight')", [])?;
            let err = open_with_setup_or_recover(&db_path, Duration::ZERO, |conn| {
                conn.execute("INSERT INTO kv(k) VALUES('contender')", [])
                    .map(|_| ())
            })
            .expect_err("zero-budget contended write must return SQLITE_BUSY");
            assert!(is_busy(&err), "expected busy error, got: {err}");
            assert!(
                !sidecar_path(&db_path, ".corrupt").exists(),
                "SQLITE_BUSY must never quarantine or delete the database"
            );
            Ok(())
        })
        .expect("hold write lock");

    let verify = open_read_only(&db_path, DEFAULT_BUSY_TIMEOUT).expect("reopen ro");
    let kept: i64 = verify
        .query_row("SELECT COUNT(*) FROM kv WHERE k = 'keep'", [], |r| r.get(0))
        .expect("verify intact row");
    assert_eq!(kept, 1, "original database must remain intact");
}

#[test]
fn classify_sqlite_error_handles_busy_corrupt_duplicate_column_and_io_wrapper() {
    let busy = rusqlite::Error::SqliteFailure(
        rusqlite::ffi::Error::new(rusqlite::ffi::SQLITE_BUSY),
        Some("custom non-english text".into()),
    );
    let locked = rusqlite::Error::SqliteFailure(
        rusqlite::ffi::Error::new(rusqlite::ffi::SQLITE_LOCKED),
        None,
    );
    let corrupt = rusqlite::Error::SqliteFailure(
        rusqlite::ffi::Error::new(rusqlite::ffi::SQLITE_CORRUPT),
        None,
    );
    let notadb = rusqlite::Error::SqliteFailure(
        rusqlite::ffi::Error::new(rusqlite::ffi::SQLITE_NOTADB),
        None,
    );
    let malformed_schema = rusqlite::Error::SqliteFailure(
        rusqlite::ffi::Error::new(rusqlite::ffi::SQLITE_ERROR),
        Some("malformed database schema (t) - near \"bogus\"".into()),
    );
    let unrelated_sql_err = rusqlite::Error::SqliteFailure(
        rusqlite::ffi::Error::new(rusqlite::ffi::SQLITE_ERROR),
        Some("no such table: missing".into()),
    );

    assert_eq!(classify_sqlite_error(&busy), SqliteErrorKind::Busy);
    assert_eq!(classify_sqlite_error(&locked), SqliteErrorKind::Busy);
    assert_eq!(classify_sqlite_error(&corrupt), SqliteErrorKind::Corrupt);
    assert_eq!(classify_sqlite_error(&notadb), SqliteErrorKind::Corrupt);
    assert_eq!(
        classify_sqlite_error(&malformed_schema),
        SqliteErrorKind::Corrupt
    );
    assert_eq!(
        classify_sqlite_error(&unrelated_sql_err),
        SqliteErrorKind::Other
    );
    assert_eq!(
        classify_sqlite_error(&rusqlite::Error::QueryReturnedNoRows),
        SqliteErrorKind::Other
    );

    // Live SQLite duplicate-column DDL error is classified via SQLITE_ERROR.
    let mem = open_in_memory_with_setup(|conn| {
        conn.execute_batch("CREATE TABLE t (id INTEGER PRIMARY KEY, extra INTEGER);")
    })
    .expect("in-memory db");
    let dup_err = mem
        .execute_batch("ALTER TABLE t ADD COLUMN extra INTEGER;")
        .expect_err("duplicate column must fail");
    assert!(
        is_duplicate_column(&dup_err),
        "expected DuplicateColumn for live ALTER TABLE, got: {dup_err:?}"
    );
    assert!(!is_busy(&dup_err));
    assert!(!is_corruption(&dup_err));

    // Typed std::io::Error wrapper preserves ErrorCode without string sniffing.
    let wrapped_busy = into_io_error(busy);
    assert!(is_busy_io(&wrapped_busy));
    assert_eq!(
        classify_io_error(&wrapped_busy),
        Some(SqliteErrorKind::Busy)
    );
    let wrapped_corrupt = into_io_error(corrupt);
    assert!(!is_busy_io(&wrapped_corrupt));
    assert_eq!(
        classify_io_error(&wrapped_corrupt),
        Some(SqliteErrorKind::Corrupt)
    );
    // Untyped string io::Error must NOT match via English text sniffing.
    let untyped = std::io::Error::other("database is locked");
    assert!(!is_busy_io(&untyped));
    assert_eq!(classify_io_error(&untyped), None);
}

/// RED -> GREEN for soldr#5833 (ST-16 / Adv-6.2 / Adv-6.5):
/// `WalBoundedConn` enforces `journal_mode=WAL`, `wal_autocheckpoint=2000`,
/// `journal_size_limit=16 MiB`, `synchronous=NORMAL`, and `NO_CKPT_ON_CLOSE`
/// even if user `setup` attempts to disable `wal_autocheckpoint` or set
/// `synchronous=OFF`.
#[test]
fn wal_bounded_conn_enforces_wal_bounds_and_no_ckpt_on_close_after_setup() {
    let dir = kernal_api::fs::TemporaryDirectory::new().expect("tempdir");
    let db_path = dir.path().join("bounded.sqlite3");
    let conn = open_wal_bounded_or_recover(
        &db_path,
        DEFAULT_BUSY_TIMEOUT,
        WalPolicy::durable_default(),
        |raw| {
            // Adversarial setup attempting to weaken bounds.
            raw.execute_batch(
                "PRAGMA wal_autocheckpoint = 0; \
                 PRAGMA journal_size_limit = -1; \
                 PRAGMA synchronous = OFF; \
                 CREATE TABLE IF NOT EXISTS kv (k TEXT PRIMARY KEY, v INTEGER);",
            )?;
            raw.set_db_config(
                rusqlite::config::DbConfig::SQLITE_DBCONFIG_NO_CKPT_ON_CLOSE,
                false,
            )?;
            Ok(())
        },
    )
    .expect("open bounded");

    let mode: String = conn
        .query_row("PRAGMA journal_mode", [], |r| r.get(0))
        .expect("journal_mode");
    let autockpt: i64 = conn
        .query_row("PRAGMA wal_autocheckpoint", [], |r| r.get(0))
        .expect("wal_autocheckpoint");
    let journal_limit: i64 = conn
        .query_row("PRAGMA journal_size_limit", [], |r| r.get(0))
        .expect("journal_size_limit");
    let sync_level: i64 = conn
        .query_row("PRAGMA synchronous", [], |r| r.get(0))
        .expect("synchronous");
    let auto_vacuum: i64 = conn
        .query_row("PRAGMA auto_vacuum", [], |r| r.get(0))
        .expect("auto_vacuum");
    let no_ckpt_on_close = conn
        .as_raw_connection_for_test()
        .db_config(rusqlite::config::DbConfig::SQLITE_DBCONFIG_NO_CKPT_ON_CLOSE)
        .expect("db_config");

    assert_eq!(mode.to_ascii_lowercase(), "wal");
    assert_eq!(autockpt, i64::from(WAL_AUTOCHECKPOINT_PAGES));
    assert_eq!(journal_limit, WAL_JOURNAL_SIZE_LIMIT_BYTES as i64);
    assert_eq!(
        sync_level, 1,
        "WalDurability::Normal must enforce synchronous=NORMAL (1)"
    );
    assert_eq!(
        auto_vacuum, 2,
        "fresh DB must enable auto_vacuum=INCREMENTAL (2)"
    );
    assert!(no_ckpt_on_close, "NO_CKPT_ON_CLOSE must be enabled");

    conn.write_txn(DEFAULT_BUSY_TIMEOUT, |tx| {
        tx.execute("INSERT INTO kv(k, v) VALUES('a', 1)", [])?;
        Ok(())
    })
    .expect("write_txn");
    let v: i64 = conn
        .query_row("SELECT v FROM kv WHERE k = 'a'", [], |r| r.get(0))
        .expect("read back");
    assert_eq!(v, 1);
}

/// RED -> GREEN for soldr#5833 (Adv-6.3):
/// 1. On a non-WAL database with an orphan `-wal` file, SQLite returns
///    `(0, -1, -1)` from `PRAGMA wal_checkpoint(TRUNCATE)`;
///    `idle_wal_truncate_if_oversized` must return `Ok(false)`, not `Ok(true)`.
/// 2. Yielding after open must NOT trigger an implicit close-checkpoint
///    (`NO_CKPT_ON_CLOSE` is set before the yield check).
#[test]
fn idle_wal_truncate_rejects_non_wal_and_does_not_checkpoint_on_yield() {
    let dir = kernal_api::fs::TemporaryDirectory::new().expect("tempdir");

    // Direct check for SQLite's `(0, -1, -1)` non-WAL checkpoint result.
    assert!(!wal_checkpoint_truncate_succeeded(0, -1, -1));
    assert!(!wal_checkpoint_truncate_succeeded(1, 10, 5));
    assert!(!wal_checkpoint_truncate_succeeded(0, 10, 9));
    assert!(wal_checkpoint_truncate_succeeded(0, 0, 0));
    assert!(wal_checkpoint_truncate_succeeded(0, 10, 10));

    // Case 1: rollback-journal (non-WAL) DB with oversized orphan `-wal`.
    let non_wal_path = dir.path().join("rollback.sqlite3");
    {
        let conn = open_read_write(&non_wal_path, DEFAULT_BUSY_TIMEOUT).expect("open");
        conn.execute_batch("PRAGMA journal_mode=DELETE; CREATE TABLE t (x INTEGER);")
            .expect("init rollback db");
    }
    std::fs::write(sidecar_path(&non_wal_path, "-wal"), vec![0u8; 4096]).expect("orphan wal");
    let truncated = idle_wal_truncate_if_oversized(&non_wal_path, 1024, &|| false)
        .expect("non-WAL truncate should not error");
    assert!(
        !truncated,
        "non-WAL DB returning (0, -1, -1) must report Ok(false), not Ok(true)"
    );

    // Case 2: yielding right after open (second `should_yield()` call)
    // must not run a close-checkpoint on drop.
    let wal_db_path = dir.path().join("yield_no_ckpt.sqlite3");
    let wal_path = sidecar_path(&wal_db_path, "-wal");
    {
        let writer = open_wal_with_setup(&wal_db_path, DEFAULT_BUSY_TIMEOUT, |conn| {
            conn.execute_batch(
                "PRAGMA wal_autocheckpoint = 0; \
                 CREATE TABLE blob_t (k INTEGER PRIMARY KEY, v BLOB);",
            )
        })
        .expect("open writer");
        let payload = vec![0xCD_u8; 4096];
        writer
            .write_txn(DEFAULT_BUSY_TIMEOUT, |tx| {
                for i in 0..32_i64 {
                    tx.execute(
                        "INSERT INTO blob_t(k, v) VALUES(?1, ?2)",
                        rusqlite::params![i, payload.as_slice()],
                    )?;
                }
                Ok(())
            })
            .expect("write wal");
        // Drop writer (has NO_CKPT_ON_CLOSE) so WAL frames remain uncheckpointed.
    }
    let wal_len_before = std::fs::metadata(&wal_path).expect("wal exists").len();
    assert!(wal_len_before > 1024);

    // First call (before open) returns false; second call (after open,
    // before PRAGMA wal_checkpoint(TRUNCATE)) returns true -> must yield
    // without closing-checkpointing the WAL.
    let calls = std::sync::atomic::AtomicUsize::new(0);
    let yielded = idle_wal_truncate_if_oversized(&wal_db_path, 1024, &|| {
        calls.fetch_add(1, Ordering::Relaxed) >= 1
    })
    .expect("yield ok");
    assert!(!yielded);
    let wal_len_after = std::fs::metadata(&wal_path).map_or(0, |m| m.len());
    assert_eq!(
        wal_len_after, wal_len_before,
        "yielding inside idle_wal_truncate_if_oversized must NOT implicitly checkpoint on close"
    );
}
