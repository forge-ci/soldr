//! SQLite-backed shared state store for soldr (`~/.soldr/state.sqlite3`).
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
//! Every table in the store is created here at open, so no read path ever
//! needs a write transaction to guarantee a table exists (the soldr#2224
//! concern the old module handled with per-module `read_table` dances).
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
//! [`open_with`] fixes this centrally by calling
//! `set_transaction_behavior(TransactionBehavior::Immediate)` on every
//! connection this module opens. `Connection::unchecked_transaction`
//! reads that setting, so every existing (and future) `unchecked_transaction()`
//! call against a handle from this store takes the write lock at `BEGIN`,
//! where `busy_timeout` *does* apply — turning an unavoidable instant
//! failure into a bounded wait. `StateDbHandle` only implements `Deref`
//! (no `DerefMut`), so a caller cannot reach back into the `Connection` and
//! flip the behavior back to deferred.
//!
//! Trade-off, stated plainly: writers that used to interleave (a deferred
//! reader-then-writer could run alongside another writer right up to the
//! upgrade) now serialize from `BEGIN`. That is acceptable here because
//! every transaction on this store is short and holds no I/O, network
//! call, or subprocess — see `write_batch` in `event_batcher.rs` and
//! `unit_memory_history.rs` for the two representative shapes.
//!
//! ## Legacy `state.redb`
//!
//! A sibling `state.redb` written by pre-SQLite soldr is deleted on first
//! open. All of its contents are disposable local bookkeeping (target
//! recency rows, build history snapshots, cook index rows — the on-disk
//! cook artifacts are unaffected and re-index on the next `soldr cook`),
//! matching the precedent of the #580/#603 row-format migrations.

use super::sqlite_open;
pub use super::sqlite_open::{describe_sqlite_error, is_busy};
use kernal_api::log::tracing;
use rusqlite::{Connection, TransactionBehavior};
use std::ops::Deref;
use std::path::Path;
use std::time::Duration;

