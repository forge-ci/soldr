//! SQLite-backed domain-scoped state stores for soldr (`builds.sqlite3`,
//! `events.sqlite3`, `targets.sqlite3`, `cook.sqlite3`, `state.sqlite3`).
//!
//! Replaces the redb store (and the whole `redb_lock` retry/breaker
//! apparatus that compensated for it). redb's `Database::open` takes an
//! exclusive whole-file lock, so every concurrent reader — a `soldr gc
//! list` racing the daemon, two IPC handlers on different tokio workers,
//! the per-compile wrapper touch racing either — was a lock-contention
//! incident that needed retries, backoff, circuit breakers, forensics
//! logs, and daemon-mediated read routing to paper over. SQLite in WAL
//! mode gives concurrent readers alongside a single writer natively, and
//! `busy_timeout` makes writer-vs-writer contention a bounded wait inside
//! the library instead of a failed open:
//!
//! * Readers never block writers and writers never block readers (WAL).
//! * A second writer waits up to the busy timeout, then errors — no
//!   silent drop, no per-caller retry loop.
//! * Handles are cheap per-operation connections; there is no process-wide
//!   open mutex and no cross-process "database already open" failure mode.
//!
//! Each domain's tables are created on open via `DbDomain::ensure_schema`,
//! so no read path ever needs a write transaction to guarantee a table
//! exists (the soldr#2224 concern the old module handled with per-module
//! `read_table` dances).
//!
//! ## Every transaction on this store is `BEGIN IMMEDIATE` (soldr#3288/#3290)
//!
//! WAL mode permits exactly one writer at a time. rusqlite's default
//! `unchecked_transaction()` opens with `BEGIN DEFERRED`, which takes no
//! lock at all: a transaction that first reads (pinning a WAL snapshot)
//! and later writes has to *upgrade* mid-transaction, and that upgrade can
//! fail with `SQLITE_BUSY_SNAPSHOT` (extended code 517) the instant another
//! connection commits in between. Critically, SQLite does **not** invoke
//! the busy handler for that upgrade — `busy_timeout` is bypassed entirely,
//! not exceeded — so the failure is immediate no matter how generous the
//! timeout is, and rusqlite renders it as the same "database is locked"
//! text as a real timeout. That is soldr#3288: an intra-process race
//! between two connections in `soldr-daemon`, not a slow lock holder.
//!
//! [`sqlite_open::open_with_setup_or_recover`] fixes this centrally by
//! setting `TransactionBehavior::Immediate` on every connection this
//! module opens. `Connection::unchecked_transaction` reads that setting,
//! so every existing (and future) `unchecked_transaction()` call against
//! a handle from this store takes the write lock at `BEGIN`, where
//! `busy_timeout` *does* apply — turning an unavoidable instant failure
//! into a bounded wait. `StateDbHandle` only implements `Deref`
//! (no `DerefMut`), so a caller cannot reach back into the `Connection` and
//! flip the behavior back to deferred.
//!
//! Trade-off, stated plainly: writers that used to interleave (a deferred
//! reader-then-writer could run alongside another writer right up to the
//! upgrade) now serialize from `BEGIN`. That is acceptable here because
//! every transaction on this store is short and holds no I/O, network
//! call, or subprocess — see `write_batch` in `event_batcher.rs` for the
//! representative shape.
//!
//! ## Legacy `state.redb`
//!
//! A sibling `state.redb` written by pre-SQLite soldr is deleted on first
//! open. All of its contents are disposable local bookkeeping (target
//! recency rows, build history snapshots, cook index rows — the on-disk
//! cook artifacts are unaffected and re-index on the next `soldr cook`),
//! matching the precedent of the #580/#603 row-format migrations.

use super::sqlite_open::{self, ReadOnlyConn, WalReadWriteConn};
pub use super::sqlite_open::{
    describe_sqlite_error, idle_wal_checkpoint_passive_in, is_busy, retry_write_txn,
};
use crate::core::SoldrPaths;
use kernal_api::log::tracing;
use rusqlite::Connection;
use std::marker::PhantomData;
use std::ops::Deref;
use std::path::{Path, PathBuf};
use std::time::Duration;

/// Default mmap size for high-throughput daemon event/build WAL handles (256 MiB).
pub const DAEMON_MMAP_SIZE_BYTES: i64 = 268_435_456;

/// Typed per-domain schema version bitmask stored in `PRAGMA user_version`
/// (soldr#5096, soldr#5130).
///
/// The high marker bit (`0x100`) prevents colliding with the legacy flat
/// integer versions (`101..105` / `0x65..0x69`) written by #5088: pre-#5096
/// databases decode as an empty mask so they upgrade cleanly once on open, and
/// multi-domain opens against a shared path OR their domain bits together
/// without DDL ping-pong.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default)]
pub struct SchemaVersionMask(u16);

