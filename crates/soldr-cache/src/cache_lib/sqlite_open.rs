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
use std::num::{NonZeroU32, NonZeroU64};
use std::ops::Deref;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, Instant};

pub use soldr_platform::fs::page_cache::try_set_nocow_on_empty_dir_or_file;

/// Bounded non-blocking PASSIVE auto-checkpoint threshold in WAL pages
/// (~8 MiB at SQLite's 4 KiB default page size, soldr#5768 T6-1, soldr#5833).
pub const WAL_AUTOCHECKPOINT_PAGES: u32 = 2_000;

/// Upper bound on SQLite `-wal` file size retained after reset/truncation
/// (16 MiB, soldr#5768 T6-2, soldr#5833).
pub const WAL_JOURNAL_SIZE_LIMIT_BYTES: u64 = 16 * 1024 * 1024;

/// Durability policy for a bounded WAL SQLite connection (soldr#5833, Adv-6.2).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum WalDurability {
    /// Safe WAL durability (`PRAGMA synchronous=NORMAL`). Required for
    /// lease/catalog databases and whenever `DurabilityMode::Strict` is active.
    Normal,
    /// Disposable telemetry-only fast path (`PRAGMA synchronous=OFF` when
    /// `DurabilityMode::current() != DurabilityMode::Strict`; automatically
    /// promoted to `NORMAL` under `DurabilityMode::Strict`).
    DisposableAsync,
}

/// Typed WAL pragma contract enforced by [`WalBoundedConn`] and centralized
/// openers (soldr#5833, ST-16).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct WalPolicy {
    pub durability: WalDurability,
    pub autocheckpoint_pages: NonZeroU32,
    pub journal_size_limit_bytes: NonZeroU64,
    pub mmap_size_bytes: Option<i64>,
}

impl WalPolicy {
    /// Default durable WAL policy (`synchronous=NORMAL`, `wal_autocheckpoint=2000`,
    /// `journal_size_limit=16 MiB`, `NO_CKPT_ON_CLOSE=true`).
    #[must_use]
    pub const fn durable_default() -> Self {
        Self {
            durability: WalDurability::Normal,
            autocheckpoint_pages: NonZeroU32::new(WAL_AUTOCHECKPOINT_PAGES).unwrap(),
            journal_size_limit_bytes: NonZeroU64::new(WAL_JOURNAL_SIZE_LIMIT_BYTES).unwrap(),
            mmap_size_bytes: None,
        }
    }

    /// Disposable telemetry WAL policy (`synchronous=OFF` unless
    /// `DurabilityMode::Strict`, `wal_autocheckpoint=2000`,
    /// `journal_size_limit=16 MiB`, `NO_CKPT_ON_CLOSE=true`).
    #[must_use]
    pub const fn disposable_telemetry(mmap_size_bytes: Option<i64>) -> Self {
        Self {
            durability: WalDurability::DisposableAsync,
            autocheckpoint_pages: NonZeroU32::new(WAL_AUTOCHECKPOINT_PAGES).unwrap(),
            journal_size_limit_bytes: NonZeroU64::new(WAL_JOURNAL_SIZE_LIMIT_BYTES).unwrap(),
            mmap_size_bytes,
        }
    }

    /// Effective `PRAGMA synchronous` value for the current process durability
    /// mode: never returns `OFF` under `DurabilityMode::Strict` or
    /// [`WalDurability::Normal`].
    #[must_use]
    pub fn effective_synchronous_pragma(self) -> &'static str {
        use soldr_platform::durability::DurabilityMode;
        match self.durability {
            WalDurability::Normal => "NORMAL",
            WalDurability::DisposableAsync => {
                if DurabilityMode::current() == DurabilityMode::Strict {
                    "NORMAL"
                } else {
                    "OFF"
                }
            }
        }
    }
}

