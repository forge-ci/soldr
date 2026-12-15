//! Centralized SQLite connection opener (RUST-036, soldr#4684, soldr#4694).
//!
//! Direct calls to `rusqlite::Connection::open` and
//! `rusqlite::Connection::open_with_flags` are denied workspace-wide via
//! `clippy.toml` `disallowed-methods`. Every opener flows through this
//! boundary so read-write databases consistently receive:
//!
//! 1. An explicit `busy_timeout`.
//! 2. `TransactionBehavior::Immediate` (soldr#3288/#3290), avoiding unwaitable
//!    `SQLITE_BUSY_SNAPSHOT` read-to-write lock-upgrade failures.
//! 3. [`retry_on_busy`] around journal-mode transition, pragmas, and schema DDL
//!    so concurrent cold opens on a fresh database never fail immediately with
//!    `SQLITE_BUSY` on `SHARED -> EXCLUSIVE` lock upgrades (soldr#4684).

use rusqlite::{Connection, OpenFlags, Transaction, TransactionBehavior};
use std::collections::hash_map::DefaultHasher;
use std::hash::{Hash, Hasher};
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

/// Default busy timeout for correctness-critical read-write databases.
pub const DEFAULT_BUSY_TIMEOUT: Duration = Duration::from_secs(5);

/// Maximum per-attempt sleep during jittered backoff for SQLite retries.
const MAX_RETRY_BACKOFF: Duration = Duration::from_millis(25);

/// True for the two `rusqlite::Error` shapes SQLite uses for write
/// contention: busy — which covers both a timed-out wait (extended code 5)
/// and the instant WAL snapshot conflict (517) that never waits at all —
/// and locked (a same-connection conflict, e.g. a table locked by an open
/// statement).
///
/// The single busy-detection implementation for this codebase (soldr#3290).
pub fn is_busy(error: &rusqlite::Error) -> bool {
    matches!(
        error,
        rusqlite::Error::SqliteFailure(code, _)
            if matches!(
                code.code,
                rusqlite::ErrorCode::DatabaseBusy | rusqlite::ErrorCode::DatabaseLocked
            )
    )
}

/// True when `error` indicates on-disk SQLite corruption (`SQLITE_CORRUPT`,
/// `SQLITE_NOTADB`, or a malformed schema/database header error) that can only
/// be resolved by quarantining and recreating a disposable database (soldr#5084).
///
/// Never matches contention (`SQLITE_BUSY`/`SQLITE_LOCKED`), permission, or
/// disk-full errors.
pub fn is_corrupt(error: &rusqlite::Error) -> bool {
    match error {
        rusqlite::Error::SqliteFailure(code, message) => {
            if matches!(
                code.code,
                rusqlite::ErrorCode::DatabaseCorrupt | rusqlite::ErrorCode::NotADatabase
            ) {
                return true;
            }
            if let Some(msg) = message {
                let lower = msg.to_ascii_lowercase();
                if lower.contains("database disk image is malformed")
                    || lower.contains("file is not a database")
                    || lower.contains("malformed database schema")
                {
                    return true;
                }
            }
            false
        }
        _ => false,
    }
}

/// `error.to_string()` plus, for a `SqliteFailure`, the numeric SQLite
/// extended code and its name when recognized (soldr#3288's missing
/// diagnostic: `517` (`SQLITE_BUSY_SNAPSHOT`, an instant, unwaitable
/// upgrade conflict) reads identically to `5` (plain `SQLITE_BUSY`, a
/// genuine timed-out wait) unless the extended code is logged).
pub fn describe_sqlite_error(error: &rusqlite::Error) -> String {
    let text = error.to_string();
    let rusqlite::Error::SqliteFailure(code, _) = error else {
        return text;
    };
    let name = match code.extended_code {
        517 => " SQLITE_BUSY_SNAPSHOT",
        261 => " SQLITE_BUSY_RECOVERY",
        773 => " SQLITE_BUSY_TIMEOUT",
        5 => " SQLITE_BUSY",
        11 => " SQLITE_CORRUPT",
        26 => " SQLITE_NOTADB",
        _ => "",
    };
    format!("{text} (sqlite extended code {}{name})", code.extended_code)
}

