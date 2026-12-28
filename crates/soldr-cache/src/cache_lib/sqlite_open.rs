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

use kernal_api::log::tracing;
use rusqlite::{Connection, OpenFlags, Params, Row, Statement, Transaction, TransactionBehavior};
use std::ops::Deref;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, Instant};

/// Strictly read-only SQLite connection returned by [`open_read_only`]
/// (soldr#5130).
///
/// Deliberately omits `Deref<Target = Connection>`, `DerefMut`, `execute`, and
/// `write_txn` so a read-only handle cannot be passed to write-transaction or
/// checkpoint helpers at compile time:
///
/// Enforced by `soldr-daemon/tests/daemon_integration/compile_boundaries.rs`.
///
/// ```compile_fail
/// use std::path::Path;
/// use std::time::Duration;
/// use soldr_cache::cache_lib::sqlite_open::{open_read_only, retry_write_txn};
///
/// fn cannot_write(path: &Path) -> rusqlite::Result<()> {
///     let ro = open_read_only(path, Duration::from_secs(1))?;
///     retry_write_txn(&ro, Duration::from_secs(1), |_| Ok(()))
/// }
/// ```
///
/// ```compile_fail
/// use std::path::Path;
/// use std::time::Duration;
/// use soldr_cache::cache_lib::sqlite_open::open_read_only;
///
/// fn no_write_txn_method(path: &Path) -> rusqlite::Result<()> {
///     let ro = open_read_only(path, Duration::from_secs(1))?;
///     ro.write_txn(Duration::from_secs(1), |_| Ok(()))
/// }
/// ```
#[derive(Debug)]
pub struct ReadOnlyConn(Connection);

impl ReadOnlyConn {
    pub fn query_row<T, P, F>(&self, sql: &str, params: P, f: F) -> rusqlite::Result<T>
    where
        P: Params,
        F: FnOnce(&Row<'_>) -> rusqlite::Result<T>,
    {
        self.0.query_row(sql, params, f)
    }

    pub fn prepare(&self, sql: &str) -> rusqlite::Result<Statement<'_>> {
        self.0.prepare(sql)
    }

    pub fn prepare_cached(&self, sql: &str) -> rusqlite::Result<rusqlite::CachedStatement<'_>> {
        self.0.prepare_cached(sql)
    }

    /// Execute `op` inside a read-only `BEGIN DEFERRED` snapshot transaction,
    /// releasing the snapshot via an RAII `ROLLBACK;` guard on both normal
    /// return and panic unwind.
    pub fn with_read_snapshot<T>(
        &self,
        op: impl FnOnce(&Self) -> rusqlite::Result<T>,
    ) -> rusqlite::Result<T> {
        struct ReadSnapshotGuard<'a>(&'a Connection);
        impl Drop for ReadSnapshotGuard<'_> {
            fn drop(&mut self) {
                let _ = self.0.execute_batch("ROLLBACK;");
            }
        }
        self.0.execute_batch("BEGIN DEFERRED;")?;
        let _guard = ReadSnapshotGuard(&self.0);
        op(self)
    }
}

/// Read-write WAL SQLite connection configured with `busy_timeout` and
/// `TransactionBehavior::Immediate` (soldr#5130).
///
/// Implements `Deref<Target = Connection>` for read queries, deliberately omits
/// `DerefMut` so callers cannot downgrade `TransactionBehavior`, and funnels
/// writes through [`Self::write_txn`] (`BEGIN IMMEDIATE` + jittered busy retry)
/// and checkpoints through [`Self::idle_wal_checkpoint_passive`].
#[derive(Debug)]
pub struct WalReadWriteConn(Connection);

impl Deref for WalReadWriteConn {
    type Target = Connection;

    fn deref(&self) -> &Connection {
        &self.0
    }
}

