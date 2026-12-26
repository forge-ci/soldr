//! Precomputed SQLite inventory of Cargo `target/` directories and private
//! `SOLDR_CACHE_DIR` roots (soldr#4227, soldr#4489 §4).
//!
//! Keeps reclaim candidates, per-volume placement, soldr's authoritative
//! last-build timestamps, allocated byte footprints, linked-worktree status,
//! and verified merge evidence in `targets.sqlite3` so disk-pressure handling can
//! query an ordered shortlist in milliseconds with **zero filesystem walks**
//! and **zero network access**.

use crate::cache_lib::state_store::{
    open_targets_db, open_targets_db_best_effort, open_targets_db_in_memory, StateDbHandle,
    TargetsDomain,
};
use crate::cache_lib::target_registry::{strip_verbatim_prefix, workspace_root_for_target};
use crate::cache_lib::TARGETS_DB_FILE;
use crate::core::SoldrPaths;
use rusqlite::{params, OptionalExtension};
use std::path::{Path, PathBuf};
use std::time::{SystemTime, UNIX_EPOCH};
use thiserror::Error;

/// Sentinel file placed in a `target/` or its workspace root to opt out of
/// automatic stale/pressure reclamation.
pub const GC_PIN_FILE: &str = ".soldr-gc-pin";

/// Subdirectory under `~/.soldr/` used to spool private `SOLDR_CACHE_DIR`
/// registrations when `~/.soldr/targets.sqlite3` is busy.
pub const PRIVATE_ROOTS_INBOX_DIR: &str = "private-roots-inbox";

#[derive(Debug, Error)]
pub enum InventoryError {
    #[error("sqlite error: {}", crate::cache_lib::state_store::describe_sqlite_error(.0))]
    Sqlite(#[from] rusqlite::Error),
    #[error("IO error: {0}")]
    Io(#[from] std::io::Error),
    #[error("system clock before unix epoch: {0}")]
    Clock(String),
}

impl InventoryError {
    /// True when the error came from SQLite write contention (`SQLITE_BUSY`
    /// or `SQLITE_LOCKED`).
    pub fn is_busy(&self) -> bool {
        match self {
            Self::Sqlite(err) => crate::cache_lib::state_store::is_busy(err),
            Self::Io(err) => {
                let text = err.to_string();
                text.contains("SQLITE_BUSY")
                    || text.contains("database is locked")
                    || text.contains("database table is locked")
            }
            Self::Clock(_) => false,
        }
    }
}

/// One precomputed target reclaim candidate row from `target_inventory`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TargetInventoryEntry {
    pub path: PathBuf,
    pub volume_key: String,
    pub last_build_unix: i64,
    pub allocated_bytes: u64,
    pub is_linked_worktree: bool,
    pub merge_verified: bool,
    pub source_commit: Option<String>,
    pub updated_at_unix: i64,
}

/// Batch upsert payload for [`TargetInventory::record_build_many`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TargetBuildRecord {
    pub path: PathBuf,
    pub volume_key: String,
    pub last_build_unix: i64,
    pub allocated_bytes: u64,
    pub is_linked_worktree: bool,
}

/// One globally registered private `SOLDR_CACHE_DIR` root from
/// `private_soldr_roots`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PrivateSoldrRootEntry {
    pub root_path: PathBuf,
    pub last_used_unix: i64,
    pub allocated_bytes: u64,
    pub updated_at_unix: i64,
}

/// SQLite-backed precomputed target & private-root inventory sharing
/// `~/.soldr/targets.sqlite3`.
pub struct TargetInventory {
    db: StateDbHandle<TargetsDomain>,
    busy_budget: std::time::Duration,
    recheck: Option<Recheck>,
    private_root_recheck: Option<Recheck>,
}

/// Brings one path of a [`TargetInventory`] copy up to date before it is read.
type Recheck = Box<dyn Fn(&TargetInventory, &Path) + Send>;

impl TargetInventory {
    pub fn open(path: &Path) -> Result<Self, InventoryError> {
        Ok(Self {
            db: open_targets_db(path)?,
            busy_budget: super::state_store::REQUIRED_BUSY_TIMEOUT,
            recheck: None,
            private_root_recheck: None,
        })
    }