/// Compute a jittered exponential backoff in `[cap / 2, cap]` (microseconds)
/// clamped to `remaining`, breaking multi-process lock convoys without needing
/// external RNG dependencies (soldr#5083).
fn jittered_backoff(attempt: u64, remaining: Duration) -> Duration {
    if remaining.is_zero() {
        return Duration::ZERO;
    }
    let shift = attempt.saturating_sub(1).min(5);
    let base_ms = 1u64.checked_shl(shift as u32).unwrap_or(25).min(25);
    let cap_us = (base_ms * 1_000).min(MAX_RETRY_BACKOFF.as_micros() as u64);
    let min_us = (cap_us / 2).max(250);
    let span = cap_us.saturating_sub(min_us).max(1);

    let mut hasher = DefaultHasher::new();
    std::process::id().hash(&mut hasher);
    std::thread::current().id().hash(&mut hasher);
    attempt.hash(&mut hasher);
    remaining.subsec_nanos().hash(&mut hasher);
    let mixed = hasher.finish();

    let sleep_us = min_us + (mixed % span);
    Duration::from_micros(sleep_us).min(remaining)
}

/// Retry a SQLite setup operation while it returns `SQLITE_BUSY` /
/// `SQLITE_LOCKED` within `busy` using jittered exponential backoff
/// (soldr#4684, soldr#5083).
///
/// On a brand-new database still in rollback-journal mode, concurrent openers
/// running `PRAGMA journal_mode=WAL` or `CREATE TABLE IF NOT EXISTS` can both
/// hold `SHARED` and attempt to upgrade to `RESERVED`/`EXCLUSIVE`; SQLite
/// returns `SQLITE_BUSY` (extended code 5) *immediately* without invoking the
/// busy handler on a lock-upgrade deadlock. Retrying with a jittered backoff
/// breaks lock convoys so one opener completes WAL transition and schema
/// creation while peers succeed immediately after.
///
/// When `busy` is `Duration::ZERO`, `op` executes exactly once and any error is
/// returned immediately without sleeping.
pub fn retry_on_busy<T>(
    busy: Duration,
    mut op: impl FnMut() -> rusqlite::Result<T>,
) -> rusqlite::Result<T> {
    let started = Instant::now();
    let mut attempt: u64 = 0;
    loop {
        match op() {
            Ok(value) => return Ok(value),
            Err(error) if is_busy(&error) && started.elapsed() < busy => {
                attempt = attempt.saturating_add(1);
                let sleep = jittered_backoff(attempt, busy.saturating_sub(started.elapsed()));
                if !sleep.is_zero() {
                    std::thread::sleep(sleep);
                }
            }
            Err(error) => return Err(error),
        }
    }
}