impl WalReadWriteConn {
    /// Run a `BEGIN IMMEDIATE` write transaction with bounded exponential
    /// backoff and jitter on transient `SQLITE_BUSY` / `SQLITE_LOCKED`.
    pub fn write_txn<T>(
        &self,
        budget: Duration,
        op: impl FnMut(&Transaction<'_>) -> rusqlite::Result<T>,
    ) -> rusqlite::Result<T> {
        retry_write_txn_conn(&self.0, budget, op)
    }

    /// Run an idle-only non-blocking `PRAGMA wal_checkpoint(PASSIVE)`,
    /// yielding immediately if `should_yield()` returns `true`.
    pub fn idle_wal_checkpoint_passive(
        &self,
        should_yield: &dyn Fn() -> bool,
    ) -> rusqlite::Result<bool> {
        if should_yield() {
            return Ok(false);
        }
        let _busy: i32 = self
            .0
            .query_row("PRAGMA wal_checkpoint(PASSIVE)", [], |row| row.get(0))?;
        Ok(true)
    }
}

/// Default busy timeout for correctness-critical read-write databases.
pub const DEFAULT_BUSY_TIMEOUT: Duration = Duration::from_secs(5);

/// Typed classification of [`rusqlite::Error`] driven by [`rusqlite::ErrorCode`]
/// rather than fragile English message substring checks (soldr#5753).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SqliteErrorKind {
    /// Write or lock contention (`SQLITE_BUSY` / `SQLITE_LOCKED`).
    Busy,
    /// On-disk database or WAL corruption (`SQLITE_CORRUPT` / `SQLITE_NOTADB`,
    /// or `SQLITE_ERROR` reporting a malformed database schema).
    Corrupt,
    /// Concurrent idempotent DDL race where another connection already added
    /// the column (`SQLITE_ERROR` with SQLite's `duplicate column name:` diagnostic).
    DuplicateColumn,
    /// Any other SQLite failure.
    Other,
}

/// Classify a [`rusqlite::Error`] by its structured [`rusqlite::ErrorCode`]
/// (and `extended_code` where SQLite uses generic `SQLITE_ERROR` for schema
/// diagnostics) (soldr#5753).
pub fn classify_sqlite_error(error: &rusqlite::Error) -> SqliteErrorKind {
    let rusqlite::Error::SqliteFailure(code, message) = error else {
        return SqliteErrorKind::Other;
    };
    match code.code {
        rusqlite::ErrorCode::DatabaseBusy | rusqlite::ErrorCode::DatabaseLocked => {
            SqliteErrorKind::Busy
        }
        rusqlite::ErrorCode::DatabaseCorrupt | rusqlite::ErrorCode::NotADatabase => {
            SqliteErrorKind::Corrupt
        }
        rusqlite::ErrorCode::Unknown if code.extended_code == rusqlite::ffi::SQLITE_ERROR => {
            let Some(msg) = message.as_deref() else {
                return SqliteErrorKind::Other;
            };
            let lower = msg.to_ascii_lowercase();
            if lower.starts_with("duplicate column name:") {
                SqliteErrorKind::DuplicateColumn
            } else if lower.starts_with("malformed database schema") {
                SqliteErrorKind::Corrupt
            } else {
                SqliteErrorKind::Other
            }
        }
        rusqlite::ErrorCode::InternalMalfunction
        | rusqlite::ErrorCode::PermissionDenied
        | rusqlite::ErrorCode::OperationAborted
        | rusqlite::ErrorCode::OutOfMemory
        | rusqlite::ErrorCode::ReadOnly
        | rusqlite::ErrorCode::OperationInterrupted
        | rusqlite::ErrorCode::SystemIoFailure
        | rusqlite::ErrorCode::NotFound
        | rusqlite::ErrorCode::DiskFull
        | rusqlite::ErrorCode::CannotOpen
        | rusqlite::ErrorCode::FileLockingProtocolFailed
        | rusqlite::ErrorCode::SchemaChanged
        | rusqlite::ErrorCode::TooBig
        | rusqlite::ErrorCode::ConstraintViolation
        | rusqlite::ErrorCode::TypeMismatch
        | rusqlite::ErrorCode::ApiMisuse
        | rusqlite::ErrorCode::NoLargeFileSupport
        | rusqlite::ErrorCode::AuthorizationForStatementDenied
        | rusqlite::ErrorCode::ParameterOutOfRange
        | rusqlite::ErrorCode::Unknown
        | _ => SqliteErrorKind::Other,
    }
}

/// True for the two `rusqlite::Error` shapes SQLite uses for write
/// contention: busy — which covers both a timed-out wait (extended code 5)
/// and the instant WAL snapshot conflict (517) that never waits at all —
/// and locked (a same-connection conflict, e.g. a table locked by an open
/// statement).
///
/// The single busy-detection implementation for this codebase (soldr#3290, soldr#5753).
pub fn is_busy(error: &rusqlite::Error) -> bool {
    classify_sqlite_error(error) == SqliteErrorKind::Busy
}