impl SchemaVersionMask {
    /// High marker bit distinguishing bitmask values from legacy flat integers.
    pub const MARKER: Self = Self(0x0100);
    /// Domain bit for `builds.sqlite3` (`daemon_builds`).
    pub const BUILDS: Self = Self(1 << 0);
    /// Domain bit for `events.sqlite3` (`daemon_events`, `daemon_meta`).
    pub const EVENTS: Self = Self(1 << 1);
    /// Domain bit for `targets.sqlite3` (`target_registry_targets`,
    /// `target_inventory`, `private_soldr_roots`).
    pub const TARGETS: Self = Self(1 << 2);
    /// Domain bit for `cook.sqlite3` (`cook_index_v2`).
    pub const COOK: Self = Self(1 << 3);
    /// Domain bit for `state.sqlite3` (`cargo_debug_default_warning_repos`, `meta`).
    pub const CLI_STATE: Self = Self(1 << 4);

    /// Decode a raw `PRAGMA user_version` integer. Legacy pre-#5096 values
    /// (lacking [`Self::MARKER`]) or out-of-range values decode as empty.
    pub const fn from_pragma(raw: i32) -> Self {
        if raw < 0 || raw > u16::MAX as i32 {
            return Self(0);
        }
        let bits = raw as u16;
        if (bits & Self::MARKER.0) == 0 {
            Self(0)
        } else {
            Self(bits)
        }
    }

    /// True when this mask carries [`Self::MARKER`] and all bits in `bit`.
    pub const fn contains(self, bit: Self) -> bool {
        (self.0 & Self::MARKER.0) != 0 && (self.0 & bit.0) == bit.0
    }

    /// Return a new mask with [`Self::MARKER`] and `bit` OR'd in, preserving
    /// any existing valid domain bits.
    pub const fn with(self, bit: Self) -> Self {
        Self(self.0 | Self::MARKER.0 | bit.0)
    }

    /// Encode as a `PRAGMA user_version` integer.
    pub const fn to_pragma(self) -> i32 {
        self.0 as i32
    }

    /// Raw underlying bit representation.
    pub const fn bits(self) -> u16 {
        self.0
    }
}

mod sealed {
    pub trait Sealed {}
}

/// Sealed marker trait describing one of Soldr's five split SQLite state
/// store domains (soldr#5130).
///
/// Pairing every path ([`DbPath<D>`]) and open handle ([`StateDbHandle<D>`])
/// with its domain makes cross-domain mixups (e.g. opening `targets.sqlite3`
/// with `open_builds_db`, or appending an event into a `BuildsDomain` handle)
/// a compile-time error.
pub trait DbDomain: sealed::Sealed + Copy + 'static {
    /// Canonical file name under `<SOLDR_CACHE_DIR>/`.
    const FILE_NAME: &'static str;
    /// Domain bit in [`SchemaVersionMask`].
    const SCHEMA_BIT: SchemaVersionMask;
    /// Optional `PRAGMA mmap_size` in bytes.
    const MMAP_BYTES: Option<i64>;
    /// Idempotent DDL creating this domain's tables and indexes.
    fn ensure_schema(conn: &Connection) -> rusqlite::Result<()>;
    /// Optional one-time best-effort migration from a legacy monolithic
    /// `state.sqlite3` sibling when this domain database is freshly created.
    fn migrate_legacy(dest: &WalReadWriteConn, dest_path: &Path) {
        let _ = (dest, dest_path);
    }
}

/// Domain marker for `builds.sqlite3` (`daemon_builds`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default)]
pub struct BuildsDomain;
impl sealed::Sealed for BuildsDomain {}
impl DbDomain for BuildsDomain {
    const FILE_NAME: &'static str = super::BUILDS_DB_FILE;
    const SCHEMA_BIT: SchemaVersionMask = SchemaVersionMask::BUILDS;
    const MMAP_BYTES: Option<i64> = Some(BUILDS_MMAP_SIZE_BYTES);
    fn ensure_schema(conn: &Connection) -> rusqlite::Result<()> {
        ensure_builds_schema(conn)
    }
    fn migrate_legacy(dest: &WalReadWriteConn, dest_path: &Path) {
        migrate_legacy_builds_from_state_db(dest, dest_path);
    }
}

/// Domain marker for `events.sqlite3` (`daemon_events`, `daemon_meta`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default)]
pub struct EventsDomain;
impl sealed::Sealed for EventsDomain {}
impl DbDomain for EventsDomain {
    const FILE_NAME: &'static str = super::EVENTS_DB_FILE;
    const SCHEMA_BIT: SchemaVersionMask = SchemaVersionMask::EVENTS;
    const MMAP_BYTES: Option<i64> = Some(EVENTS_MMAP_SIZE_BYTES);
    fn ensure_schema(conn: &Connection) -> rusqlite::Result<()> {
        ensure_events_schema(conn)
    }
}