    pub fn open_best_effort(path: &Path) -> Result<Self, InventoryError> {
        Ok(Self {
            db: open_targets_db_best_effort(path)?,
            busy_budget: std::time::Duration::from_millis(50),
            recheck: None,
            private_root_recheck: None,
        })
    }

    pub fn open_in_memory() -> Result<Self, InventoryError> {
        Ok(Self {
            db: open_targets_db_in_memory()?,
            busy_budget: super::state_store::REQUIRED_BUSY_TIMEOUT,
            recheck: None,
            private_root_recheck: None,
        })
    }

    pub fn from_handle(db: StateDbHandle<TargetsDomain>) -> Self {
        Self {
            db,
            busy_budget: super::state_store::REQUIRED_BUSY_TIMEOUT,
            recheck: None,
            private_root_recheck: None,
        }
    }

    /// An in-memory copy, to reclaim from without keeping the persisted
    /// database (and so its owner lock) open meanwhile (soldr#5310).
    pub fn snapshot_in_memory(&self) -> Result<Self, InventoryError> {
        let copy = Self::open_in_memory()?;
        let entries = self.list()?;
        super::sqlite_open::retry_write_txn(&copy.db, copy.busy_budget, |tx| {
            let mut stmt = tx.prepare_cached(
                "INSERT INTO target_inventory(
                     path, volume_key, last_build_unix, allocated_bytes,
                     is_linked_worktree, merge_verified, source_commit, updated_at_unix
                 ) VALUES(?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8)",
            )?;
            for entry in &entries {
                stmt.execute(params![
                    normalize_path_key(&entry.path),
                    entry.volume_key,
                    entry.last_build_unix,
                    entry.allocated_bytes as i64,
                    entry.is_linked_worktree,
                    entry.merge_verified,
                    entry.source_commit,
                    entry.updated_at_unix,
                ])?;
            }
            Ok(())
        })?;
        for root in self.list_private_roots()? {
            copy.record_private_root(&root.root_path, root.last_used_unix, root.allocated_bytes)?;
        }
        Ok(copy)
    }

    /// Run `recheck` for a path before every [`Self::get`] of it.
    pub fn set_recheck(&mut self, recheck: impl Fn(&Self, &Path) + Send + 'static) {
        self.recheck = Some(Box::new(recheck));
    }

    /// Run `recheck` for a root before every [`Self::private_root_last_used`].
    pub fn set_private_root_recheck(&mut self, recheck: impl Fn(&Self, &Path) + Send + 'static) {
        self.private_root_recheck = Some(Box::new(recheck));
    }

    /// When a registered private root was last used; `None` if not registered.
    pub fn private_root_last_used(&self, root: &Path) -> Result<Option<i64>, InventoryError> {
        if let Some(recheck) = &self.private_root_recheck {
            recheck(self, root);
        }
        let roots = self.list_private_roots()?;
        let key = normalize_path_key(root);
        Ok(roots
            .into_iter()
            .find(|entry| normalize_path_key(&entry.root_path) == key)
            .map(|entry| entry.last_used_unix))
    }

    /// Upsert a workspace or `CARGO_TARGET_DIR` target observed at build time.
    ///
    /// Preserves a previously measured `allocated_bytes` when the caller passes
    /// `0` (fast build-time touch without sizing) and invalidates stale merge
    /// evidence whenever `last_build_unix` advances.
    pub fn record_build(
        &self,
        path: &Path,
        volume_key: &str,
        now_unix: i64,
        allocated_bytes: u64,
        is_linked_worktree: bool,
    ) -> Result<(), InventoryError> {
        let key = normalize_path_key(path);
        self.db.execute(
            "INSERT INTO target_inventory(
                 path, volume_key, last_build_unix, allocated_bytes,
                 is_linked_worktree, merge_verified, source_commit, updated_at_unix
             ) VALUES(?1, ?2, ?3, ?4, ?5, 0, NULL, ?6)
             ON CONFLICT(path) DO UPDATE SET
                 volume_key = CASE
                     WHEN excluded.volume_key != '' THEN excluded.volume_key
                     ELSE target_inventory.volume_key
                 END,
                 last_build_unix = excluded.last_build_unix,
                 allocated_bytes = CASE
                     WHEN excluded.allocated_bytes > 0 THEN excluded.allocated_bytes
                     ELSE target_inventory.allocated_bytes
                 END,
                 is_linked_worktree = excluded.is_linked_worktree,
                 merge_verified = CASE
                     WHEN excluded.last_build_unix > target_inventory.last_build_unix THEN 0
                     ELSE target_inventory.merge_verified
                 END,
                 source_commit = CASE
                     WHEN excluded.last_build_unix > target_inventory.last_build_unix THEN NULL
                     ELSE target_inventory.source_commit
                 END,
                 updated_at_unix = excluded.updated_at_unix",
            params![
                key,
                volume_key,
                now_unix,
                allocated_bytes as i64,
                i64::from(is_linked_worktree),
                now_unix,
            ],
        )?;
        Ok(())
    }

    /// Upsert a discovered target only if it has no existing build record;
    /// if a row already exists, refresh its `volume_key`, `allocated_bytes`,
    /// and `is_linked_worktree` without overwriting soldr's authoritative
    /// `last_build_unix`.
    pub fn upsert_discovered(
        &self,
        record: &TargetBuildRecord,
        now_unix: i64,
    ) -> Result<(), InventoryError> {
        let key = normalize_path_key(&record.path);
        self.db.execute(
            "INSERT INTO target_inventory(
                 path, volume_key, last_build_unix, allocated_bytes,
                 is_linked_worktree, merge_verified, source_commit, updated_at_unix
             ) VALUES(?1, ?2, ?3, ?4, ?5, 0, NULL, ?6)
             ON CONFLICT(path) DO UPDATE SET
                 volume_key = CASE
                     WHEN excluded.volume_key != '' THEN excluded.volume_key
                     ELSE target_inventory.volume_key
                 END,
                 allocated_bytes = CASE
                     WHEN excluded.allocated_bytes > 0 THEN excluded.allocated_bytes
                     ELSE target_inventory.allocated_bytes
                 END,
                 is_linked_worktree = excluded.is_linked_worktree,
                 updated_at_unix = excluded.updated_at_unix",
            params![
                key,
                record.volume_key,
                record.last_build_unix,
                record.allocated_bytes as i64,
                i64::from(record.is_linked_worktree),
                now_unix,
            ],
        )?;
        Ok(())
    }

    /// Batch upsert build observations in a single `BEGIN IMMEDIATE` transaction.
    pub fn record_build_many(
        &self,
        entries: &[TargetBuildRecord],
        now_unix: i64,
    ) -> Result<usize, InventoryError> {
        if entries.is_empty() {
            return Ok(0);
        }
        let written = super::sqlite_open::retry_write_txn(&self.db, self.busy_budget, |tx| {
            let mut stmt = tx.prepare_cached(
                "INSERT INTO target_inventory(
                     path, volume_key, last_build_unix, allocated_bytes,
                     is_linked_worktree, merge_verified, source_commit, updated_at_unix
                 ) VALUES(?1, ?2, ?3, ?4, ?5, 0, NULL, ?6)
                 ON CONFLICT(path) DO UPDATE SET
                     volume_key = CASE
                         WHEN excluded.volume_key != '' THEN excluded.volume_key
                         ELSE target_inventory.volume_key
                     END,
                     last_build_unix = excluded.last_build_unix,
                     allocated_bytes = CASE
                         WHEN excluded.allocated_bytes > 0 THEN excluded.allocated_bytes
                         ELSE target_inventory.allocated_bytes
                     END,
                     is_linked_worktree = excluded.is_linked_worktree,
                     merge_verified = CASE
                         WHEN excluded.last_build_unix > target_inventory.last_build_unix THEN 0
                         ELSE target_inventory.merge_verified
                     END,
                     source_commit = CASE
                         WHEN excluded.last_build_unix > target_inventory.last_build_unix THEN NULL
                         ELSE target_inventory.source_commit
                     END,
                     updated_at_unix = excluded.updated_at_unix",
            )?;
            let mut written = 0usize;
            for entry in entries {
                written += stmt.execute(params![
                    normalize_path_key(&entry.path),
                    entry.volume_key,
                    entry.last_build_unix,
                    entry.allocated_bytes as i64,
                    i64::from(entry.is_linked_worktree),
                    now_unix,
                ])?;
            }
            Ok(written)
        })?;
        Ok(written)
    }

    /// Register or refresh a private `SOLDR_CACHE_DIR` root in the global
    /// `private_soldr_roots` table so idle ones can be reclaimed.
    pub fn record_private_root(
        &self,
        root_path: &Path,
        now_unix: i64,
        allocated_bytes: u64,
    ) -> Result<(), InventoryError> {
        let key = normalize_path_key(root_path);
        self.db.execute(
            "INSERT INTO private_soldr_roots(
                 root_path, last_used_unix, allocated_bytes, updated_at_unix
             ) VALUES(?1, ?2, ?3, ?4)
             ON CONFLICT(root_path) DO UPDATE SET
                 last_used_unix = excluded.last_used_unix,
                 allocated_bytes = CASE
                     WHEN excluded.allocated_bytes > 0 THEN excluded.allocated_bytes
                     ELSE private_soldr_roots.allocated_bytes
                 END,
                 updated_at_unix = excluded.updated_at_unix",
            params![key, now_unix, allocated_bytes as i64, now_unix],
        )?;
        Ok(())
    }

    /// Query registered private `SOLDR_CACHE_DIR` roots idle for at least
    /// `min_idle_secs`, ordered least-recently-used and largest first.
    pub fn query_idle_private_roots(
        &self,
        now_unix: i64,
        min_idle_secs: u64,
    ) -> Result<Vec<PrivateSoldrRootEntry>, InventoryError> {
        let cutoff = now_unix.saturating_sub(min_idle_secs as i64);
        let mut stmt = self.db.prepare(
            "SELECT root_path, last_used_unix, allocated_bytes, updated_at_unix
             FROM private_soldr_roots
             WHERE last_used_unix <= ?1
             ORDER BY last_used_unix ASC, allocated_bytes DESC, root_path ASC",
        )?;
        let rows = stmt
            .query_map(params![cutoff], map_private_root_row)?
            .collect::<Result<Vec<_>, _>>()?;
        Ok(rows)
    }

    /// List every registered private `SOLDR_CACHE_DIR` root.
    pub fn list_private_roots(&self) -> Result<Vec<PrivateSoldrRootEntry>, InventoryError> {
        let mut stmt = self.db.prepare(
            "SELECT root_path, last_used_unix, allocated_bytes, updated_at_unix
             FROM private_soldr_roots
             ORDER BY last_used_unix ASC, allocated_bytes DESC, root_path ASC",
        )?;
        let rows = stmt
            .query_map([], map_private_root_row)?
            .collect::<Result<Vec<_>, _>>()?;
        Ok(rows)
    }

    /// Remove a reclaimed or missing private `SOLDR_CACHE_DIR` root row.
    pub fn remove_private_root(&self, root_path: &Path) -> Result<bool, InventoryError> {
        let key = normalize_path_key(root_path);
        let removed = self.db.execute(
            "DELETE FROM private_soldr_roots WHERE root_path = ?1",
            params![key],
        )?;
        Ok(removed > 0)
    }

    /// Store verified merge evidence refreshed off the pressure path.
    ///
    /// Uncertain evidence (including `merge_verified = true` without an exact
    /// non-empty `source_commit`) ALWAYS stores `merge_verified = 0` so
    /// unverified claims never receive merged preference (soldr#4227).
    pub fn update_merge_evidence(
        &self,
        path: &Path,
        merge_verified: bool,
        source_commit: Option<&str>,
        now_unix: i64,
    ) -> Result<bool, InventoryError> {
        let key = normalize_path_key(path);
        let normalized_commit = source_commit
            .map(str::trim)
            .filter(|commit| !commit.is_empty());
        let verified = merge_verified && normalized_commit.is_some();
        let updated = self.db.execute(
            "UPDATE target_inventory
             SET merge_verified = ?2,
                 source_commit = ?3,
                 updated_at_unix = ?4
             WHERE path = ?1",
            params![key, i64::from(verified), normalized_commit, now_unix],
        )?;
        Ok(updated > 0)
    }

    /// Pure SQLite query returning eligible pressure-reclaim candidates on
    /// `volume_key` idle for at least `min_idle_secs` — zero filesystem walks
    /// and zero network access.
    ///
    /// Deterministic ranking (soldr#4227, soldr#4489 §3):
    /// 1. `merge_verified DESC` (proven merged commits first)
    /// 2. `is_linked_worktree DESC` (boost only — never overrides `min_idle_secs`)
    /// 3. `last_build_unix ASC` (least recently built first)
    /// 4. `allocated_bytes DESC` (largest first)
    /// 5. `path ASC` (deterministic tie-breaker)
    pub fn query_pressure_shortlist(
        &self,
        volume_key: &str,
        now_unix: i64,
        min_idle_secs: u64,
    ) -> Result<Vec<TargetInventoryEntry>, InventoryError> {
        let cutoff = now_unix.saturating_sub(min_idle_secs as i64);
        let mut stmt = self.db.prepare(
            "SELECT path, volume_key, last_build_unix, allocated_bytes,
                    is_linked_worktree, merge_verified, source_commit, updated_at_unix
             FROM target_inventory
             WHERE volume_key = ?1
               AND last_build_unix <= ?2
             ORDER BY
               merge_verified DESC,
               is_linked_worktree DESC,
               last_build_unix ASC,
               allocated_bytes DESC,
               path ASC",
        )?;
        let rows = stmt
            .query_map(params![volume_key, cutoff], map_inventory_row)?
            .collect::<Result<Vec<_>, _>>()?;
        Ok(rows)
    }

    /// Pure SQLite query returning targets whose `last_build_unix` is older
    /// than `now_unix - stale_age_secs` (measured from soldr's last-build
    /// record, never directory mtime).
    pub fn query_stale_candidates(
        &self,
        now_unix: i64,
        stale_age_secs: u64,
    ) -> Result<Vec<TargetInventoryEntry>, InventoryError> {
        let cutoff = now_unix.saturating_sub(stale_age_secs as i64);
        let mut stmt = self.db.prepare(
            "SELECT path, volume_key, last_build_unix, allocated_bytes,
                    is_linked_worktree, merge_verified, source_commit, updated_at_unix
             FROM target_inventory
             WHERE last_build_unix <= ?1
             ORDER BY
               merge_verified DESC,
               is_linked_worktree DESC,
               last_build_unix ASC,
               allocated_bytes DESC,
               path ASC",
        )?;
        let rows = stmt
            .query_map(params![cutoff], map_inventory_row)?
            .collect::<Result<Vec<_>, _>>()?;
        Ok(rows)
    }

    /// Look up one inventory entry by path.
    pub fn get(&self, path: &Path) -> Result<Option<TargetInventoryEntry>, InventoryError> {
        if let Some(recheck) = &self.recheck {
            recheck(self, path);
        }
        let key = normalize_path_key(path);
        self.db
            .query_row(
                "SELECT path, volume_key, last_build_unix, allocated_bytes,
                        is_linked_worktree, merge_verified, source_commit, updated_at_unix
                 FROM target_inventory
                 WHERE path = ?1",
                params![key],
                map_inventory_row,
            )
            .optional()
            .map_err(InventoryError::from)
    }

    /// List all tracked inventory entries ordered by reclaim priority.
    pub fn list(&self) -> Result<Vec<TargetInventoryEntry>, InventoryError> {
        let mut stmt = self.db.prepare(
            "SELECT path, volume_key, last_build_unix, allocated_bytes,
                    is_linked_worktree, merge_verified, source_commit, updated_at_unix
             FROM target_inventory
             ORDER BY
               merge_verified DESC,
               is_linked_worktree DESC,
               last_build_unix ASC,
               allocated_bytes DESC,
               path ASC",
        )?;
        let rows = stmt
            .query_map([], map_inventory_row)?
            .collect::<Result<Vec<_>, _>>()?;
        Ok(rows)
    }

    /// Remove a target row from the inventory.
    pub fn remove_entry(&self, path: &Path) -> Result<bool, InventoryError> {
        let key = normalize_path_key(path);
        let removed = super::sqlite_open::retry_write_txn(&self.db, self.busy_budget, |tx| {
            tx.execute("DELETE FROM target_inventory WHERE path = ?1", params![key])
        })?;
        Ok(removed > 0)
    }

    /// Remove multiple target rows in one transaction.
    pub fn remove_entries(&self, paths: &[PathBuf]) -> Result<usize, InventoryError> {
        if paths.is_empty() {
            return Ok(0);
        }
        let removed = super::sqlite_open::retry_write_txn(&self.db, self.busy_budget, |tx| {
            let mut stmt = tx.prepare_cached("DELETE FROM target_inventory WHERE path = ?1")?;
            let mut removed = 0usize;
            for path in paths {
                removed += stmt.execute(params![normalize_path_key(path)])?;
            }
            Ok(removed)
        })?;
        Ok(removed)
    }

    /// Update the measured byte footprint of an existing target entry.
    pub fn refresh_size(
        &self,
        path: &Path,
        bytes: u64,
        now_unix: i64,
    ) -> Result<bool, InventoryError> {
        let key = normalize_path_key(path);
        let updated = super::sqlite_open::retry_write_txn(&self.db, self.busy_budget, |tx| {
            tx.execute(
                "UPDATE target_inventory
                 SET allocated_bytes = ?2, updated_at_unix = ?3
                 WHERE path = ?1",
                params![key, bytes as i64, now_unix],
            )
        })?;
        Ok(updated > 0)
    }

    /// Ingest any spooled private-root registrations written to
    /// `<home_root>/private-roots-inbox/` while `targets.sqlite3` was busy.
    pub fn drain_private_root_inbox(&self, home_root: &Path) -> usize {
        let inbox = home_root.join(PRIVATE_ROOTS_INBOX_DIR);
        let Ok(entries) = std::fs::read_dir(&inbox) else {
            return 0;
        };
        let mut ingested = 0usize;
        for entry in entries.flatten() {
            let path = entry.path();
            let Ok(text) = std::fs::read_to_string(&path) else {
                continue;
            };
            if let Some((root_path, last_used, bytes)) = parse_inbox_entry(&text) {
                if self
                    .record_private_root(&root_path, last_used, bytes)
                    .is_ok()
                {
                    let _ = std::fs::remove_file(&path);
                    ingested += 1;
                }
            } else {
                let _ = std::fs::remove_file(&path);
            }
        }
        ingested
    }
}