/// True when `error` is SQLite's idempotent `ALTER TABLE ... ADD COLUMN`
/// race where a concurrent opener already added the column (soldr#5753).
pub fn is_duplicate_column(error: &rusqlite::Error) -> bool {
    classify_sqlite_error(error) == SqliteErrorKind::DuplicateColumn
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

/// True when `error` indicates SQLite on-disk or WAL corruption rather than
/// lock contention, permissions, or disk-full I/O errors (soldr#5084, soldr#5753).
pub fn is_corruption(error: &rusqlite::Error) -> bool {
    classify_sqlite_error(error) == SqliteErrorKind::Corrupt
}

/// Typed [`std::io::Error`] payload preserving the underlying
/// [`rusqlite::Error`] (and its [`rusqlite::ErrorCode`]) across `io::Result`
/// boundaries while rendering the [`describe_sqlite_error`] display text
/// (soldr#5753).
#[derive(Debug)]
pub struct SqliteIoError(pub rusqlite::Error);

impl std::fmt::Display for SqliteIoError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "sqlite: {}", describe_sqlite_error(&self.0))
    }
}

impl std::error::Error for SqliteIoError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        Some(&self.0)
    }
}

/// Wrap `error` as a [`std::io::Error`] without discarding its typed
/// [`rusqlite::ErrorCode`].
pub fn into_io_error(error: rusqlite::Error) -> std::io::Error {
    std::io::Error::other(SqliteIoError(error))
}

/// Extract and classify a [`rusqlite::Error`] carried inside a
/// [`std::io::Error`] created by [`into_io_error`] (or wrapping
/// `rusqlite::Error` directly).
pub fn classify_io_error(error: &std::io::Error) -> Option<SqliteErrorKind> {
    let inner = error.get_ref()?;
    if let Some(wrapped) = inner.downcast_ref::<SqliteIoError>() {
        return Some(classify_sqlite_error(&wrapped.0));
    }
    if let Some(raw) = inner.downcast_ref::<rusqlite::Error>() {
        return Some(classify_sqlite_error(raw));
    }
    None
}

/// True when `error` wraps a `SQLITE_BUSY` or `SQLITE_LOCKED` failure.
pub fn is_busy_io(error: &std::io::Error) -> bool {
    classify_io_error(error) == Some(SqliteErrorKind::Busy)
}

/// Fast lock-free pseudo-random jitter in `[base / 2, base]` to break lockstep
/// wakeups when dozens of parallel processes contend on one SQLite DB
/// (soldr#5083).
fn jittered_backoff(base: Duration) -> Duration {
    static COUNTER: AtomicU64 = AtomicU64::new(0x9e37_79b9_7f4a_7c15);
    let pid = u64::from(std::process::id());
    let tick = COUNTER.fetch_add(1, Ordering::Relaxed);
    let mut x = tick
        .wrapping_mul(0x517c_c1b7_2722_0a95)
        .wrapping_add(pid.wrapping_mul(0x94d0_49bb_1331_11eb));
    x ^= x >> 30;
    x = x.wrapping_mul(0xbf58_476d_1ce4_e5b9);
    x ^= x >> 27;
    x = x.wrapping_mul(0x94d0_49bb_1331_11eb);
    x ^= x >> 31;
    let base_us = base.as_micros().max(1) as u64;
    let half = base_us / 2;
    let span = (base_us - half).max(1);
    Duration::from_micros(half + (x % span))
}

/// Retry a SQLite setup operation while it returns `SQLITE_BUSY` /
/// `SQLITE_LOCKED` within `busy`, using bounded exponential backoff with jitter
/// (soldr#4684, soldr#5083).
///
/// On a brand-new database still in rollback-journal mode, concurrent openers
/// running `PRAGMA journal_mode=WAL` or `CREATE TABLE IF NOT EXISTS` can both
/// hold `SHARED` and attempt to upgrade to `RESERVED`/`EXCLUSIVE`; SQLite
/// returns `SQLITE_BUSY` (extended code 5) *immediately* without invoking the
/// busy handler on a lock-upgrade deadlock. Retrying with jittered backoff lets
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
                let remaining = busy.saturating_sub(started.elapsed());
                if remaining.is_zero() {
                    return Err(error);
                }
                std::thread::sleep(jittered_backoff(backoff).min(remaining));
                backoff = (backoff * 2).min(Duration::from_millis(25));
            }
            Err(error) => return Err(error),
        }
    }
}