/// Domain marker for `targets.sqlite3` (`target_registry_targets`,
/// `target_inventory`, `private_soldr_roots`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default)]
pub struct TargetsDomain;
impl sealed::Sealed for TargetsDomain {}
impl DbDomain for TargetsDomain {
    const FILE_NAME: &'static str = super::TARGETS_DB_FILE;
    const SCHEMA_BIT: SchemaVersionMask = SchemaVersionMask::TARGETS;
    const MMAP_BYTES: Option<i64> = None;
    fn ensure_schema(conn: &Connection) -> rusqlite::Result<()> {
        ensure_targets_schema(conn)
    }
    fn migrate_legacy(dest: &WalReadWriteConn, dest_path: &Path) {
        migrate_legacy_targets_from_state_db(dest, dest_path);
    }
}

/// Domain marker for `cook.sqlite3` (`cook_index_v2`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default)]
pub struct CookDomain;
impl sealed::Sealed for CookDomain {}
impl DbDomain for CookDomain {
    const FILE_NAME: &'static str = super::COOK_DB_FILE;
    const SCHEMA_BIT: SchemaVersionMask = SchemaVersionMask::COOK;
    const MMAP_BYTES: Option<i64> = None;
    fn ensure_schema(conn: &Connection) -> rusqlite::Result<()> {
        ensure_cook_schema(conn)
    }
    fn migrate_legacy(dest: &WalReadWriteConn, dest_path: &Path) {
        migrate_legacy_cook_from_state_db(dest, dest_path);
    }
}

/// Domain marker for `state.sqlite3` (`cargo_debug_default_warning_repos`, `meta`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default)]
pub struct CliStateDomain;
impl sealed::Sealed for CliStateDomain {}
impl DbDomain for CliStateDomain {
    const FILE_NAME: &'static str = super::state_db::STATE_DB_FILE;
    const SCHEMA_BIT: SchemaVersionMask = SchemaVersionMask::CLI_STATE;
    const MMAP_BYTES: Option<i64> = None;
    fn ensure_schema(conn: &Connection) -> rusqlite::Result<()> {
        ensure_cli_state_schema(conn)
    }
}

/// Domain-tagged filesystem path for one SQLite state store (soldr#5130).
///
/// Passing a `DbPath<TargetsDomain>` where a `DbPath<BuildsDomain>` is
/// required is rejected at compile time:
///
/// ```compile_fail
/// use soldr_cache::cache_lib::state_store::{open_db, BuildsDomain, DbPath, TargetsDomain};
/// use std::path::PathBuf;
///
/// fn mismatched_domain() -> std::io::Result<()> {
///     let targets: DbPath<TargetsDomain> = DbPath::new(PathBuf::from("/tmp/targets.sqlite3"));
///     let _builds = open_db::<BuildsDomain>(&targets)?;
///     Ok(())
/// }
/// ```
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct DbPath<D: DbDomain> {
    path: PathBuf,
    _domain: PhantomData<fn() -> D>,
}

impl<D: DbDomain> DbPath<D> {
    pub fn new(path: impl Into<PathBuf>) -> Self {
        Self {
            path: path.into(),
            _domain: PhantomData,
        }
    }

    pub fn from_root(paths: &SoldrPaths) -> Self {
        Self::new(paths.root.join(D::FILE_NAME))
    }

    pub fn as_path(&self) -> &Path {
        &self.path
    }

    pub fn into_path_buf(self) -> PathBuf {
        self.path
    }

    pub fn exists(&self) -> bool {
        self.path.exists()
    }
}

impl<D: DbDomain> AsRef<Path> for DbPath<D> {
    fn as_ref(&self) -> &Path {
        &self.path
    }
}

pub use crate::cache_lib::state_store_retention::{
    reclaim_pages, reclaim_state_db_pages_in, reclaim_state_db_pages_with_limits,
    validate_table_retention, PageReclaimReport, TableRetentionKind, TableRetentionSpec,
    BUILDS_RETENTION_SPECS, CLI_STATE_RETENTION_SPECS, COOK_RETENTION_SPECS,
    EVENTS_RETENTION_SPECS, INCREMENTAL_VACUUM_PAGES, LEGACY_VACUUM_THRESHOLD_BYTES,
    TABLE_RETENTION_SPECS, TARGETS_RETENTION_SPECS,
};

/// Busy timeout for correctness-critical openers: a writer waits up to
/// this long for a concurrent writer's transaction to finish.
pub const REQUIRED_BUSY_TIMEOUT: Duration = sqlite_open::DEFAULT_BUSY_TIMEOUT;

/// Busy timeout for latency-critical, losable writes (issue #1814): the
/// wrapper's per-rustc `target/` touch would rather skip its GC
/// bookkeeping row than stall a compile behind another writer.
const BEST_EFFORT_BUSY_TIMEOUT: Duration = Duration::from_millis(50);