/// Apply bounded WAL connection-local pragmas and `NO_CKPT_ON_CLOSE` (including
/// under `DurabilityMode::Strict`, soldr#5833 Adv-6.2 / Adv-6.5).
pub fn apply_wal_bounds(conn: &Connection, policy: WalPolicy) -> rusqlite::Result<()> {
    let sync = policy.effective_synchronous_pragma();
    let autockpt = policy.autocheckpoint_pages.get();
    let journal_limit = policy.journal_size_limit_bytes.get();
    conn.execute_batch(&format!(
        "PRAGMA synchronous={sync}; \
         PRAGMA wal_autocheckpoint={autockpt}; \
         PRAGMA journal_size_limit={journal_limit};"
    ))?;
    conn.set_db_config(
        rusqlite::config::DbConfig::SQLITE_DBCONFIG_NO_CKPT_ON_CLOSE,
        true,
    )?;
    if let Some(mmap_bytes) = policy.mmap_size_bytes {
        let _ = conn.execute_batch(&format!("PRAGMA mmap_size={mmap_bytes};"));
    }
    Ok(())
}

/// Best-effort Btrfs `FS_NOCOW_FL` preparation for a newly created SQLite
/// database file (soldr#5833, Adv-6.1).
///
/// Only touches the database file itself (never a shared parent directory that
/// may contain CoW-reflinkable subtrees), creating a 0-byte file on Btrfs when
/// absent and applying `FS_NOCOW_FL` before SQLite writes page 1. No-op on
/// ext4, non-Linux platforms, or already-populated files.
pub fn prepare_nocow_sqlite_path(db_path: &Path) -> bool {
    if !soldr_platform::fs::page_cache::is_btrfs_path(db_path) {
        return false;
    }
    if !db_path.exists() {
        if let Some(parent) = db_path.parent() {
            let _ = std::fs::create_dir_all(parent);
        }
        let _ = std::fs::OpenOptions::new()
            .create_new(true)
            .write(true)
            .open(db_path);
    }
    try_set_nocow_on_empty_dir_or_file(db_path)
}

/// Strong-typed bounded WAL SQLite connection (soldr#5833, ST-16).
///
/// Deliberately omits `Deref<Target = Connection>`, `DerefMut`, `execute`, and
/// `execute_batch` so callers cannot bypass [`Self::write_txn`] (`BEGIN
/// IMMEDIATE` + busy retry) or sabotage bounded WAL pragmas
/// (`wal_autocheckpoint`, `journal_size_limit`, `NO_CKPT_ON_CLOSE`).
/// Constructible only through [`open_wal_bounded`],
/// [`open_wal_bounded_or_recover`], or [`open_wal_bounded_in_memory`].
#[derive(Debug)]
pub struct WalBoundedConn {
    conn: Connection,
    policy: WalPolicy,
}

impl WalBoundedConn {
    /// Policy enforced on this connection.
    #[must_use]
    pub const fn policy(&self) -> WalPolicy {
        self.policy
    }

    pub fn query_row<T, P, F>(&self, sql: &str, params: P, f: F) -> rusqlite::Result<T>
    where
        P: Params,
        F: FnOnce(&Row<'_>) -> rusqlite::Result<T>,
    {
        self.conn.query_row(sql, params, f)
    }

    pub fn prepare(&self, sql: &str) -> rusqlite::Result<Statement<'_>> {
        self.conn.prepare(sql)
    }

    pub fn prepare_cached(&self, sql: &str) -> rusqlite::Result<rusqlite::CachedStatement<'_>> {
        self.conn.prepare_cached(sql)
    }

    /// Update this connection's `busy_timeout`.
    pub fn set_busy_timeout(&self, timeout: Duration) -> rusqlite::Result<()> {
        self.conn.busy_timeout(timeout)
    }

    /// Execute `op` inside a read-only `BEGIN DEFERRED` snapshot transaction,
    /// releasing the snapshot via an RAII `ROLLBACK;` guard on normal return or
    /// panic unwind.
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
        self.conn.execute_batch("BEGIN DEFERRED;")?;
        let _guard = ReadSnapshotGuard(&self.conn);
        op(self)
    }

    /// Run a `BEGIN IMMEDIATE` write transaction with bounded exponential
    /// backoff and jitter on transient `SQLITE_BUSY` / `SQLITE_LOCKED`.
    pub fn write_txn<T>(
        &self,
        budget: Duration,
        op: impl FnMut(&Transaction<'_>) -> rusqlite::Result<T>,
    ) -> rusqlite::Result<T> {
        retry_write_txn_conn(&self.conn, budget, op)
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
            .conn
            .query_row("PRAGMA wal_checkpoint(PASSIVE)", [], |row| row.get(0))?;
        Ok(true)
    }

    pub(super) fn as_connection(&self) -> &Connection {
        &self.conn
    }

    #[cfg(test)]
    pub(crate) fn as_raw_connection_for_test(&self) -> &Connection {
        &self.conn
    }
}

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

