//! Daemon-exclusive SQLite connection broker for `state.sqlite3` (soldr#4704).
//!
//! When `soldr-daemon` owns a cache root (under `root-owner.lock`), it acquires
//! a [`DaemonExclusiveGuard`] that opens ONE persistent SQLite connection with:
//!
//! - `PRAGMA locking_mode = EXCLUSIVE;`
//! - `PRAGMA journal_mode = WAL;`
//! - `PRAGMA synchronous = OFF;`
//! - `PRAGMA wal_autocheckpoint = 0;`
//! - `PRAGMA mmap_size = 268435456;` (256 MiB)
//!
//! Every in-process `open_state_db(&db_path)` call inside the daemon leases
//! that single connection through a fast in-process `Mutex`/`Condvar` instead
//! of opening competing SQLite connections. That eliminates multi-connection
//! `SQLITE_BUSY` / `517` (`SQLITE_BUSY_SNAPSHOT`) races and gives external
//! cold-daemon fallbacks a crisp OS-level exclusive lock boundary.

use std::collections::HashMap;
use std::ops::Deref;
use std::path::{Path, PathBuf};
use std::sync::{Arc, OnceLock};
use std::time::Duration;

use rusqlite::{Connection, TransactionBehavior};
use soldr_platform::sync::{Condvar, Mutex};

use crate::cache_lib::state_store::{
    ensure_schema_pub, remove_legacy_redb_sibling_pub, retry_on_busy_pub, sqlite_io_pub,
    REQUIRED_BUSY_TIMEOUT,
};

/// 256 MiB memory-mapped I/O window for the daemon-exclusive `state.sqlite3`
/// connection (soldr#4704).
pub const DAEMON_MMAP_SIZE_BYTES: i64 = 268_435_456;

struct SlotState {
    conn: Option<Connection>,
    closed: bool,
}

struct ExclusiveSlot {
    state: Mutex<SlotState>,
    available: Condvar,
}

/// Active lease on the daemon's single exclusive SQLite connection.
pub(crate) struct ExclusiveLease {
    slot: Arc<ExclusiveSlot>,
    conn: Option<Connection>,
}

impl Deref for ExclusiveLease {
    type Target = Connection;
    fn deref(&self) -> &Connection {
        self.conn
            .as_ref()
            .expect("exclusive state DB lease holds live connection until drop")
    }
}

impl Drop for ExclusiveLease {
    fn drop(&mut self) {
        let conn = self.conn.take();
        let mut guard = self.slot.state.lock();
        if !guard.closed {
            guard.conn = conn;
        }
        // If `closed == true`, `conn` drops here, releasing the OS exclusive lock.
        self.slot.available.notify_one();
    }
}

fn registry() -> &'static Mutex<HashMap<PathBuf, Arc<ExclusiveSlot>>> {
    static REGISTRY: OnceLock<Mutex<HashMap<PathBuf, Arc<ExclusiveSlot>>>> = OnceLock::new();
    REGISTRY.get_or_init(|| Mutex::new(HashMap::new()))
}

fn canonical_db_key(path: &Path) -> PathBuf {
    if let Ok(canon) = std::fs::canonicalize(path) {
        return canon;
    }
    if let (Some(parent), Some(name)) = (path.parent(), path.file_name()) {
        if let Ok(canon_parent) = std::fs::canonicalize(parent) {
            return canon_parent.join(name);
        }
    }
    path.to_path_buf()
}

fn open_exclusive_connection(path: &Path, busy: Duration) -> std::io::Result<Connection> {
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent)?;
    }
    remove_legacy_redb_sibling_pub(path);
    let mut conn = Connection::open(path).map_err(sqlite_io_pub)?;
    conn.set_transaction_behavior(TransactionBehavior::Immediate);
    conn.busy_timeout(busy).map_err(sqlite_io_pub)?;

    // Enable incremental auto-vacuum on brand-new stores before page 1 is written.
    retry_on_busy_pub(busy, || {
        let page_count: i64 = conn.query_row("PRAGMA page_count", [], |row| row.get(0))?;
        if page_count == 0 {
            conn.execute_batch("PRAGMA auto_vacuum = INCREMENTAL;")?;
        }
        Ok(())
    })
    .map_err(sqlite_io_pub)?;

    // Daemon-exclusive memory-first configuration (soldr#4704).
    retry_on_busy_pub(busy, || {
        let _lock_mode: String =
            conn.query_row("PRAGMA locking_mode=EXCLUSIVE", [], |row| row.get(0))?;
        let _journal_mode: String =
            conn.query_row("PRAGMA journal_mode=WAL", [], |row| row.get(0))?;
        conn.execute_batch(&format!(
            "PRAGMA synchronous=OFF; \
             PRAGMA wal_autocheckpoint=0; \
             PRAGMA mmap_size={DAEMON_MMAP_SIZE_BYTES};"
        ))
    })
    .map_err(sqlite_io_pub)?;

    conn.set_db_config(
        rusqlite::config::DbConfig::SQLITE_DBCONFIG_NO_CKPT_ON_CLOSE,
        true,
    )
    .map_err(sqlite_io_pub)?;

    retry_on_busy_pub(busy, || ensure_schema_pub(&conn)).map_err(sqlite_io_pub)?;

    // Perform one write transaction so SQLite immediately acquires and retains
    // the OS-level EXCLUSIVE lock for the lifetime of this connection.
    retry_on_busy_pub(busy, || {
        let tx = conn.unchecked_transaction()?;
        tx.execute(
            "INSERT OR IGNORE INTO daemon_meta(key, value) VALUES('daemon_exclusive_owner', 1)",
            [],
        )?;
        tx.commit()
    })
    .map_err(sqlite_io_pub)?;

    Ok(conn)
}