thread_local! {
    /// Count of successful state-store opens **on this thread**.
    ///
    /// Kept from the redb era: it makes "this path acquires the database
    /// at most once" (soldr#2224) an assertable property. Per-thread so
    /// concurrent libtest cases don't turn assertions into coin flips.
    static OPEN_COUNT: std::cell::Cell<u64> = const { std::cell::Cell::new(0) };
}

/// Snapshot of this thread's successful-open count. Take a reading before
/// and after a call to learn how many times it acquired the state database.
pub fn state_db_open_count() -> u64 {
    OPEN_COUNT.with(|count| count.get())
}

/// Owns one domain-tagged SQLite WAL connection (`BEGIN IMMEDIATE`,
/// `locking_mode=NORMAL`, WAL; soldr#5130).
///
/// Derefs to [`WalReadWriteConn`] (and through it to [`Connection`]) without
/// `DerefMut` so call sites read as plain rusqlite code, cannot flip
/// transaction behavior back to deferred, and cannot mix handles across
/// domains at compile time.
pub struct StateDbHandle<D: DbDomain> {
    conn: WalReadWriteConn,
    _domain: PhantomData<fn() -> D>,
}

impl<D: DbDomain> Deref for StateDbHandle<D> {
    type Target = WalReadWriteConn;
    fn deref(&self) -> &WalReadWriteConn {
        &self.conn
    }
}

fn sqlite_io(error: rusqlite::Error) -> std::io::Error {
    std::io::Error::other(format!("sqlite: {}", describe_sqlite_error(&error)))
}

pub(crate) fn sqlite_io_pub(error: rusqlite::Error) -> std::io::Error {
    sqlite_io(error)
}
const BUILDS_MMAP_SIZE_BYTES: i64 = 64 * 1024 * 1024;
const EVENTS_MMAP_SIZE_BYTES: i64 = DAEMON_MMAP_SIZE_BYTES;

/// Open the SQLite state store for domain `D` at `path` with the
/// correctness-critical busy budget (soldr#5130).
pub fn open_db<D: DbDomain>(path: &DbPath<D>) -> std::io::Result<StateDbHandle<D>> {
    open_domain::<D>(path.as_path(), REQUIRED_BUSY_TIMEOUT)
}

/// Open the SQLite state store for domain `D` at `path` with
/// [`BEST_EFFORT_BUSY_TIMEOUT`] (soldr#5130).
pub fn open_db_best_effort<D: DbDomain>(path: &DbPath<D>) -> std::io::Result<StateDbHandle<D>> {
    open_domain::<D>(path.as_path(), BEST_EFFORT_BUSY_TIMEOUT)
}

/// Open an in-memory SQLite state store for domain `D` (for tests).
pub fn open_db_in_memory<D: DbDomain>() -> std::io::Result<StateDbHandle<D>> {
    let conn = sqlite_open::open_in_memory_with_setup(|conn| {
        conn.execute_batch("PRAGMA auto_vacuum = INCREMENTAL;")?;
        D::ensure_schema(conn)
    })
    .map_err(sqlite_io)?;
    Ok(StateDbHandle {
        conn,
        _domain: PhantomData,
    })
}

/// Open the concurrent WAL build-record store (`builds.sqlite3`: `daemon_builds`).
/// Readers and writers overlap via SQLite WAL without `locking_mode=EXCLUSIVE`
/// and never contend with `events.sqlite3`, `targets.sqlite3`, or `cook.sqlite3`.
pub fn open_builds_db(path: &Path) -> std::io::Result<StateDbHandle<BuildsDomain>> {
    open_domain::<BuildsDomain>(path, REQUIRED_BUSY_TIMEOUT)
}

/// Open the concurrent WAL build-record store (`builds.sqlite3`) with
/// [`BEST_EFFORT_BUSY_TIMEOUT`].
pub fn open_builds_db_best_effort(path: &Path) -> std::io::Result<StateDbHandle<BuildsDomain>> {
    open_domain::<BuildsDomain>(path, BEST_EFFORT_BUSY_TIMEOUT)
}

/// In-memory build-record store (`daemon_builds`) — for tests.
pub fn open_builds_db_in_memory() -> std::io::Result<StateDbHandle<BuildsDomain>> {
    open_db_in_memory::<BuildsDomain>()
}

/// Open the concurrent WAL compile-event store (`events.sqlite3`:
/// `daemon_events`, `daemon_meta`). Uses WAL + `mmap_size=256MiB` so the
/// persistent `EventBatcher` writer runs concurrently alongside WAL readers
/// (`BuildLogInputs`, `logs show`, `BuildSessionEnd`) with zero exclusive lock.
pub fn open_events_db(path: &Path) -> std::io::Result<StateDbHandle<EventsDomain>> {
    open_domain::<EventsDomain>(path, REQUIRED_BUSY_TIMEOUT)
}

/// Open the concurrent WAL compile-event store (`events.sqlite3`) with
/// [`BEST_EFFORT_BUSY_TIMEOUT`].
pub fn open_events_db_best_effort(path: &Path) -> std::io::Result<StateDbHandle<EventsDomain>> {
    open_domain::<EventsDomain>(path, BEST_EFFORT_BUSY_TIMEOUT)
}