/// True when the on-disk SQLite file header (`bytes 18..=19`) declares WAL
/// format version `(2, 2)`. Non-WAL rollback-journal databases (`(1, 1)`)
/// return `false` even if an orphan `-wal` sidecar sits alongside them.
fn db_header_is_wal(db_path: &Path) -> bool {
    use std::io::Read;
    let Ok(mut file) = std::fs::File::open(db_path) else {
        return false;
    };
    let mut header = [0_u8; 20];
    if file.read_exact(&mut header).is_err() {
        return false;
    }
    header.starts_with(b"SQLite format 3\0") && header[18] == 2 && header[19] == 2
}

/// Interpret the `(busy, log_frames, checkpointed)` triple returned by
/// `PRAGMA wal_checkpoint(TRUNCATE)` (soldr#5833, Adv-6.3).
///
/// Non-WAL databases return `(0, -1, -1)`; require `busy == 0`,
/// `log_frames >= 0`, and `checkpointed == log_frames`.
fn wal_checkpoint_truncate_succeeded(busy: i32, log_frames: i32, checkpointed: i32) -> bool {
    busy == 0 && log_frames >= 0 && checkpointed == log_frames
}

/// Confirmed-idle WAL truncation boundary (soldr#5768, T6-2).
///
/// The ONLY production site permitted to execute `PRAGMA wal_checkpoint(TRUNCATE)`
/// (enforced by `state_store_tests::no_production_sqlite_store_sets_locking_mode_exclusive_or_wal_checkpoint_truncate`).
///
/// Immediately yields (`Ok(false)`) when `should_yield()` is true, the DB is
/// not in WAL format, or the `-wal` sidecar is missing / at or below
/// `max_bytes`. Uses a short 50 ms busy timeout with `NO_CKPT_ON_CLOSE` so
/// concurrent readers/writers are never blocked; busy contention yields
/// cleanly as `Ok(false)`.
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
    if !db_header_is_wal(db_path) {
        return Ok(false);
    }
    let conn = match open_read_write(db_path, IDLE_WAL_TRUNCATE_BUSY_TIMEOUT) {
        Ok(conn) => conn,
        Err(error) if is_busy(&error) => return Ok(false),
        Err(error) => return Err(error),
    };
    // soldr#5833 (Adv-6.3): configure NO_CKPT_ON_CLOSE BEFORE any yield check
    // so yielding or returning on SQLITE_BUSY never triggers an implicit
    // close-checkpoint at default `synchronous=FULL` on drop.
    conn.set_db_config(
        rusqlite::config::DbConfig::SQLITE_DBCONFIG_NO_CKPT_ON_CLOSE,
        true,
    )?;
    let _ = conn.execute_batch("PRAGMA synchronous=NORMAL;");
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
        Ok((busy, log_frames, checkpointed)) => Ok(wal_checkpoint_truncate_succeeded(
            busy,
            log_frames,
            checkpointed,
        )),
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
    let _ = prepare_nocow_sqlite_path(path);
    #[expect(
        clippy::disallowed_methods,
        reason = "centralized SQLite read-write open boundary (RUST-036, soldr#4694)"
    )]
    let mut conn = Connection::open(path)?;
    conn.set_transaction_behavior(TransactionBehavior::Immediate);
    conn.busy_timeout(busy_timeout)?;
    Ok(conn)
}