/// Execute a `BEGIN IMMEDIATE` write transaction on `conn`, retrying transient
/// `SQLITE_BUSY` / `SQLITE_LOCKED` errors on begin, body, or commit with
/// jittered exponential backoff up to `budget` (soldr#5083).
///
/// The closure `op` may execute more than once after a rollback on busy/locked
/// contention, so it must only perform database work and idempotent in-memory
/// computation (no irreversible filesystem/network side effects).
pub fn retry_write_txn<T>(
    conn: &Connection,
    budget: Duration,
    op: impl FnMut(&Transaction<'_>) -> rusqlite::Result<T>,
) -> rusqlite::Result<T> {
    retry_write_txn_with(conn, budget, is_busy, op)
}

/// Generic variant of [`retry_write_txn`] for callers whose transaction body
/// returns a domain error type `E: From<rusqlite::Error>`.
pub fn retry_write_txn_with<T, E>(
    conn: &Connection,
    budget: Duration,
    is_retryable: impl Fn(&E) -> bool,
    mut op: impl FnMut(&Transaction<'_>) -> Result<T, E>,
) -> Result<T, E>
where
    E: From<rusqlite::Error>,
{
    let started = Instant::now();
    let mut attempt: u64 = 0;
    loop {
        let outcome = (|| -> Result<T, E> {
            let tx = Transaction::new_unchecked(conn, TransactionBehavior::Immediate)?;
            let value = op(&tx)?;
            tx.commit()?;
            Ok(value)
        })();
        match outcome {
            Ok(value) => return Ok(value),
            Err(error) if is_retryable(&error) && started.elapsed() < budget => {
                if !conn.is_autocommit() {
                    let _ = conn.execute_batch("ROLLBACK");
                }
                attempt = attempt.saturating_add(1);
                let sleep = jittered_backoff(attempt, budget.saturating_sub(started.elapsed()));
                if !sleep.is_zero() {
                    std::thread::sleep(sleep);
                }
            }
            Err(error) => return Err(error),
        }
    }
}

/// Open a SQLite database read-write with `busy_timeout` and
/// `TransactionBehavior::Immediate`, without altering journal mode or schema.
///
/// Production openers that initialize pragmas or schema on open should prefer
/// [`open_wal_with_setup`] or [`open_with_setup`] so initialization is retried
/// on `SQLITE_BUSY`.
pub fn open_read_write(path: &Path, busy_timeout: Duration) -> rusqlite::Result<Connection> {
    #[expect(
        clippy::disallowed_methods,
        reason = "centralized SQLite read-write open boundary (RUST-036, soldr#4694)"
    )]
    let mut conn = Connection::open(path)?;
    conn.set_transaction_behavior(TransactionBehavior::Immediate);
    conn.busy_timeout(busy_timeout)?;
    Ok(conn)
}

/// Open a SQLite database read-write with `busy_timeout` and
/// `TransactionBehavior::Immediate`, then execute `setup` under
/// [`retry_on_busy`] within a single `busy_timeout` wall-clock budget.
pub fn open_with_setup(
    path: &Path,
    busy_timeout: Duration,
    mut setup: impl FnMut(&mut Connection) -> rusqlite::Result<()>,
) -> rusqlite::Result<Connection> {
    let mut conn = open_read_write(path, busy_timeout)?;
    retry_on_busy(busy_timeout, || setup(&mut conn))?;
    Ok(conn)
}

/// Ensure `conn` is in WAL journal mode without taking a write lock when the
/// database is already in WAL mode.
pub fn ensure_wal_journal_mode(conn: &Connection) -> rusqlite::Result<()> {
    let mode: String = conn.query_row("PRAGMA journal_mode", [], |row| row.get(0))?;
    if !mode.eq_ignore_ascii_case("wal") {
        let _mode: String = conn.query_row("PRAGMA journal_mode=WAL", [], |row| row.get(0))?;
    }
    Ok(())
}

/// Open a WAL-mode SQLite database (`PRAGMA journal_mode=WAL; PRAGMA
/// synchronous=NORMAL;`) with `busy_timeout`, `TransactionBehavior::Immediate`,
/// and retried pragma + schema setup under [`retry_on_busy`].
pub fn open_wal_with_setup(
    path: &Path,
    busy_timeout: Duration,
    mut setup: impl FnMut(&mut Connection) -> rusqlite::Result<()>,
) -> rusqlite::Result<Connection> {
    open_with_setup(path, busy_timeout, |conn| {
        ensure_wal_journal_mode(conn)?;
        conn.execute_batch("PRAGMA synchronous=NORMAL;")?;
        setup(conn)
    })
}

/// Open a WAL-mode SQLite database (`PRAGMA journal_mode=WAL; PRAGMA
/// synchronous=NORMAL;`) with `busy_timeout` and `TransactionBehavior::Immediate`.
pub fn open_wal(path: &Path, busy_timeout: Duration) -> rusqlite::Result<Connection> {
    open_wal_with_setup(path, busy_timeout, |_| Ok(()))
}