/// Register a private `SOLDR_CACHE_DIR` root globally in `~/.soldr/targets.sqlite3`
/// when `paths` represents an unscoped private root (NEVER for `with_root`,
/// `scoped`, or the default `~/.soldr`).
///
/// Best-effort and non-blocking: if `~/.soldr/targets.sqlite3` is busy,
/// spools a tiny registration file under `~/.soldr/private-roots-inbox/`
/// for later ingestion.
pub fn register_private_root_globally(
    paths: &SoldrPaths,
    now_unix: i64,
    allocated_bytes: u64,
) -> bool {
    let Some(home_root) = paths.global_registration_home_root() else {
        return false;
    };
    register_private_root_into_home(home_root, &paths.root, now_unix, allocated_bytes)
}

/// Inner helper allowing tests to target an explicit synthetic `home_root`
/// without mutating `$HOME`.
pub fn register_private_root_into_home(
    home_root: &Path,
    private_root: &Path,
    now_unix: i64,
    allocated_bytes: u64,
) -> bool {
    let db_path = home_root.join(TARGETS_DB_FILE);
    match TargetInventory::open_best_effort(&db_path) {
        Ok(inv) => inv
            .record_private_root(private_root, now_unix, allocated_bytes)
            .is_ok(),
        Err(error) if error.is_busy() => {
            spool_private_root_inbox(home_root, private_root, now_unix, allocated_bytes)
        }
        Err(_) => false,
    }
}