/// Process-scoped guard claiming daemon-exclusive ownership of `state.sqlite3`.
///
/// While alive, every `open_state_db(path)` call in this process leases the
/// single `locking_mode=EXCLUSIVE` connection instead of opening a competing
/// handle. Dropping the guard closes the exclusive connection and releases the
/// OS lock for cold-daemon offline tools.
pub struct DaemonExclusiveGuard {
    key: PathBuf,
    slot: Arc<ExclusiveSlot>,
}

impl DaemonExclusiveGuard {
    /// Open `path` in daemon-exclusive mode and register it for in-process
    /// lease sharing.
    pub fn acquire(path: &Path) -> std::io::Result<Self> {
        if let Some(parent) = path.parent() {
            std::fs::create_dir_all(parent)?;
        }
        // Register the slot BEFORE opening the exclusive SQLite connection so
        // sibling startup tasks (e.g. `UnitMemoryHistory::load_stored`) wait on
        // the condvar and lease this connection instead of racing to open a
        // competing handle and hitting SQLITE_BUSY.
        let key = canonical_db_key(path);
        let slot = Arc::new(ExclusiveSlot {
            state: Mutex::new(SlotState {
                conn: None,
                closed: false,
            }),
            available: Condvar::new(),
        });
        let previous = registry().lock().insert(key.clone(), Arc::clone(&slot));
        if let Some(old_slot) = previous {
            let mut old_state = old_slot.state.lock();
            old_state.closed = true;
            drop(old_state.conn.take());
            old_slot.available.notify_all();
        }
        match open_exclusive_connection(path, REQUIRED_BUSY_TIMEOUT) {
            Ok(conn) => {
                // Re-key if canonicalization changed once the file was created.
                let final_key = canonical_db_key(path);
                if final_key != key {
                    let mut map = registry().lock();
                    if map.get(&key).is_some_and(|entry| Arc::ptr_eq(entry, &slot)) {
                        map.remove(&key);
                    }
                    map.insert(final_key.clone(), Arc::clone(&slot));
                }
                {
                    let mut state = slot.state.lock();
                    state.conn = Some(conn);
                }
                slot.available.notify_all();
                Ok(Self {
                    key: final_key,
                    slot,
                })
            }
            Err(error) => {
                {
                    let mut map = registry().lock();
                    if map.get(&key).is_some_and(|entry| Arc::ptr_eq(entry, &slot)) {
                        map.remove(&key);
                    }
                }
                {
                    let mut state = slot.state.lock();
                    state.closed = true;
                }
                slot.available.notify_all();
                Err(error)
            }
        }
    }
}

impl Drop for DaemonExclusiveGuard {
    fn drop(&mut self) {
        {
            let mut map = registry().lock();
            if map
                .get(&self.key)
                .is_some_and(|entry| Arc::ptr_eq(entry, &self.slot))
            {
                map.remove(&self.key);
            }
        }
        let mut state = self.slot.state.lock();
        state.closed = true;
        drop(state.conn.take());
        self.slot.available.notify_all();
    }
}

/// Attempt to lease an active daemon-exclusive connection for `path`.
/// Returns `None` if this process does not currently hold a
/// [`DaemonExclusiveGuard`] for `path`.
pub(crate) fn try_lease_exclusive(
    path: &Path,
    busy: Duration,
) -> Option<std::io::Result<ExclusiveLease>> {
    let key = canonical_db_key(path);
    let slot = {
        let map = registry().lock();
        map.get(&key).cloned()
    }?;

    let guard = slot.state.lock();
    let (mut guard, _timeout) = slot
        .available
        .wait_timeout_while(guard, busy, |s| s.conn.is_none() && !s.closed);
    if guard.closed {
        return None;
    }
    match guard.conn.take() {
        Some(conn) => Some(Ok(ExclusiveLease {
            slot: Arc::clone(&slot),
            conn: Some(conn),
        })),
        None => Some(Err(std::io::Error::new(
            std::io::ErrorKind::TimedOut,
            "daemon-exclusive state.sqlite3 lease timed out",
        ))),
    }
}