fn sibling_path(path: &Path, suffix: &str) -> PathBuf {
    let mut os = path.as_os_str().to_os_string();
    os.push(suffix);
    PathBuf::from(os)
}

/// Quarantine a corrupt SQLite database `<path>` to a bounded single sidecar
/// `<path>.corrupt` and remove any stale `<path>-wal` and `<path>-shm` files.
///
/// Overwrites any prior `<path>.corrupt` sidecar so repeated crashes cannot
/// accumulate unbounded files on disk (soldr#5084).
pub fn quarantine_corrupt_sqlite_files(path: &Path) -> std::io::Result<PathBuf> {
    let corrupt_path = sibling_path(path, ".corrupt");
    if corrupt_path.exists() {
        let _ = std::fs::remove_file(&corrupt_path);
    }
    if path.exists() {
        if let Err(rename_err) = std::fs::rename(path, &corrupt_path) {
            if let Err(remove_err) = std::fs::remove_file(path) {
                return Err(std::io::Error::new(
                    rename_err.kind(),
                    format!(
                        "failed to quarantine {} (rename: {rename_err}; remove: {remove_err})",
                        path.display()
                    ),
                ));
            }
        }
    }
    for suffix in ["-wal", "-shm"] {
        let sidecar = sibling_path(path, suffix);
        if let Err(err) = std::fs::remove_file(&sidecar) {
            if err.kind() != std::io::ErrorKind::NotFound {
                return Err(err);
            }
        }
    }
    Ok(corrupt_path)
}

/// Open a disposable SQLite database via [`open_with_setup`], automatically
/// quarantining and recreating it **at most once** if opening/setup fails with
/// [`is_corrupt`] (`SQLITE_CORRUPT` / `SQLITE_NOTADB`, soldr#5084).
///
/// Coordinates concurrent openers with a per-DB `<path>.recover.lock` file and
/// double-checks before quarantining so two racing processes never wipe a fresh
/// database just recreated by a peer.
///
/// Non-corruption errors (`SQLITE_BUSY`, `PermissionDenied`, disk full) are
/// returned untouched without quarantining or deleting any file.
pub fn open_with_setup_or_recover(
    path: &Path,
    busy_timeout: Duration,
    mut setup: impl FnMut(&mut Connection) -> rusqlite::Result<()>,
) -> rusqlite::Result<Connection> {
    match open_with_setup(path, busy_timeout, &mut setup) {
        Ok(conn) => Ok(conn),
        Err(first_err) if is_corrupt(&first_err) => {
            let lock_path = sibling_path(path, ".recover.lock");
            let lock_file = match std::fs::OpenOptions::new()
                .create(true)
                .truncate(false)
                .read(true)
                .write(true)
                .open(&lock_path)
            {
                Ok(file) => file,
                Err(_) => return Err(first_err),
            };
            let lock_budget = busy_timeout.max(Duration::from_secs(1));
            if crate::platform::wait::lock_exclusive_for(&lock_file, lock_budget).is_err() {
                return Err(first_err);
            }
            // Double-check inside the recovery lock: a peer may have already
            // quarantined and recreated the database while we waited.
            match open_with_setup(path, busy_timeout, &mut setup) {
                Ok(conn) => Ok(conn),
                Err(second_err) if !is_corrupt(&second_err) => Err(second_err),
                Err(second_err) => {
                    match quarantine_corrupt_sqlite_files(path) {
                        Ok(corrupt_path) => {
                            kernal_api::log::tracing::warn!(
                                path = %path.display(),
                                quarantine = %corrupt_path.display(),
                                error = %describe_sqlite_error(&second_err),
                                "quarantined corrupt sqlite database and recreating"
                            );
                        }
                        Err(io_err) => {
                            kernal_api::log::tracing::warn!(
                                path = %path.display(),
                                io_error = %io_err,
                                sqlite_error = %describe_sqlite_error(&second_err),
                                "failed to quarantine corrupt sqlite database"
                            );
                            return Err(second_err);
                        }
                    }
                    open_with_setup(path, busy_timeout, &mut setup)
                }
            }
        }
        Err(err) => Err(err),
    }
}