/// Internal `BEGIN IMMEDIATE` retried write transaction helper used by
/// [`WalReadWriteConn::write_txn`] and setup-time legacy migrations inside
/// `cache_lib`.
pub(super) fn retry_write_txn_conn<T>(
    conn: &Connection,
    budget: Duration,
    mut op: impl FnMut(&Transaction<'_>) -> rusqlite::Result<T>,
) -> rusqlite::Result<T> {
    retry_on_busy(budget, || {
        #[expect(
            clippy::disallowed_methods,
            reason = "centralized BEGIN IMMEDIATE write-txn boundary (soldr#5083, soldr#5130)"
        )]
        let tx = Transaction::new_unchecked(conn, TransactionBehavior::Immediate)?;
        let value = op(&tx)?;
        tx.commit()?;
        Ok(value)
    })
}

/// Run a write transaction (`BEGIN IMMEDIATE`) with bounded exponential backoff
/// and jitter on transient `SQLITE_BUSY` / `SQLITE_LOCKED` (soldr#5083).
///
/// Requires a [`WalReadWriteConn`] so a [`ReadOnlyConn`] is rejected at compile
/// time (soldr#5130).
pub fn retry_write_txn<T>(
    conn: &WalReadWriteConn,
    budget: Duration,
    op: impl FnMut(&Transaction<'_>) -> rusqlite::Result<T>,
) -> rusqlite::Result<T> {
    conn.write_txn(budget, op)
}

/// Run an idle-only non-blocking `PRAGMA wal_checkpoint(PASSIVE)` on `conn`,
/// yielding immediately if `should_yield()` reports an active compile or
/// shutdown (soldr#4704, soldr#5081, soldr#5085).
///
/// Requires a [`WalReadWriteConn`] so a [`ReadOnlyConn`] is rejected at compile
/// time (soldr#5130).
pub fn idle_wal_checkpoint_passive_in(
    conn: &WalReadWriteConn,
    should_yield: &dyn Fn() -> bool,
) -> rusqlite::Result<bool> {
    conn.idle_wal_checkpoint_passive(should_yield)
}

/// Default `-wal` size threshold above which confirmed-idle maintenance runs a
/// bounded `PRAGMA wal_checkpoint(TRUNCATE)` to reclaim dead high-water WAL
/// tails (soldr#5768, T6-2).
pub const IDLE_WAL_TRUNCATE_THRESHOLD_BYTES: u64 = 32 * 1024 * 1024;

/// Short busy timeout for idle WAL truncation so an arriving reader/writer is
/// never stalled behind a `TRUNCATE` checkpoint.
const IDLE_WAL_TRUNCATE_BUSY_TIMEOUT: Duration = Duration::from_millis(50);

/// Confirmed-idle WAL truncation boundary (soldr#5768, T6-2).
///
/// The ONLY production site permitted to execute `PRAGMA wal_checkpoint(TRUNCATE)`
/// (enforced by `state_store_tests::no_production_sqlite_store_sets_locking_mode_exclusive_or_wal_checkpoint_truncate`).
///
/// Immediately yields (`Ok(false)`) when `should_yield()` is true or the `-wal`
/// sidecar is missing / at or below `max_bytes`. Uses a short 50 ms busy
/// timeout so concurrent readers/writers are never blocked; busy contention
/// yields cleanly as `Ok(false)`.
pub fn idle_wal_truncate_if_oversized(
    db_path: &Path,
    max_bytes: u64,
    should_yield: &dyn Fn() -> bool,
) -> rusqlite::Result<bool> {
    if should_yield() {
        return Ok(false);
    }
    let wal_path = sidecar_path(db_path, "-wal");
    let wal_len = match std::fs::metadata(&wal_path) {
        Ok(meta) => meta.len(),
        Err(_) => return Ok(false),
    };
    if wal_len <= max_bytes {
        return Ok(false);
    }
    let conn = match open_read_write(db_path, IDLE_WAL_TRUNCATE_BUSY_TIMEOUT) {
        Ok(conn) => conn,
        Err(error) if is_busy(&error) => return Ok(false),
        Err(error) => return Err(error),
    };
    if should_yield() {
        return Ok(false);
    }
    match conn.query_row("PRAGMA wal_checkpoint(TRUNCATE)", [], |row| {
        Ok((
            row.get::<_, i32>(0)?,
            row.get::<_, i32>(1)?,
            row.get::<_, i32>(2)?,
        ))
    }) {
        Ok((busy, _log_frames, _checkpointed)) => Ok(busy == 0),
        Err(error) if is_busy(&error) => Ok(false),
        Err(error) => Err(error),
    }
}

/// Open an in-memory read-write SQLite database configured with
/// `TransactionBehavior::Immediate`, wrapped as a [`WalReadWriteConn`].
pub fn open_in_memory_with_setup(
    mut setup: impl FnMut(&mut Connection) -> rusqlite::Result<()>,
) -> rusqlite::Result<WalReadWriteConn> {
    let mut conn = Connection::open_in_memory()?;
    conn.set_transaction_behavior(TransactionBehavior::Immediate);
    setup(&mut conn)?;
    Ok(WalReadWriteConn(conn))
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
) -> rusqlite::Result<WalReadWriteConn> {
    open_with_setup(path, busy_timeout, |conn| {
        let _mode: String = conn.query_row("PRAGMA journal_mode=WAL", [], |row| row.get(0))?;
        conn.execute_batch("PRAGMA synchronous=NORMAL;")?;
        setup(conn)
    })
    .map(WalReadWriteConn)
}

/// Open a WAL-mode SQLite database (`PRAGMA journal_mode=WAL; PRAGMA
/// synchronous=NORMAL;`) with `busy_timeout` and `TransactionBehavior::Immediate`.
pub fn open_wal(path: &Path, busy_timeout: Duration) -> rusqlite::Result<WalReadWriteConn> {
    open_wal_with_setup(path, busy_timeout, |_| Ok(()))
}

fn recovery_lock_path(db_path: &Path) -> PathBuf {
    let mut os = db_path.as_os_str().to_os_string();
    os.push(".recover.lock");
    PathBuf::from(os)
}

fn sidecar_path(db_path: &Path, suffix: &str) -> PathBuf {
    let mut os = db_path.as_os_str().to_os_string();
    os.push(suffix);
    PathBuf::from(os)
}

/// Exclusive cross-process lock proof on `<db>.recover.lock` (soldr#5095,
/// soldr#5134).
///
/// [`quarantine_corrupt_files`] accepts only `&RecoveryLockGuard`, making an
/// unlocked corruption quarantine a compile-time error:
///
/// Enforced by `soldr-daemon/tests/daemon_integration/compile_boundaries.rs`.
///
/// ```compile_fail
/// use std::path::Path;
/// soldr_cache::cache_lib::sqlite_open::quarantine_corrupt_files(Path::new("/tmp/foo.sqlite3"));
/// ```
pub struct RecoveryLockGuard {
    _lock: kernal_api::platform::fs::OwnedFileLock,
    db_path: PathBuf,
}

impl RecoveryLockGuard {
    /// Acquire the exclusive recovery lock for `db_path` within `budget`,
    /// returning `None` (fail closed) if the lock file cannot be opened or the
    /// lock cannot be acquired in time.
    pub fn acquire(db_path: &Path, budget: Duration) -> Option<Self> {
        let lock_path = recovery_lock_path(db_path);
        let lock_file = std::fs::OpenOptions::new()
            .create(true)
            .read(true)
            .write(true)
            .truncate(false)
            .open(&lock_path)
            .ok()?;
        let lock = kernal_api::platform::fs::lock_exclusive_owned_for(lock_file, budget).ok()?;
        Some(Self {
            _lock: lock,
            db_path: db_path.to_path_buf(),
        })
    }

    /// Database path protected by this recovery lock.
    #[must_use]
    pub fn db_path(&self) -> &Path {
        &self.db_path
    }
}

/// Quarantine `<db>` and its SQLite sidecars (`-wal`, `-shm`, `-journal`)
/// while holding [`RecoveryLockGuard`] (soldr#5095, soldr#5134).
pub fn quarantine_corrupt_files(guard: &RecoveryLockGuard) {
    let db_path = guard.db_path();
    for suffix in ["", "-wal", "-shm", "-journal"] {
        let src = sidecar_path(db_path, suffix);
        if !src.exists() {
            continue;
        }
        let dst = sidecar_path(&src, ".corrupt");
        let _ = std::fs::remove_file(&dst);
        if std::fs::rename(&src, &dst).is_err() {
            let _ = std::fs::remove_file(&src);
        }
    }
}

fn open_and_probe(
    path: &Path,
    busy_timeout: Duration,
    setup: &mut impl FnMut(&mut Connection) -> rusqlite::Result<()>,
) -> rusqlite::Result<Connection> {
    open_with_setup(path, busy_timeout, |conn| {
        // Lightweight header/schema probe so a corrupt page-1 or torn WAL is
        // surfaced right at open before setup runs (soldr#5084).
        let _tables: i64 =
            conn.query_row("SELECT count(*) FROM sqlite_master", [], |row| row.get(0))?;
        setup(conn)
    })
}

/// Open a disposable SQLite database with `setup`, automatically quarantining
/// and recreating `<path>` (plus `-wal`/`-shm`/`-journal`) at most once when
/// SQLite reports `SQLITE_CORRUPT` or `SQLITE_NOTADB` (soldr#5084).
///
/// Callers using this lower-level entry point (to preserve a read-only
/// `user_version` fast path) are responsible for ensuring `PRAGMA
/// journal_mode=WAL` inside `setup`; callers that do not manage their own
/// fast path should prefer [`open_wal_with_setup_or_recover`].
///
/// Non-corruption errors (`SQLITE_BUSY`, permissions, disk-full) are returned
/// unchanged without touching on-disk files.
pub fn open_with_setup_or_recover(
    path: &Path,
    busy_timeout: Duration,
    mut setup: impl FnMut(&mut Connection) -> rusqlite::Result<()>,
) -> rusqlite::Result<WalReadWriteConn> {
    match open_and_probe(path, busy_timeout, &mut setup) {
        Ok(conn) => Ok(WalReadWriteConn(conn)),
        Err(first_err) if is_corruption(&first_err) => {
            let lock_budget = busy_timeout.min(Duration::from_secs(5));
            let Some(recovery_guard) = RecoveryLockGuard::acquire(path, lock_budget) else {
                // Fail closed (soldr#5095): never quarantine unlocked when the
                // recovery lock cannot be created or acquired.
                return Err(first_err);
            };
            // A sibling process may already have quarantined and rebuilt the DB
            // while we waited for the recovery lock; retry before quarantining.
            match open_and_probe(path, busy_timeout, &mut setup) {
                Ok(conn) => Ok(WalReadWriteConn(conn)),
                Err(second_err) if is_corruption(&second_err) => {
                    tracing::warn!(
                        db = %path.display(),
                        error = %describe_sqlite_error(&second_err),
                        "quarantining corrupt disposable SQLite store and recreating (soldr#5084)"
                    );
                    quarantine_corrupt_files(&recovery_guard);
                    open_and_probe(path, busy_timeout, &mut setup).map(WalReadWriteConn)
                }
                Err(other) => Err(other),
            }
        }
        Err(other) => Err(other),
    }
}

/// WAL-mode variant of [`open_with_setup_or_recover`] (soldr#5084).
pub fn open_wal_with_setup_or_recover(
    path: &Path,
    busy_timeout: Duration,
    mut setup: impl FnMut(&mut Connection) -> rusqlite::Result<()>,
) -> rusqlite::Result<WalReadWriteConn> {
    open_with_setup_or_recover(path, busy_timeout, |conn| {
        let mode: String = conn.query_row("PRAGMA journal_mode", [], |row| row.get(0))?;
        if !mode.eq_ignore_ascii_case("wal") {
            let _switched: String =
                conn.query_row("PRAGMA journal_mode=WAL", [], |row| row.get(0))?;
        }
        conn.execute_batch("PRAGMA synchronous=NORMAL;")?;
        setup(conn)
    })
}

/// Open an existing SQLite database strictly read-only (`SQLITE_OPEN_READ_ONLY
/// | SQLITE_OPEN_NO_MUTEX`) with an explicit `busy_timeout`.
pub fn open_read_only(path: &Path, busy_timeout: Duration) -> rusqlite::Result<ReadOnlyConn> {
    let flags = OpenFlags::SQLITE_OPEN_READ_ONLY | OpenFlags::SQLITE_OPEN_NO_MUTEX;
    #[expect(
        clippy::disallowed_methods,
        reason = "centralized SQLite read-only open boundary (RUST-036, soldr#4694)"
    )]
    let conn = Connection::open_with_flags(path, flags)?;
    conn.busy_timeout(busy_timeout)?;
    Ok(ReadOnlyConn(conn))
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
        let busy = rusqlite::Error::SqliteFailure(
            rusqlite::ffi::Error::new(rusqlite::ffi::SQLITE_BUSY),
            None,
        );
        let perm = rusqlite::Error::SqliteFailure(
            rusqlite::ffi::Error::new(rusqlite::ffi::SQLITE_PERM),
            None,
        );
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
                let count: i64 =
                    ro.query_row("SELECT COUNT(*) FROM blob_kv", [], |row| row.get(0))?;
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
        let _held = kernal_api::platform::fs::try_lock_exclusive_owned(lock_file)
            .expect("hold recovery lock");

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
}
