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

use rusqlite::{Connection, OpenFlags, TransactionBehavior};
use std::path::Path;
use std::time::{Duration, Instant};

/// Default busy timeout for correctness-critical read-write databases.
pub const DEFAULT_BUSY_TIMEOUT: Duration = Duration::from_secs(5);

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
        _ => "",
    };
    format!("{text} (sqlite extended code {}{name})", code.extended_code)
}

/// Retry a SQLite setup operation while it returns `SQLITE_BUSY` /
/// `SQLITE_LOCKED` within `busy` (soldr#4684).
///
/// On a brand-new database still in rollback-journal mode, concurrent openers
/// running `PRAGMA journal_mode=WAL` or `CREATE TABLE IF NOT EXISTS` can both
/// hold `SHARED` and attempt to upgrade to `RESERVED`/`EXCLUSIVE`; SQLite
/// returns `SQLITE_BUSY` (extended code 5) *immediately* without invoking the
/// busy handler on a lock-upgrade deadlock. Retrying with a short backoff lets
/// one opener complete journal-mode transition and schema creation while peers
/// succeed immediately after.
///
/// When `busy` is `Duration::ZERO`, `op` executes exactly once and any error is
/// returned immediately without sleeping.
pub fn retry_on_busy<T>(
    busy: Duration,
    mut op: impl FnMut() -> rusqlite::Result<T>,
) -> rusqlite::Result<T> {
    let started = Instant::now();
    let mut backoff = Duration::from_millis(1);
    loop {
        match op() {
            Ok(value) => return Ok(value),
            Err(error) if is_busy(&error) && started.elapsed() < busy => {
                std::thread::sleep(backoff);
                backoff = (backoff * 2).min(Duration::from_millis(25));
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

/// Open a WAL-mode SQLite database (`PRAGMA journal_mode=WAL; PRAGMA
/// synchronous=NORMAL;`) with `busy_timeout`, `TransactionBehavior::Immediate`,
/// and retried pragma + schema setup under [`retry_on_busy`].
pub fn open_wal_with_setup(
    path: &Path,
    busy_timeout: Duration,
    mut setup: impl FnMut(&mut Connection) -> rusqlite::Result<()>,
) -> rusqlite::Result<Connection> {
    open_with_setup(path, busy_timeout, |conn| {
        let _mode: String = conn.query_row("PRAGMA journal_mode=WAL", [], |row| row.get(0))?;
        conn.execute_batch("PRAGMA synchronous=NORMAL;")?;
        setup(conn)
    })
}

/// Open a WAL-mode SQLite database (`PRAGMA journal_mode=WAL; PRAGMA
/// synchronous=NORMAL;`) with `busy_timeout` and `TransactionBehavior::Immediate`.
pub fn open_wal(path: &Path, busy_timeout: Duration) -> rusqlite::Result<Connection> {
    open_wal_with_setup(path, busy_timeout, |_| Ok(()))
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
}