/// Like [`open_wal_with_setup`], with single-retry quarantine-and-recreate on
/// [`is_corrupt`] (`SQLITE_CORRUPT` / `SQLITE_NOTADB`, soldr#5084).
pub fn open_wal_with_setup_or_recover(
    path: &Path,
    busy_timeout: Duration,
    mut setup: impl FnMut(&mut Connection) -> rusqlite::Result<()>,
) -> rusqlite::Result<Connection> {
    open_with_setup_or_recover(path, busy_timeout, |conn| {
        ensure_wal_journal_mode(conn)?;
        conn.execute_batch("PRAGMA synchronous=NORMAL;")?;
        setup(conn)
    })
}

/// Open an existing SQLite database strictly read-only (`SQLITE_OPEN_READ_ONLY
/// | SQLITE_OPEN_NO_MUTEX`) with an explicit `busy_timeout`.
pub fn open_read_only(path: &Path, busy_timeout: Duration) -> rusqlite::Result<Connection> {
    let flags = OpenFlags::SQLITE_OPEN_READ_ONLY | OpenFlags::SQLITE_OPEN_NO_MUTEX;
    #[expect(
        clippy::disallowed_methods,
        reason = "centralized SQLite read-only open boundary (RUST-036, soldr#4694)"
    )]
    let conn = Connection::open_with_flags(path, flags)?;
    conn.busy_timeout(busy_timeout)?;
    Ok(conn)
}