/// In-memory compile-event store (`daemon_events`, `daemon_meta`) — for tests.
pub fn open_events_db_in_memory() -> std::io::Result<StateDbHandle<EventsDomain>> {
    open_db_in_memory::<EventsDomain>()
}

/// Open the shared WAL target-tracking store (`targets.sqlite3`). Never takes
/// `locking_mode=EXCLUSIVE` and never contends with builds or events.
pub fn open_targets_db(path: &Path) -> std::io::Result<StateDbHandle<TargetsDomain>> {
    open_domain::<TargetsDomain>(path, REQUIRED_BUSY_TIMEOUT)
}

/// Open the shared WAL target-tracking store (`targets.sqlite3`) with
/// [`BEST_EFFORT_BUSY_TIMEOUT`].
pub fn open_targets_db_best_effort(path: &Path) -> std::io::Result<StateDbHandle<TargetsDomain>> {
    open_domain::<TargetsDomain>(path, BEST_EFFORT_BUSY_TIMEOUT)
}

/// In-memory target-tracking store (`target_registry_targets`,
/// `target_inventory`, `private_soldr_roots`) — for tests.
pub fn open_targets_db_in_memory() -> std::io::Result<StateDbHandle<TargetsDomain>> {
    open_db_in_memory::<TargetsDomain>()
}

/// Open the shared WAL cook-artifact index store (`cook.sqlite3`). Never takes
/// `locking_mode=EXCLUSIVE` and never contends with builds or events.
pub fn open_cook_db(path: &Path) -> std::io::Result<StateDbHandle<CookDomain>> {
    open_domain::<CookDomain>(path, REQUIRED_BUSY_TIMEOUT)
}

/// In-memory cook-artifact index store (`cook_index_v2`) — for tests.
pub fn open_cook_db_in_memory() -> std::io::Result<StateDbHandle<CookDomain>> {
    open_db_in_memory::<CookDomain>()
}

/// Open the shared WAL CLI state store (`state.sqlite3`:
/// `cargo_debug_default_warning_repos`, `meta`). Never takes
/// `locking_mode=EXCLUSIVE`.
pub fn open_cli_state_db(path: &Path) -> std::io::Result<StateDbHandle<CliStateDomain>> {
    open_domain::<CliStateDomain>(path, REQUIRED_BUSY_TIMEOUT)
}

/// In-memory CLI state store (`cargo_debug_default_warning_repos`, `meta`).
pub fn open_cli_state_db_in_memory() -> std::io::Result<StateDbHandle<CliStateDomain>> {
    open_db_in_memory::<CliStateDomain>()
}

/// Open the shared CLI state store (`state.sqlite3`) with the
/// correctness-critical busy budget.
pub fn open_state_db(path: &Path) -> std::io::Result<StateDbHandle<CliStateDomain>> {
    open_cli_state_db(path)
}

/// Open the shared CLI state store (`state.sqlite3`) with
/// [`BEST_EFFORT_BUSY_TIMEOUT`].
pub fn open_state_db_best_effort(path: &Path) -> std::io::Result<StateDbHandle<CliStateDomain>> {
    open_domain::<CliStateDomain>(path, BEST_EFFORT_BUSY_TIMEOUT)
}

/// In-memory CLI state store (`cargo_debug_default_warning_repos`, `meta`).
pub fn open_state_db_in_memory() -> std::io::Result<StateDbHandle<CliStateDomain>> {
    open_cli_state_db_in_memory()
}

fn apply_connection_local_pragmas(
    conn: &Connection,
    mmap_size_bytes: Option<i64>,
) -> rusqlite::Result<()> {
    use soldr_platform::durability::DurabilityMode;
    if DurabilityMode::current() == DurabilityMode::Strict {
        conn.execute_batch("PRAGMA synchronous=NORMAL;")?;
    } else {
        conn.execute_batch("PRAGMA synchronous=OFF; PRAGMA wal_autocheckpoint=0;")?;
        conn.set_db_config(
            rusqlite::config::DbConfig::SQLITE_DBCONFIG_NO_CKPT_ON_CLOSE,
            true,
        )?;
    }
    if let Some(mmap_bytes) = mmap_size_bytes {
        let _ = conn.execute_batch(&format!("PRAGMA mmap_size={mmap_bytes};"));
    }
    Ok(())
}