pub use crate::cache_lib::state_store_exclusive::{
    idle_wal_checkpoint_passive_in, DaemonExclusiveGuard, DAEMON_MMAP_SIZE_BYTES,
};
pub use crate::cache_lib::state_store_retention::{
    reclaim_state_db_pages, reclaim_state_db_pages_in, reclaim_state_db_pages_with_limits,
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

enum StateDbInner {
    Owned(Connection),
    Exclusive(crate::cache_lib::state_store_exclusive::ExclusiveLease),
}

/// Owns one SQLite connection (or a leased handle to the daemon's single
/// `locking_mode=EXCLUSIVE` connection, soldr#4704). Derefs to [`Connection`]
/// so call sites read as plain rusqlite code.
pub struct StateDbHandle {
    inner: StateDbInner,
}

impl StateDbHandle {
    /// True when this handle is leased from the process's active
    /// [`DaemonExclusiveGuard`] rather than an independent connection.
    #[must_use]
    pub fn is_daemon_exclusive(&self) -> bool {
        matches!(self.inner, StateDbInner::Exclusive(_))
    }
}

impl Deref for StateDbHandle {
    type Target = Connection;
    fn deref(&self) -> &Connection {
        match &self.inner {
            StateDbInner::Owned(conn) => conn,
            StateDbInner::Exclusive(lease) => lease,
        }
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

/// Open the concurrent WAL build-record store (`builds.sqlite3`: `daemon_builds`).
/// Readers and writers overlap via SQLite WAL without `locking_mode=EXCLUSIVE`
/// and never contend with `events.sqlite3`, `targets.sqlite3`, or `cook.sqlite3`.
pub fn open_builds_db(path: &Path) -> std::io::Result<StateDbHandle> {
    open_domain(
        path,
        REQUIRED_BUSY_TIMEOUT,
        false,
        Some(BUILDS_MMAP_SIZE_BYTES),
        ensure_builds_schema,
        Some(migrate_legacy_builds_from_state_db),
    )
}

/// Open the concurrent WAL build-record store (`builds.sqlite3`) with
/// [`BEST_EFFORT_BUSY_TIMEOUT`].
pub fn open_builds_db_best_effort(path: &Path) -> std::io::Result<StateDbHandle> {
    open_domain(
        path,
        BEST_EFFORT_BUSY_TIMEOUT,
        false,
        Some(BUILDS_MMAP_SIZE_BYTES),
        ensure_builds_schema,
        Some(migrate_legacy_builds_from_state_db),
    )
}

/// In-memory build-record store (`daemon_builds`) — for tests.
pub fn open_builds_db_in_memory() -> std::io::Result<StateDbHandle> {
    open_in_memory_with(ensure_builds_schema)
}

/// Open the concurrent WAL compile-event store (`events.sqlite3`:
/// `daemon_events`, `daemon_meta`). Uses WAL + `mmap_size=256MiB` so the
/// persistent `EventBatcher` writer runs concurrently alongside WAL readers
/// (`BuildLogInputs`, `logs show`, `BuildSessionEnd`) with zero exclusive lock.
pub fn open_events_db(path: &Path) -> std::io::Result<StateDbHandle> {
    open_domain(
        path,
        REQUIRED_BUSY_TIMEOUT,
        true,
        Some(EVENTS_MMAP_SIZE_BYTES),
        ensure_events_schema,
        None,
    )
}

/// Open the concurrent WAL compile-event store (`events.sqlite3`) with
/// [`BEST_EFFORT_BUSY_TIMEOUT`].
pub fn open_events_db_best_effort(path: &Path) -> std::io::Result<StateDbHandle> {
    open_domain(
        path,
        BEST_EFFORT_BUSY_TIMEOUT,
        true,
        Some(EVENTS_MMAP_SIZE_BYTES),
        ensure_events_schema,
        None,
    )
}

/// In-memory compile-event store (`daemon_events`, `daemon_meta`) — for tests.
pub fn open_events_db_in_memory() -> std::io::Result<StateDbHandle> {
    open_in_memory_with(ensure_events_schema)
}

/// Open the shared WAL target-tracking store (`targets.sqlite3`). Never takes
/// `locking_mode=EXCLUSIVE` and never contends with builds or events.
pub fn open_targets_db(path: &Path) -> std::io::Result<StateDbHandle> {
    open_domain(
        path,
        REQUIRED_BUSY_TIMEOUT,
        false,
        None,
        ensure_targets_schema,
        Some(migrate_legacy_targets_from_state_db),
    )
}

/// Open the shared WAL target-tracking store (`targets.sqlite3`) with
/// [`BEST_EFFORT_BUSY_TIMEOUT`].
pub fn open_targets_db_best_effort(path: &Path) -> std::io::Result<StateDbHandle> {
    open_domain(
        path,
        BEST_EFFORT_BUSY_TIMEOUT,
        false,
        None,
        ensure_targets_schema,
        Some(migrate_legacy_targets_from_state_db),
    )
}

/// In-memory target-tracking store (`target_registry_targets`,
/// `target_inventory`, `private_soldr_roots`) — for tests.
pub fn open_targets_db_in_memory() -> std::io::Result<StateDbHandle> {
    open_in_memory_with(ensure_targets_schema)
}

/// Open the shared WAL cook-artifact index store (`cook.sqlite3`). Never takes
/// `locking_mode=EXCLUSIVE` and never contends with builds or events.
pub fn open_cook_db(path: &Path) -> std::io::Result<StateDbHandle> {
    open_domain(
        path,
        REQUIRED_BUSY_TIMEOUT,
        false,
        None,
        ensure_cook_schema,
        Some(migrate_legacy_cook_from_state_db),
    )
}

/// In-memory cook-artifact index store (`cook_index_v2`) — for tests.
pub fn open_cook_db_in_memory() -> std::io::Result<StateDbHandle> {
    open_in_memory_with(ensure_cook_schema)
}

/// Open the shared WAL CLI state store (`state.sqlite3`:
/// `cargo_debug_default_warning_repos`, `meta`). Never takes
/// `locking_mode=EXCLUSIVE`.
pub fn open_cli_state_db(path: &Path) -> std::io::Result<StateDbHandle> {
    open_domain(
        path,
        REQUIRED_BUSY_TIMEOUT,
        false,
        None,
        ensure_cli_state_schema,
        None,
    )
}

/// In-memory CLI state store (`cargo_debug_default_warning_repos`, `meta`).
pub fn open_cli_state_db_in_memory() -> std::io::Result<StateDbHandle> {
    open_in_memory_with(ensure_cli_state_schema)
}

/// Open the shared CLI state store (`state.sqlite3`) with the
/// correctness-critical busy budget.
pub fn open_state_db(path: &Path) -> std::io::Result<StateDbHandle> {
    open_cli_state_db(path)
}

/// Open the shared CLI state store (`state.sqlite3`) with
/// [`BEST_EFFORT_BUSY_TIMEOUT`].
pub fn open_state_db_best_effort(path: &Path) -> std::io::Result<StateDbHandle> {
    open_domain(
        path,
        BEST_EFFORT_BUSY_TIMEOUT,
        false,
        None,
        ensure_cli_state_schema,
        None,
    )
}

/// In-memory CLI state store (`cargo_debug_default_warning_repos`, `meta`).
pub fn open_state_db_in_memory() -> std::io::Result<StateDbHandle> {
    open_cli_state_db_in_memory()
}

fn open_in_memory_with(
    ensure: fn(&Connection) -> rusqlite::Result<()>,
) -> std::io::Result<StateDbHandle> {
    let mut conn = Connection::open_in_memory().map_err(sqlite_io)?;
    conn.set_transaction_behavior(TransactionBehavior::Immediate);
    conn.execute_batch("PRAGMA auto_vacuum = INCREMENTAL;")
        .map_err(sqlite_io)?;
    ensure(&conn).map_err(sqlite_io)?;
    Ok(StateDbHandle {
        inner: StateDbInner::Owned(conn),
    })
}

/// Retry a SQLite setup operation while it returns `SQLITE_BUSY` /
/// `SQLITE_LOCKED` within `busy` (soldr#4684).
///
/// On a brand-new database still in rollback-journal mode, concurrent openers
/// running `PRAGMA journal_mode=WAL` or `CREATE TABLE IF NOT EXISTS` can both
/// hold `SHARED` and attempt to upgrade to `RESERVED`/`EXCLUSIVE`; SQLite
/// returns `SQLITE_BUSY` (extended code 5) *immediately* without invoking the
/// busy handler on a lock-upgrade deadlock. Retrying with a short backoff lets
/// one opener complete WAL transition and schema creation while peers succeed
/// immediately after.
fn retry_on_busy<T>(
    busy: Duration,
    mut op: impl FnMut() -> rusqlite::Result<T>,
) -> rusqlite::Result<T> {
    let started = std::time::Instant::now();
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

pub(crate) fn retry_on_busy_pub<T>(
    busy: Duration,
    op: impl FnMut() -> rusqlite::Result<T>,
) -> rusqlite::Result<T> {
    retry_on_busy(busy, op)
}

type LegacyMigrator = fn(&Connection, &Path);

fn open_domain(
    path: &Path,
    busy: Duration,
    allow_exclusive_lease: bool,
    mmap_size_bytes: Option<i64>,
    ensure: fn(&Connection) -> rusqlite::Result<()>,
    legacy_migrator: Option<LegacyMigrator>,
) -> std::io::Result<StateDbHandle> {
    if allow_exclusive_lease {
        if let Some(leased) =
            crate::cache_lib::state_store_exclusive::try_lease_exclusive(path, busy)
        {
            let lease = leased?;
            OPEN_COUNT.with(|count| count.set(count.get().saturating_add(1)));
            return Ok(StateDbHandle {
                inner: StateDbInner::Exclusive(lease),
            });
        }
    }
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent)?;
    }
    remove_legacy_redb_sibling(path);
    let mut was_empty = false;
    // BEGIN IMMEDIATE + busy_timeout + retried WAL/pragma/schema setup live in
    // `sqlite_open::open_with_setup` (soldr#3288/#3290/#4684/#4694).
    // `StateDbHandle` has no `DerefMut`, so nothing downstream can flip
    // transaction behavior back to deferred.
    let conn = sqlite_open::open_with_setup(path, busy, |conn| {
        // soldr#4703: enable incremental auto-vacuum on brand-new databases before
        // the first page is written so idle ticks can reclaim freed pages via
        // `PRAGMA incremental_vacuum(256)` without a blocking full `VACUUM`.
        let page_count: i64 = conn.query_row("PRAGMA page_count", [], |row| row.get(0))?;
        if page_count == 0 {
            was_empty = true;
            conn.execute_batch("PRAGMA auto_vacuum = INCREMENTAL;")?;
        }
        // WAL lets readers and writers overlap. Defer disk barriers and
        // checkpoints to the daemon’s explicit persistence boundaries.
        let _mode: String = conn.query_row("PRAGMA journal_mode=WAL", [], |row| row.get(0))?;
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
        ensure(conn)
    })
    .map_err(sqlite_io)?;
    if was_empty {
        if let Some(migrate) = legacy_migrator {
            migrate(&conn, path);
        }
    }
    OPEN_COUNT.with(|count| count.set(count.get().saturating_add(1)));
    Ok(StateDbHandle {
        inner: StateDbInner::Owned(conn),
    })
}

pub(crate) fn ensure_events_schema_pub(conn: &Connection) -> rusqlite::Result<()> {
    ensure_events_schema(conn)
}

pub(crate) fn remove_legacy_redb_sibling_pub(path: &Path) {
    remove_legacy_redb_sibling(path);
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

fn table_exists(conn: &Connection, table: &str) -> bool {
    conn.query_row(
        "SELECT EXISTS(SELECT 1 FROM sqlite_master WHERE type = 'table' AND name = ?1)",
        rusqlite::params![table],
        |row| row.get::<_, i64>(0).map(|v| v != 0),
    )
    .unwrap_or(false)
}

/// Best-effort one-time copy of legacy target-tracking rows from a sibling
/// monolithic `state.sqlite3` into a freshly created `targets.sqlite3`.
fn migrate_legacy_targets_from_state_db(dest: &Connection, dest_path: &Path) {
    let Some(legacy_path) = legacy_state_sibling(dest_path) else {
        return;
    };
    let Ok(src) = sqlite_open::open_read_only(&legacy_path, Duration::from_millis(200)) else {
        return;
    };
    let Ok(tx) = dest.unchecked_transaction() else {
        return;
    };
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
    let _ = tx.commit();
}

/// Best-effort one-time copy of legacy `daemon_builds` rows from a sibling
/// monolithic `state.sqlite3` into a freshly created `builds.sqlite3`.
fn migrate_legacy_builds_from_state_db(dest: &Connection, dest_path: &Path) {
    let Some(legacy_path) = legacy_state_sibling(dest_path) else {
        return;
    };
    let Ok(src) = sqlite_open::open_read_only(&legacy_path, Duration::from_millis(200)) else {
        return;
    };
    if !table_exists(&src, "daemon_builds") {
        return;
    }
    let Ok(tx) = dest.unchecked_transaction() else {
        return;
    };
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
    let _ = tx.commit();
}

/// Best-effort one-time copy of legacy `cook_index_v2` rows from a sibling
/// monolithic `state.sqlite3` into a freshly created `cook.sqlite3`.
fn migrate_legacy_cook_from_state_db(dest: &Connection, dest_path: &Path) {
    let Some(legacy_path) = legacy_state_sibling(dest_path) else {
        return;
    };
    let Ok(src) = sqlite_open::open_read_only(&legacy_path, Duration::from_millis(200)) else {
        return;
    };
    if !table_exists(&src, "cook_index_v2") {
        return;
    }
    let Ok(tx) = dest.unchecked_transaction() else {
        return;
    };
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
    let _ = tx.commit();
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