/// Open a WAL-mode SQLite database enforcing [`WalPolicy`] (`journal_mode=WAL`,
/// `wal_autocheckpoint`, `journal_size_limit`, `NO_CKPT_ON_CLOSE`,
/// `auto_vacuum=INCREMENTAL` on fresh DBs, and Btrfs `FS_NOCOW_FL`) both before
/// and after `setup`, returning a strong-typed [`WalBoundedConn`] (soldr#5833).
pub fn open_wal_bounded(
    path: &Path,
    busy_timeout: Duration,
    policy: WalPolicy,
    mut setup: impl FnMut(&mut Connection) -> rusqlite::Result<()>,
) -> rusqlite::Result<WalBoundedConn> {
    let conn = open_with_setup(path, busy_timeout, |conn| {
        apply_wal_bounds(conn, policy)?;
        let mode: String = conn.query_row("PRAGMA journal_mode", [], |row| row.get(0))?;
        if !mode.eq_ignore_ascii_case("wal") {
            let page_count: i64 = conn.query_row("PRAGMA page_count", [], |row| row.get(0))?;
            if page_count == 0 {
                conn.execute_batch("PRAGMA auto_vacuum = INCREMENTAL;")?;
            }
            let _switched: String =
                conn.query_row("PRAGMA journal_mode=WAL", [], |row| row.get(0))?;
        }
        setup(conn)?;
        // Re-enforce bounds after user setup so setup cannot accidentally
        // disable autocheckpoint, journal_size_limit, or NO_CKPT_ON_CLOSE.
        apply_wal_bounds(conn, policy)
    })?;
    Ok(WalBoundedConn { conn, policy })
}

/// Open an in-memory bounded WAL connection for tests.
pub fn open_wal_bounded_in_memory(
    policy: WalPolicy,
    mut setup: impl FnMut(&mut Connection) -> rusqlite::Result<()>,
) -> rusqlite::Result<WalBoundedConn> {
    let mut conn = Connection::open_in_memory()?;
    conn.set_transaction_behavior(TransactionBehavior::Immediate);
    apply_wal_bounds(&conn, policy)?;
    setup(&mut conn)?;
    apply_wal_bounds(&conn, policy)?;
    Ok(WalBoundedConn { conn, policy })
}

/// Open a disposable bounded WAL SQLite database with one-shot locked
/// corruption quarantine-and-recreate, returning a strong-typed
/// [`WalBoundedConn`] (soldr#5084, soldr#5833).
pub fn open_wal_bounded_or_recover(
    path: &Path,
    busy_timeout: Duration,
    policy: WalPolicy,
    mut setup: impl FnMut(&mut Connection) -> rusqlite::Result<()>,
) -> rusqlite::Result<WalBoundedConn> {
    let wrapped = open_with_setup_or_recover(path, busy_timeout, |conn| {
        apply_wal_bounds(conn, policy)?;
        let mode: String = conn.query_row("PRAGMA journal_mode", [], |row| row.get(0))?;
        if !mode.eq_ignore_ascii_case("wal") {
            let page_count: i64 = conn.query_row("PRAGMA page_count", [], |row| row.get(0))?;
            if page_count == 0 {
                conn.execute_batch("PRAGMA auto_vacuum = INCREMENTAL;")?;
            }
            let _switched: String =
                conn.query_row("PRAGMA journal_mode=WAL", [], |row| row.get(0))?;
        }
        setup(conn)?;
        apply_wal_bounds(conn, policy)
    })?;
    Ok(WalBoundedConn {
        conn: wrapped.0,
        policy,
    })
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
        apply_wal_bounds(conn, WalPolicy::durable_default())?;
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
        // Apply connection-local bounded WAL defaults (wal_autocheckpoint=2000,
        // journal_size_limit=16 MiB, NO_CKPT_ON_CLOSE=true) before probing so
        // every store using open_with_setup_or_recover inherits W7 bounds
        // automatically (soldr#5833, Adv-6.5).
        apply_wal_bounds(conn, WalPolicy::durable_default())?;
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
        apply_wal_bounds(conn, WalPolicy::durable_default())?;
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
#[path = "sqlite_open_tests.rs"]
mod tests;