fn spool_private_root_inbox(
    home_root: &Path,
    private_root: &Path,
    now_unix: i64,
    allocated_bytes: u64,
) -> bool {
    let inbox = home_root.join(PRIVATE_ROOTS_INBOX_DIR);
    if std::fs::create_dir_all(&inbox).is_err() {
        return false;
    }
    let key = normalize_path_key(private_root);
    let digest = fnv1a_64(key.as_bytes());
    let dest = inbox.join(format!("{digest:016x}.txt"));
    let payload = format!("{key}\n{now_unix}\n{allocated_bytes}\n");
    std::fs::write(&dest, payload).is_ok()
}

fn fnv1a_64(bytes: &[u8]) -> u64 {
    let mut hash: u64 = 0xcbf2_9ce4_8422_2325;
    for &byte in bytes {
        hash ^= u64::from(byte);
        hash = hash.wrapping_mul(0x0000_0100_0000_01b3);
    }
    hash
}

fn parse_inbox_entry(text: &str) -> Option<(PathBuf, i64, u64)> {
    let mut lines = text.lines();
    let root = lines.next()?.trim();
    if root.is_empty() {
        return None;
    }
    let last_used: i64 = lines.next()?.trim().parse().ok()?;
    let bytes: u64 = lines.next()?.trim().parse().ok()?;
    Some((PathBuf::from(root), last_used, bytes))
}