fn open_domain<D: DbDomain>(path: &Path, busy: Duration) -> std::io::Result<StateDbHandle<D>> {
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent)?;
    }
    remove_legacy_redb_sibling(path);
    let mut was_empty = false;
    // BEGIN IMMEDIATE + busy_timeout + retried WAL/pragma/schema setup +
    // corruption quarantine-and-recreate live in `sqlite_open`
    // (soldr#3288/#3290/#4684/#4694/#5081/#5084/#5096).
    let conn = sqlite_open::open_with_setup_or_recover(path, busy, |conn| {
        apply_connection_local_pragmas(conn, D::MMAP_BYTES)?;
        // Read-only fast path (soldr#5081, soldr#5096): when the DB is already
        // in WAL mode and its namespaced `user_version` bitmask includes this
        // domain's bit, skip DDL completely so parallel openers never contend
        // on schema write locks.
        let current_version: i32 = conn.query_row("PRAGMA user_version", [], |row| row.get(0))?;
        let journal_mode: String = conn.query_row("PRAGMA journal_mode", [], |row| row.get(0))?;
        let current_mask = SchemaVersionMask::from_pragma(current_version);
        if current_mask.contains(D::SCHEMA_BIT) && journal_mode.eq_ignore_ascii_case("wal") {
            return Ok(());
        }
        // soldr#4703: enable incremental auto-vacuum on brand-new databases
        // before the first page is written so idle ticks can reclaim freed
        // pages via `PRAGMA incremental_vacuum(256)` without a full `VACUUM`.
        let page_count: i64 = conn.query_row("PRAGMA page_count", [], |row| row.get(0))?;
        if page_count == 0 {
            was_empty = true;
            conn.execute_batch("PRAGMA auto_vacuum = INCREMENTAL;")?;
        }
        if !journal_mode.eq_ignore_ascii_case("wal") {
            let _mode: String = conn.query_row("PRAGMA journal_mode=WAL", [], |row| row.get(0))?;
        }
        D::ensure_schema(conn)?;
        let next_version = current_mask.with(D::SCHEMA_BIT).to_pragma();
        conn.execute_batch(&format!("PRAGMA user_version = {next_version};"))?;
        Ok(())
    })
    .map_err(sqlite_io)?;
    if was_empty {
        D::migrate_legacy(&conn, path);
    }
    OPEN_COUNT.with(|count| count.set(count.get().saturating_add(1)));
    Ok(StateDbHandle {
        conn,
        _domain: PhantomData,
    })
}

/// Schema for the concurrent WAL build-record store (`builds.sqlite3`).
fn ensure_builds_schema(conn: &Connection) -> rusqlite::Result<()> {
    conn.execute_batch(
        "CREATE TABLE IF NOT EXISTS daemon_builds (
             key           INTEGER PRIMARY KEY,
             value         BLOB NOT NULL,
             started_at_ms INTEGER
         );",
    )?;
    ensure_indexed_column(
        conn,
        "daemon_builds",
        "started_at_ms",
        "daemon_builds_by_started",
    )
}

/// Schema for the concurrent WAL compile-event store (`events.sqlite3`).
fn ensure_events_schema(conn: &Connection) -> rusqlite::Result<()> {
    conn.execute_batch(
        "CREATE TABLE IF NOT EXISTS daemon_events (
             key        INTEGER PRIMARY KEY,
             value      BLOB NOT NULL,
             session_id INTEGER
         );
         CREATE TABLE IF NOT EXISTS daemon_meta (
             key   TEXT PRIMARY KEY,
             value INTEGER NOT NULL
         ) WITHOUT ROWID;",
    )?;
    ensure_indexed_column(
        conn,
        "daemon_events",
        "session_id",
        "daemon_events_by_session",
    )
}

/// Schema for the shared WAL target-tracking store (`targets.sqlite3`).
fn ensure_targets_schema(conn: &Connection) -> rusqlite::Result<()> {
    conn.execute_batch(
        "CREATE TABLE IF NOT EXISTS target_registry_targets (
             key   TEXT PRIMARY KEY,
             value INTEGER NOT NULL
         ) WITHOUT ROWID;
         CREATE TABLE IF NOT EXISTS target_inventory (
             path               TEXT PRIMARY KEY,
             volume_key         TEXT NOT NULL,
             last_build_unix    INTEGER NOT NULL,
             allocated_bytes    INTEGER NOT NULL,
             is_linked_worktree INTEGER NOT NULL DEFAULT 0,
             merge_verified     INTEGER NOT NULL DEFAULT 0,
             source_commit      TEXT,
             updated_at_unix    INTEGER NOT NULL
         ) WITHOUT ROWID;
         CREATE INDEX IF NOT EXISTS target_inventory_by_volume_rank
             ON target_inventory(
                 volume_key,
                 merge_verified DESC,
                 is_linked_worktree DESC,
                 last_build_unix ASC,
                 allocated_bytes DESC
             );
         CREATE INDEX IF NOT EXISTS target_inventory_by_last_build
             ON target_inventory(last_build_unix ASC);
         CREATE TABLE IF NOT EXISTS private_soldr_roots (
             root_path       TEXT PRIMARY KEY,
             last_used_unix  INTEGER NOT NULL,
             allocated_bytes INTEGER NOT NULL DEFAULT 0,
             updated_at_unix INTEGER NOT NULL
         ) WITHOUT ROWID;
         CREATE INDEX IF NOT EXISTS private_soldr_roots_by_last_used
             ON private_soldr_roots(last_used_unix ASC);",
    )
}