#[cfg(test)]
mod tests {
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
        assert!(
            ro.execute("INSERT INTO kv(k, v) VALUES('b', 99)", [])
                .is_err(),
            "read-only handle must reject writes"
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
    fn retry_write_txn_survives_multi_thread_write_storm() {
        const THREADS: usize = 8;
        const WRITES_PER_THREAD: usize = 25;

        let dir = kernal_api::fs::TemporaryDirectory::new().expect("tempdir");
        let db_path = dir.path().join("storm.sqlite3");
        {
            let _ = open_wal_with_setup(&db_path, DEFAULT_BUSY_TIMEOUT, |conn| {
                conn.execute_batch(
                    "CREATE TABLE IF NOT EXISTS counters (id INTEGER PRIMARY KEY, n INTEGER NOT NULL);",
                )
            })
            .expect("init storm db");
        }

        let barrier = Arc::new(crate::platform::wait::Barrier::new(THREADS));
        let mut handles = Vec::with_capacity(THREADS);
        for tid in 0..THREADS {
            let db_path = db_path.clone();
            let barrier = Arc::clone(&barrier);
            handles.push(std::thread::spawn(move || {
                // Intentionally tiny SQLite busy_timeout so SQLite itself returns
                // SQLITE_BUSY under contention and `retry_write_txn` must handle it.
                let conn =
                    open_read_write(&db_path, Duration::from_millis(1)).expect("open contender");
                barrier
                    .wait_for(crate::platform::wait::HELPER_JOIN)
                    .expect("barrier wait");
                for step in 0..WRITES_PER_THREAD {
                    let key = (tid * WRITES_PER_THREAD + step) as i64;
                    retry_write_txn(&conn, DEFAULT_BUSY_TIMEOUT, |tx| {
                        tx.execute(
                            "INSERT INTO counters(id, n) VALUES(?1, ?2)",
                            rusqlite::params![key, step as i64],
                        )?;
                        Ok(())
                    })
                    .unwrap_or_else(|err| {
                        panic!(
                            "retry_write_txn failed (thread {tid}, step {step}): {}",
                            describe_sqlite_error(&err)
                        )
                    });
                }
            }));
        }
        for handle in handles {
            crate::platform::wait::join_for(handle, crate::platform::wait::HELPER_JOIN)
                .expect("writer thread must join within budget");
        }

        let check = open_read_only(&db_path, DEFAULT_BUSY_TIMEOUT).expect("open ro");
        let total: i64 = check
            .query_row("SELECT COUNT(*) FROM counters", [], |row| row.get(0))
            .expect("count rows");
        assert_eq!(total, (THREADS * WRITES_PER_THREAD) as i64);
    }

    #[test]
    fn open_wal_with_setup_or_recover_quarantines_notadb_and_corrupt_files() {
        let dir = kernal_api::fs::TemporaryDirectory::new().expect("tempdir");
        let db_path = dir.path().join("disposable.sqlite3");

        // Case 1: garbage bytes -> SQLITE_NOTADB plus stale -wal/-shm sidecars.
        std::fs::write(&db_path, b"this is definitely not a sqlite3 file!").expect("write garbage");
        let wal_path = sibling_path(&db_path, "-wal");
        let shm_path = sibling_path(&db_path, "-shm");
        std::fs::write(&wal_path, b"stale wal bytes").expect("write stale wal");
        std::fs::write(&shm_path, b"stale shm bytes").expect("write stale shm");

        {
            let conn = open_wal_with_setup_or_recover(&db_path, DEFAULT_BUSY_TIMEOUT, |conn| {
                conn.execute_batch("CREATE TABLE IF NOT EXISTS items (id INTEGER PRIMARY KEY);")
            })
            .expect("must recover from SQLITE_NOTADB");
            conn.execute("INSERT INTO items(id) VALUES(1)", [])
                .expect("write after recovery");
        }
        assert!(
            sibling_path(&db_path, ".corrupt").exists(),
            "corrupt file must be quarantined to bounded .corrupt sidecar"
        );

        // Case 2: corrupt the schema B-tree inside a valid SQLite file header -> SQLITE_CORRUPT.
        let mut raw = std::fs::read(&db_path).expect("read valid db");
        assert!(raw.len() >= 4096, "expected at least one 4KiB SQLite page");
        for byte in &mut raw[100..4096] {
            *byte = 0xFF;
        }
        std::fs::write(&db_path, &raw).expect("corrupt page 1 payload");

        let conn = open_wal_with_setup_or_recover(&db_path, DEFAULT_BUSY_TIMEOUT, |conn| {
            conn.execute_batch("CREATE TABLE IF NOT EXISTS items (id INTEGER PRIMARY KEY);")
        })
        .expect("must recover from SQLITE_CORRUPT");
        conn.execute("INSERT INTO items(id) VALUES(2)", [])
            .expect("write after second recovery");
        let count: i64 = conn
            .query_row("SELECT COUNT(*) FROM items", [], |row| row.get(0))
            .expect("count rows");
        assert_eq!(count, 1, "recreated database must start clean");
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

        // Hold an active IMMEDIATE write transaction so another opener attempting
        // a write setup with Duration::ZERO hits SQLITE_BUSY immediately.
        let tx = Transaction::new_unchecked(&holder, TransactionBehavior::Immediate)
            .expect("hold write lock");
        tx.execute("INSERT INTO kv(k) VALUES('in-flight')", [])
            .expect("write in tx");

        let err = open_with_setup_or_recover(&db_path, Duration::ZERO, |conn| {
            conn.execute("INSERT INTO kv(k) VALUES('contender')", [])
                .map(|_| ())
        })
        .expect_err("zero-budget contended write must return SQLITE_BUSY");
        assert!(is_busy(&err), "expected busy error, got: {err}");
        assert!(
            !sibling_path(&db_path, ".corrupt").exists(),
            "SQLITE_BUSY must never quarantine or delete the database"
        );
        drop(tx);

        let verify = open_read_only(&db_path, DEFAULT_BUSY_TIMEOUT).expect("reopen ro");
        let kept: i64 = verify
            .query_row("SELECT COUNT(*) FROM kv WHERE k = 'keep'", [], |r| r.get(0))
            .expect("verify intact row");
        assert_eq!(kept, 1, "original database must remain intact");
    }
}