/// Whether `target_dir` or its workspace root carries a `.soldr-gc-pin` marker
/// opting out of automatic stale/pressure reclamation.
pub fn is_pinned_target(target_dir: &Path) -> bool {
    target_dir.join(GC_PIN_FILE).exists()
        || workspace_root_for_target(target_dir)
            .join(GC_PIN_FILE)
            .exists()
}

/// Resolve a stable volume key for `path` (walking up to the nearest existing
/// ancestor), returning an empty string when unavailable (e.g. synthetic test
/// paths with no backing mount).
pub fn volume_key_or_empty(path: &Path) -> String {
    let mut cursor = Some(path);
    while let Some(dir) = cursor {
        if dir.exists() {
            if let Some(key) = crate::platform::fs::volume::identity(dir) {
                return key;
            }
            break;
        }
        cursor = dir.parent();
    }
    String::new()
}

/// Sync helper called inside [`crate::cache_lib::target_registry::TargetRegistry`]
/// transactions so every build touch immediately updates `target_inventory`
/// without opening a second connection.
pub(crate) fn upsert_build_in_conn(
    conn: &rusqlite::Connection,
    path: &Path,
    unix_seconds: i64,
) -> rusqlite::Result<()> {
    let key = normalize_path_key(path);
    let volume_key = volume_key_or_empty(path);
    let is_worktree = i64::from(super::gc::in_linked_git_worktree(path));
    conn.execute(
        "INSERT INTO target_inventory(
             path, volume_key, last_build_unix, allocated_bytes,
             is_linked_worktree, merge_verified, source_commit, updated_at_unix
         ) VALUES(?1, ?2, ?3, 0, ?4, 0, NULL, ?3)
         ON CONFLICT(path) DO UPDATE SET
             volume_key = CASE
                 WHEN excluded.volume_key != '' THEN excluded.volume_key
                 ELSE target_inventory.volume_key
             END,
             last_build_unix = excluded.last_build_unix,
             is_linked_worktree = excluded.is_linked_worktree,
             merge_verified = CASE
                 WHEN excluded.last_build_unix > target_inventory.last_build_unix THEN 0
                 ELSE target_inventory.merge_verified
             END,
             source_commit = CASE
                 WHEN excluded.last_build_unix > target_inventory.last_build_unix THEN NULL
                 ELSE target_inventory.source_commit
             END,
             updated_at_unix = excluded.updated_at_unix",
        params![key, volume_key, unix_seconds, is_worktree],
    )?;
    Ok(())
}