/// Schema for the shared WAL cook-artifact index store (`cook.sqlite3`).
fn ensure_cook_schema(conn: &Connection) -> rusqlite::Result<()> {
    conn.execute_batch(
        "CREATE TABLE IF NOT EXISTS cook_index_v2 (
             key   BLOB PRIMARY KEY,
             value BLOB NOT NULL
         ) WITHOUT ROWID;",
    )
}

/// Schema for the shared WAL CLI state store (`state.sqlite3`).
fn ensure_cli_state_schema(conn: &Connection) -> rusqlite::Result<()> {
    conn.execute_batch(
        "CREATE TABLE IF NOT EXISTS cargo_debug_default_warning_repos (
             key   TEXT PRIMARY KEY,
             value INTEGER NOT NULL
         ) WITHOUT ROWID;
         CREATE TABLE IF NOT EXISTS meta (
             key   TEXT PRIMARY KEY,
             value INTEGER NOT NULL
         ) WITHOUT ROWID;",
    )
}

fn legacy_state_sibling(path: &Path) -> Option<std::path::PathBuf> {
    if path.file_name().and_then(|n| n.to_str()) == Some("state.sqlite3") {
        return None;
    }
    let legacy = path.with_file_name("state.sqlite3");
    legacy.is_file().then_some(legacy)
}

fn table_exists(conn: &ReadOnlyConn, table: &str) -> bool {
    conn.query_row(
        "SELECT EXISTS(SELECT 1 FROM sqlite_master WHERE type = 'table' AND name = ?1)",
        rusqlite::params![table],
        |row| row.get::<_, i64>(0).map(|v| v != 0),
    )
    .unwrap_or(false)
}

/// Best-effort one-time copy of legacy target-tracking rows from a sibling
/// monolithic `state.sqlite3` into a freshly created `targets.sqlite3`.
fn migrate_legacy_targets_from_state_db(dest: &WalReadWriteConn, dest_path: &Path) {
    let Some(legacy_path) = legacy_state_sibling(dest_path) else {
        return;
    };
    let Ok(src) = sqlite_open::open_read_only(&legacy_path, Duration::from_millis(200)) else {
        return;
    };
    let _ = dest.write_txn(REQUIRED_BUSY_TIMEOUT, |tx| {
        if table_exists(&src, "target_registry_targets") {
            if let Ok(mut stmt) = src.prepare("SELECT key, value FROM target_registry_targets") {
                if let Ok(rows) = stmt.query_map([], |row| {
                    Ok((row.get::<_, String>(0)?, row.get::<_, i64>(1)?))
                }) {
                    for row in rows.flatten() {
                        let _ = tx.execute(
                            "INSERT OR IGNORE INTO target_registry_targets(key, value) VALUES(?1, ?2)",
                            rusqlite::params![row.0, row.1],
                        );
                    }
                }
            }
        }
        if table_exists(&src, "target_inventory") {
            if let Ok(mut stmt) = src.prepare(
                "SELECT path, volume_key, last_build_unix, allocated_bytes,
                        is_linked_worktree, merge_verified, source_commit, updated_at_unix
                 FROM target_inventory",
            ) {
                if let Ok(rows) = stmt.query_map([], |row| {
                    Ok((
                        row.get::<_, String>(0)?,
                        row.get::<_, String>(1)?,
                        row.get::<_, i64>(2)?,
                        row.get::<_, i64>(3)?,
                        row.get::<_, i64>(4)?,
                        row.get::<_, i64>(5)?,
                        row.get::<_, Option<String>>(6)?,
                        row.get::<_, i64>(7)?,
                    ))
                }) {
                    for r in rows.flatten() {
                        let _ = tx.execute(
                            "INSERT OR IGNORE INTO target_inventory(
                                 path, volume_key, last_build_unix, allocated_bytes,
                                 is_linked_worktree, merge_verified, source_commit, updated_at_unix
                             ) VALUES(?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8)",
                            rusqlite::params![r.0, r.1, r.2, r.3, r.4, r.5, r.6, r.7],
                        );
                    }
                }
            }
        }
        if table_exists(&src, "private_soldr_roots") {
            if let Ok(mut stmt) = src.prepare(
                "SELECT root_path, last_used_unix, allocated_bytes, updated_at_unix
                 FROM private_soldr_roots",
            ) {
                if let Ok(rows) = stmt.query_map([], |row| {
                    Ok((
                        row.get::<_, String>(0)?,
                        row.get::<_, i64>(1)?,
                        row.get::<_, i64>(2)?,
                        row.get::<_, i64>(3)?,
                    ))
                }) {
                    for r in rows.flatten() {
                        let _ = tx.execute(
                            "INSERT OR IGNORE INTO private_soldr_roots(
                                 root_path, last_used_unix, allocated_bytes, updated_at_unix
                             ) VALUES(?1, ?2, ?3, ?4)",
                            rusqlite::params![r.0, r.1, r.2, r.3],
                        );
                    }
                }
            }
        }
        Ok(())
    });
}