/// Run an idle-only non-blocking `PRAGMA wal_checkpoint(PASSIVE)` on `conn`,
/// yielding immediately if `should_yield()` reports an active compile or
/// shutdown (soldr#4704).
pub fn idle_wal_checkpoint_passive_in(
    conn: &Connection,
    should_yield: &dyn Fn() -> bool,
) -> rusqlite::Result<bool> {
    if should_yield() {
        return Ok(false);
    }
    let _busy: i32 = conn.query_row("PRAGMA wal_checkpoint(PASSIVE)", [], |row| row.get(0))?;
    Ok(true)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::cache_lib::state_store::open_state_db;

    #[test]
    fn daemon_exclusive_guard_configures_pragmas_and_eliminates_concurrent_busy_errors() {
        let dir = tempfile::tempdir().expect("tempdir");
        let db_path = dir.path().join("state.sqlite3");

        let guard = DaemonExclusiveGuard::acquire(&db_path).expect("acquire exclusive guard");

        // Verify PRAGMA contract on the leased daemon handle.
        {
            let handle = open_state_db(&db_path).expect("lease handle");
            assert!(handle.is_daemon_exclusive());
            let locking_mode: String = handle
                .query_row("PRAGMA locking_mode", [], |row| row.get(0))
                .expect("locking_mode");
            let journal_mode: String = handle
                .query_row("PRAGMA journal_mode", [], |row| row.get(0))
                .expect("journal_mode");
            let synchronous: i64 = handle
                .query_row("PRAGMA synchronous", [], |row| row.get(0))
                .expect("synchronous");
            let wal_autocheckpoint: i64 = handle
                .query_row("PRAGMA wal_autocheckpoint", [], |row| row.get(0))
                .expect("wal_autocheckpoint");
            assert_eq!(locking_mode.to_ascii_lowercase(), "exclusive");
            assert_eq!(journal_mode.to_ascii_lowercase(), "wal");
            assert_eq!(synchronous, 0);
            assert_eq!(wal_autocheckpoint, 0);
        }

        // Concurrent threads inside the daemon execute writes & reads with ZERO SQLITE_BUSY / 517.
        const THREADS: usize = 8;
        const WRITES_PER_THREAD: usize = 40;
        let mut handles = Vec::with_capacity(THREADS);
        for tid in 0..THREADS {
            let path = db_path.clone();
            handles.push(std::thread::spawn(move || {
                for step in 0..WRITES_PER_THREAD {
                    let db = open_state_db(&path).expect("lease in worker thread");
                    let tx = db.unchecked_transaction().expect("begin tx");
                    let key = format!("t{tid}_s{step}");
                    tx.execute(
                        "INSERT INTO daemon_meta(key, value) VALUES(?1, ?2)
                         ON CONFLICT(key) DO UPDATE SET value = excluded.value",
                        rusqlite::params![key, step as i64],
                    )
                    .expect("write without SQLITE_BUSY");
                    tx.commit().expect("commit without SQLITE_BUSY");
                }
            }));
        }
        for handle in handles {
            handle.join().expect("worker thread clean");
        }

        // Verify an external competing connection is rejected while exclusive guard is held.
        {
            let external = Connection::open(&db_path).expect("external raw open");
            external
                .busy_timeout(Duration::from_millis(20))
                .expect("busy_timeout");
            let err = external
                .execute(
                    "INSERT INTO daemon_meta(key, value) VALUES('external', 1)",
                    [],
                )
                .expect_err("external writer must be blocked while locking_mode=EXCLUSIVE is held");
            assert!(
                crate::cache_lib::state_store::is_busy(&err),
                "expected SQLITE_BUSY/LOCKED for competing writer, got: {err}"
            );
        }

        // Idle WAL checkpoint succeeds when idle and yields when active.
        {
            let db = open_state_db(&db_path).expect("lease for checkpoint");
            assert!(!idle_wal_checkpoint_passive_in(&db, &|| true).expect("yielded"));
            assert!(idle_wal_checkpoint_passive_in(&db, &|| false).expect("checkpoint"));
        }

        // Dropping the exclusive guard releases the OS lock so offline fallback succeeds.
        drop(guard);
        let offline = open_state_db(&db_path).expect("offline reopen after guard drop");
        assert!(!offline.is_daemon_exclusive());
        let count: i64 = offline
            .query_row(
                "SELECT COUNT(*) FROM daemon_meta WHERE key LIKE 't%_s%'",
                [],
                |row| row.get(0),
            )
            .expect("count rows");
        assert_eq!(count, (THREADS * WRITES_PER_THREAD) as i64);
    }
}