pub(crate) fn remove_in_conn(conn: &rusqlite::Connection, path: &Path) -> rusqlite::Result<()> {
    let key = normalize_path_key(path);
    conn.execute("DELETE FROM target_inventory WHERE path = ?1", params![key])?;
    Ok(())
}

pub fn current_unix_seconds() -> Result<i64, InventoryError> {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs() as i64)
        .map_err(|e| InventoryError::Clock(e.to_string()))
}

/// The form a path is stored and looked up under.
pub fn normalize_path_key(path: &Path) -> String {
    let raw = path.to_string_lossy().to_string();
    strip_verbatim_prefix(&raw).to_string()
}

fn map_inventory_row(row: &rusqlite::Row<'_>) -> rusqlite::Result<TargetInventoryEntry> {
    Ok(TargetInventoryEntry {
        path: PathBuf::from(row.get::<_, String>(0)?),
        volume_key: row.get(1)?,
        last_build_unix: row.get(2)?,
        allocated_bytes: row.get::<_, i64>(3)?.max(0) as u64,
        is_linked_worktree: row.get::<_, i64>(4)? != 0,
        merge_verified: row.get::<_, i64>(5)? != 0,
        source_commit: row.get(6)?,
        updated_at_unix: row.get(7)?,
    })
}

fn map_private_root_row(row: &rusqlite::Row<'_>) -> rusqlite::Result<PrivateSoldrRootEntry> {
    Ok(PrivateSoldrRootEntry {
        root_path: PathBuf::from(row.get::<_, String>(0)?),
        last_used_unix: row.get(1)?,
        allocated_bytes: row.get::<_, i64>(2)?.max(0) as u64,
        updated_at_unix: row.get(3)?,
    })
}

#[cfg(test)]
#[path = "target_inventory_tests.rs"]
mod tests;