/// Best-effort one-time copy of legacy `daemon_builds` rows from a sibling
/// monolithic `state.sqlite3` into a freshly created `builds.sqlite3`.
fn migrate_legacy_builds_from_state_db(dest: &WalReadWriteConn, dest_path: &Path) {
    let Some(legacy_path) = legacy_state_sibling(dest_path) else {
        return;
    };
    let Ok(src) = sqlite_open::open_read_only(&legacy_path, Duration::from_millis(200)) else {
        return;
    };
    if !table_exists(&src, "daemon_builds") {
        return;
    }
    let _ = dest.write_txn(REQUIRED_BUSY_TIMEOUT, |tx| {
        if let Ok(mut stmt) = src.prepare("SELECT key, value, started_at_ms FROM daemon_builds") {
            if let Ok(rows) = stmt.query_map([], |row| {
                Ok((
                    row.get::<_, i64>(0)?,
                    row.get::<_, Vec<u8>>(1)?,
                    row.get::<_, Option<i64>>(2)?,
                ))
            }) {
                for (k, v, started) in rows.flatten() {
                    let _ = tx.execute(
                        "INSERT OR IGNORE INTO daemon_builds(key, value, started_at_ms) VALUES(?1, ?2, ?3)",
                        rusqlite::params![k, v, started],
                    );
                }
            }
        }
        Ok(())
    });
}

/// Best-effort one-time copy of legacy `cook_index_v2` rows from a sibling
/// monolithic `state.sqlite3` into a freshly created `cook.sqlite3`.
fn migrate_legacy_cook_from_state_db(dest: &WalReadWriteConn, dest_path: &Path) {
    let Some(legacy_path) = legacy_state_sibling(dest_path) else {
        return;
    };
    let Ok(src) = sqlite_open::open_read_only(&legacy_path, Duration::from_millis(200)) else {
        return;
    };
    if !table_exists(&src, "cook_index_v2") {
        return;
    }
    let _ = dest.write_txn(REQUIRED_BUSY_TIMEOUT, |tx| {
        if let Ok(mut stmt) = src.prepare("SELECT key, value FROM cook_index_v2") {
            if let Ok(rows) = stmt.query_map([], |row| {
                Ok((row.get::<_, Vec<u8>>(0)?, row.get::<_, Vec<u8>>(1)?))
            }) {
                for (k, v) in rows.flatten() {
                    let _ = tx.execute(
                        "INSERT OR IGNORE INTO cook_index_v2(key, value) VALUES(?1, ?2)",
                        rusqlite::params![k, v],
                    );
                }
            }
        }
        Ok(())
    });
}

/// Idempotently add an indexed `INTEGER` column to an existing table
/// (soldr#4354 `daemon_events.session_id`, soldr#4703
/// `daemon_builds.started_at_ms` and `unit_memory_history.updated_ms`).
fn ensure_indexed_column(
    conn: &Connection,
    table: &str,
    column: &str,
    index: &str,
) -> rusqlite::Result<()> {
    let has_column: bool = conn.query_row(
        &format!("SELECT COUNT(*) FROM pragma_table_info('{table}') WHERE name = '{column}'"),
        [],
        |row| row.get::<_, i64>(0).map(|count| count > 0),
    )?;
    if !has_column {
        match conn.execute_batch(&format!("ALTER TABLE {table} ADD COLUMN {column} INTEGER")) {
            Ok(()) => {}
            // Another process added it between the check and the ALTER.
            Err(error) if error.to_string().contains("duplicate column") => {}
            Err(error) => return Err(error),
        }
    }
    conn.execute_batch(&format!(
        "CREATE INDEX IF NOT EXISTS {index} ON {table}({column})"
    ))
}

/// Delete a legacy redb store sitting beside the SQLite file. One-time
/// per machine; quiet via tracing (never stdout/stderr — the store is
/// opened from `--json` paths whose output must stay parseable, #2554).
fn remove_legacy_redb_sibling(path: &Path) {
    let legacy = path.with_file_name("state.redb");
    if !legacy.exists() {
        return;
    }
    match std::fs::remove_file(&legacy) {
        Ok(()) => tracing::info!(
            legacy = %legacy.display(),
            "removed legacy redb state store; bookkeeping resets, cook artifacts unaffected"
        ),
        Err(error) => tracing::warn!(
            legacy = %legacy.display(),
            %error,
            "could not remove legacy redb state store"
        ),
    }
}

#[cfg(test)]
#[path = "state_store_tests.rs"]
mod tests;

#[cfg(test)]
#[path = "state_store_retention_tests.rs"]
mod retention_tests;
