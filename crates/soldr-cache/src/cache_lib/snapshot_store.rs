//! Standalone Git-DAG compiler-cache snapshot ledger (`snapshots.sqlite3`,
//! soldr#4707).
//!
//! Isolated from the daemon's domain SQLite stores so CLI
//! capture/restore/list/gc commands never contend with daemon build
//! telemetry. Opened with `auto_vacuum=INCREMENTAL`,
//! `journal_mode=WAL`, `synchronous=OFF`, and `busy_timeout=5000`.

use std::collections::{BTreeMap, HashSet};
use std::io;
use std::path::{Path, PathBuf};

use rusqlite::{params, Connection, OptionalExtension};
use serde::{Deserialize, Serialize};

use crate::cache_lib::state_store_retention::{
    reclaim_state_db_pages_in, TableRetentionKind, TableRetentionSpec,
};
use crate::core::SoldrPaths;

/// Current schema version for `snapshot-manifest.json` and CLI `--json` output.
pub const SNAPSHOT_SCHEMA_VERSION: u32 = 1;

/// Filename of the Git-DAG snapshot ledger under `<cache>/snapshots/`.
pub const SNAPSHOTS_DB_FILE: &str = "snapshots.sqlite3";

/// Default maximum count cap declared in [`SNAPSHOT_DB_RETENTION_SPECS`].
pub const SNAPSHOT_LEDGER_MAX_ROWS: u64 = 10_000;

/// Retention specifications for every table in `snapshots.sqlite3`.
pub const SNAPSHOT_DB_RETENTION_SPECS: &[TableRetentionSpec] = &[TableRetentionSpec {
    table: "snapshots",
    kind: TableRetentionKind::BoundedByAgeAndBytes {
        max_age_secs: 30 * 24 * 60 * 60,
        max_bytes: None,
        max_rows: Some(SNAPSHOT_LEDGER_MAX_ROWS),
    },
    enforcer: "cache_lib::snapshot_store::SnapshotLedger::gc",
}];

/// Root directory for Git-DAG compiler snapshots (`<cache>/snapshots/`).
pub fn snapshots_root(paths: &SoldrPaths) -> PathBuf {
    paths.cache.join("snapshots")
}

/// Path to `<cache>/snapshots/snapshots.sqlite3`.
pub fn snapshots_db_path(paths: &SoldrPaths) -> PathBuf {
    snapshots_root(paths).join(SNAPSHOTS_DB_FILE)
}

/// Path to immutable sealed snapshot bases (`<cache>/snapshots/bases/`).
pub fn snapshot_bases_dir(paths: &SoldrPaths) -> PathBuf {
    snapshots_root(paths).join("bases")
}

/// Path to one sealed snapshot base (`<cache>/snapshots/bases/<key_id>/`).
pub fn snapshot_base_dir(paths: &SoldrPaths, key_id: &str) -> PathBuf {
    snapshot_bases_dir(paths).join(key_id)
}

/// Portable metadata written as `snapshot-manifest.json` inside sealed bases
/// and as Entry 1 of portable PAX `.tar.zst` snapshot archives.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SnapshotManifest {
    pub schema_version: u32,
    pub key_id: String,
    pub compat_key: String,
    pub repo: String,
    pub branch: String,
    pub commit_sha: String,
    pub parent_shas: Vec<String>,
    pub tree_hash: String,
    pub toolchain_hash: String,
    pub target_triple: soldr_core::core::TargetSpec,
    pub lockfile_hash: String,
    pub zccache_compat: String,
    pub zccache_version: String,
    pub zccache_entries: usize,
    pub zccache_outputs: usize,
    pub created_unix_ms: u64,
}

/// Ledger row stored in `snapshots.sqlite3`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SnapshotRecord {
    pub manifest: SnapshotManifest,
    pub base_bytes: u64,
    pub last_used_unix_ms: u64,
}

/// How [`SnapshotLedger::resolve_best`] matched a workspace to a snapshot.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SnapshotMatchKind {
    ExactHead,
    NearestAncestor,
    BranchFallback,
    ExplicitArchive,
}

/// Query inputs for [`SnapshotLedger::resolve_best`].
#[derive(Debug, Clone, Copy)]
pub struct ResolveQuery<'a> {
    pub repo: &'a str,
    pub compat_key: &'a str,
    pub head_commit: Option<&'a str>,
    pub head_tree: Option<&'a str>,
    pub first_parent_ancestors: &'a [String],
    pub branch_lineage: &'a [String],
}

/// Result of resolving the best compatible local snapshot for a workspace.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ResolvedSnapshot {
    pub record: SnapshotRecord,
    pub match_kind: SnapshotMatchKind,
    pub ancestor_distance: Option<u32>,
}

/// Parameters for [`SnapshotLedger::gc`].
#[derive(Debug, Clone, Copy, Default)]
pub struct SnapshotGcOptions {
    pub max_bytes: Option<u64>,
    pub max_count: Option<usize>,
    pub dry_run: bool,
}

/// Summary returned by [`SnapshotLedger::gc`].
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize)]
pub struct SnapshotGcReport {
    pub scanned: usize,
    pub removed_count: usize,
    pub removed_bytes: u64,
    pub kept_count: usize,
    pub kept_bytes: u64,
    pub removed_keys: Vec<String>,
    pub dry_run: bool,
}

/// Standalone SQLite handle for `snapshots.sqlite3`.
pub struct SnapshotLedger {
    conn: crate::cache_lib::sqlite_open::WalReadWriteConn,
}

impl SnapshotLedger {
    /// Open or create `<cache>/snapshots/snapshots.sqlite3` with
    /// `auto_vacuum=INCREMENTAL`, `WAL`, `synchronous=OFF`, `busy_timeout=5000`.
    pub fn open_for_paths(paths: &SoldrPaths) -> io::Result<Self> {
        Self::open(&snapshots_db_path(paths))
    }

    /// Open or create a snapshot ledger at an explicit SQLite path.
    pub fn open(db_path: &Path) -> io::Result<Self> {
        const SNAPSHOT_SCHEMA_VERSION: i32 = 1;
        if let Some(parent) = db_path.parent() {
            std::fs::create_dir_all(parent)?;
        }
        let conn = crate::cache_lib::sqlite_open::open_with_setup_or_recover(
            db_path,
            crate::cache_lib::sqlite_open::DEFAULT_BUSY_TIMEOUT,
            |conn| {
                conn.execute_batch("PRAGMA synchronous = OFF;")?;
                let uv: i32 = conn.query_row("PRAGMA user_version", [], |row| row.get(0))?;
                let mode: String = conn.query_row("PRAGMA journal_mode", [], |row| row.get(0))?;
                if uv == SNAPSHOT_SCHEMA_VERSION && mode.eq_ignore_ascii_case("wal") {
                    return Ok(());
                }
                let page_count: i64 = conn.query_row("PRAGMA page_count", [], |row| row.get(0))?;
                if page_count == 0 {
                    conn.execute_batch("PRAGMA auto_vacuum = INCREMENTAL;")?;
                }
                if !mode.eq_ignore_ascii_case("wal") {
                    let _switched: String =
                        conn.query_row("PRAGMA journal_mode = WAL", [], |row| row.get(0))?;
                }
                ensure_schema(conn)?;
                conn.execute_batch(&format!("PRAGMA user_version = {SNAPSHOT_SCHEMA_VERSION};"))?;
                Ok(())
            },
        )
        .map_err(io::Error::other)?;
        Ok(Self { conn })
    }

    /// Expose the raw connection for retention validation tests.
    pub fn connection(&self) -> &Connection {
        &self.conn
    }

    /// Insert or refresh a snapshot entry.
    pub fn upsert(&self, record: &SnapshotRecord) -> io::Result<()> {
        let m = &record.manifest;
        let parent_shas_json = serde_json::to_string(&m.parent_shas).map_err(io::Error::other)?;
        crate::cache_lib::sqlite_open::retry_write_txn(
            &self.conn,
            crate::cache_lib::sqlite_open::DEFAULT_BUSY_TIMEOUT,
            |tx| {
                tx.execute(
                    "INSERT INTO snapshots (
                        key_id, repo, branch, commit_sha, parent_shas_json, tree_hash,
                        compat_key, toolchain_hash, target_triple, lockfile_hash,
                        zccache_compat, zccache_version, zccache_entries, zccache_outputs,
                        base_bytes, created_unix_ms, last_used_unix_ms
                     ) VALUES (
                        ?1, ?2, ?3, ?4, ?5, ?6,
                        ?7, ?8, ?9, ?10,
                        ?11, ?12, ?13, ?14,
                        ?15, ?16, ?17
                     )
                     ON CONFLICT(key_id) DO UPDATE SET
                        last_used_unix_ms = MAX(snapshots.last_used_unix_ms, excluded.last_used_unix_ms),
                        base_bytes = excluded.base_bytes",
                    params![
                        m.key_id,
                        m.repo,
                        m.branch,
                        m.commit_sha,
                        parent_shas_json,
                        m.tree_hash,
                        m.compat_key,
                        m.toolchain_hash,
                        m.target_triple.as_str(),
                        m.lockfile_hash,
                        m.zccache_compat,
                        m.zccache_version,
                        m.zccache_entries as i64,
                        m.zccache_outputs as i64,
                        record.base_bytes as i64,
                        m.created_unix_ms as i64,
                        record.last_used_unix_ms as i64,
                    ],
                )?;
                Ok(())
            },
        )
        .map_err(io::Error::other)?;
        Ok(())
    }

    /// Bump `last_used_unix_ms` when a snapshot is restored.
    pub fn touch(&self, key_id: &str, now_unix_ms: u64) -> io::Result<()> {
        crate::cache_lib::sqlite_open::retry_write_txn(
            &self.conn,
            crate::cache_lib::sqlite_open::DEFAULT_BUSY_TIMEOUT,
            |tx| {
                tx.execute(
                    "UPDATE snapshots SET last_used_unix_ms = MAX(last_used_unix_ms, ?2) WHERE key_id = ?1",
                    params![key_id, now_unix_ms as i64],
                )?;
                Ok(())
            },
        )
        .map_err(io::Error::other)?;
        Ok(())
    }

    /// List snapshots, optionally filtered by normalized `repo`, newest first.
    pub fn list(&self, repo_filter: Option<&str>) -> io::Result<Vec<SnapshotRecord>> {
        let mut out = Vec::new();
        if let Some(repo) = repo_filter {
            let mut stmt = self
                .conn
                .prepare(
                    "SELECT key_id, repo, branch, commit_sha, parent_shas_json, tree_hash,
                            compat_key, toolchain_hash, target_triple, lockfile_hash,
                            zccache_compat, zccache_version, zccache_entries, zccache_outputs,
                            base_bytes, created_unix_ms, last_used_unix_ms
                     FROM snapshots
                     WHERE repo = ?1
                     ORDER BY created_unix_ms DESC, key_id ASC",
                )
                .map_err(io::Error::other)?;
            let rows = stmt
                .query_map(params![repo], row_to_record)
                .map_err(io::Error::other)?;
            for row in rows {
                out.push(row.map_err(io::Error::other)?);
            }
        } else {
            let mut stmt = self
                .conn
                .prepare(
                    "SELECT key_id, repo, branch, commit_sha, parent_shas_json, tree_hash,
                            compat_key, toolchain_hash, target_triple, lockfile_hash,
                            zccache_compat, zccache_version, zccache_entries, zccache_outputs,
                            base_bytes, created_unix_ms, last_used_unix_ms
                     FROM snapshots
                     ORDER BY created_unix_ms DESC, key_id ASC",
                )
                .map_err(io::Error::other)?;
            let rows = stmt
                .query_map([], row_to_record)
                .map_err(io::Error::other)?;
            for row in rows {
                out.push(row.map_err(io::Error::other)?);
            }
        }
        Ok(out)
    }

    /// Resolve the best compatible snapshot whose sealed base exists under
    /// `bases_dir`: `ExactHead` (commit or tree match) → `NearestAncestor`
    /// (first-parent chain) → `BranchFallback` (branch lineage).
    pub fn resolve_best(
        &self,
        bases_dir: &Path,
        query: &ResolveQuery<'_>,
    ) -> io::Result<Option<ResolvedSnapshot>> {
        // 1. ExactHead by commit SHA or identical tree hash.
        if let Some(commit) = query.head_commit.filter(|s| !s.is_empty()) {
            if let Some(record) =
                self.find_by_commit(bases_dir, query.repo, query.compat_key, commit)?
            {
                return Ok(Some(ResolvedSnapshot {
                    record,
                    match_kind: SnapshotMatchKind::ExactHead,
                    ancestor_distance: Some(0),
                }));
            }
        }
        if let Some(tree) = query.head_tree.filter(|s| !s.is_empty()) {
            if let Some(record) =
                self.find_by_tree(bases_dir, query.repo, query.compat_key, tree)?
            {
                return Ok(Some(ResolvedSnapshot {
                    record,
                    match_kind: SnapshotMatchKind::ExactHead,
                    ancestor_distance: Some(0),
                }));
            }
        }

        // 2. NearestAncestor along first-parent history.
        for (distance, ancestor) in query.first_parent_ancestors.iter().enumerate() {
            if distance == 0 && query.head_commit == Some(ancestor.as_str()) {
                continue;
            }
            if let Some(record) =
                self.find_by_commit(bases_dir, query.repo, query.compat_key, ancestor)?
            {
                return Ok(Some(ResolvedSnapshot {
                    record,
                    match_kind: SnapshotMatchKind::NearestAncestor,
                    ancestor_distance: Some(distance as u32),
                }));
            }
        }

        // 3. BranchFallback along preferred branch lineage, then any newest compatible snapshot.
        for branch in query.branch_lineage {
            if let Some(record) =
                self.find_by_branch(bases_dir, query.repo, query.compat_key, branch)?
            {
                return Ok(Some(ResolvedSnapshot {
                    record,
                    match_kind: SnapshotMatchKind::BranchFallback,
                    ancestor_distance: None,
                }));
            }
        }
        if let Some(record) = self.find_newest_for_repo(bases_dir, query.repo, query.compat_key)? {
            return Ok(Some(ResolvedSnapshot {
                record,
                match_kind: SnapshotMatchKind::BranchFallback,
                ancestor_distance: None,
            }));
        }
        Ok(None)
    }

    /// Garbage-collect superseded same-branch snapshots and enforce optional
    /// LRU byte/count limits, removing evicted bases from `bases_dir`.
    pub fn gc(&self, bases_dir: &Path, opts: SnapshotGcOptions) -> io::Result<SnapshotGcReport> {
        let records = self.list(None)?;
        let scanned = records.len();
        let mut to_remove: HashSet<String> = HashSet::new();

        // Phase 1: Drop rows whose on-disk sealed base is already gone.
        for rec in &records {
            if !base_exists(bases_dir, &rec.manifest.key_id) {
                to_remove.insert(rec.manifest.key_id.clone());
            }
        }

        // Phase 2: Branch supersession — for each `(repo, branch, compat_key)`
        // with a non-empty branch, keep only the newest snapshot (`records` is
        // already ordered by `created_unix_ms DESC`).
        let mut newest_per_branch: BTreeMap<(String, String, String), String> = BTreeMap::new();
        for rec in &records {
            if to_remove.contains(&rec.manifest.key_id) || rec.manifest.branch.is_empty() {
                continue;
            }
            let key = (
                rec.manifest.repo.clone(),
                rec.manifest.branch.clone(),
                rec.manifest.compat_key.clone(),
            );
            if let std::collections::btree_map::Entry::Vacant(slot) = newest_per_branch.entry(key) {
                slot.insert(rec.manifest.key_id.clone());
            } else {
                to_remove.insert(rec.manifest.key_id.clone());
            }
        }

        // Phase 3: LRU byte and count caps over remaining live snapshots.
        let mut survivors: Vec<&SnapshotRecord> = records
            .iter()
            .filter(|rec| !to_remove.contains(&rec.manifest.key_id))
            .collect();
        survivors.sort_by_key(|rec| (rec.last_used_unix_ms, rec.manifest.created_unix_ms));

        let mut total_bytes: u64 = survivors
            .iter()
            .fold(0u64, |acc, rec| acc.saturating_add(rec.base_bytes));
        let mut remaining_count = survivors.len();

        for rec in &survivors {
            let over_count = opts.max_count.is_some_and(|cap| remaining_count > cap);
            let over_bytes = opts.max_bytes.is_some_and(|cap| total_bytes > cap);
            if !over_count && !over_bytes {
                break;
            }
            to_remove.insert(rec.manifest.key_id.clone());
            remaining_count = remaining_count.saturating_sub(1);
            total_bytes = total_bytes.saturating_sub(rec.base_bytes);
        }

        let mut removed_keys: Vec<String> = Vec::new();
        let mut removed_bytes: u64 = 0;
        let mut kept_count: usize = 0;
        let mut kept_bytes: u64 = 0;

        for rec in &records {
            if to_remove.contains(&rec.manifest.key_id) {
                if !opts.dry_run {
                    let base = bases_dir.join(&rec.manifest.key_id);
                    if base.exists() {
                        let _ = std::fs::remove_dir_all(&base);
                    }
                }
                removed_keys.push(rec.manifest.key_id.clone());
                removed_bytes = removed_bytes.saturating_add(rec.base_bytes);
            } else {
                kept_count += 1;
                kept_bytes = kept_bytes.saturating_add(rec.base_bytes);
            }
        }
        if !opts.dry_run && !removed_keys.is_empty() {
            crate::cache_lib::sqlite_open::retry_write_txn(
                &self.conn,
                crate::cache_lib::sqlite_open::DEFAULT_BUSY_TIMEOUT,
                |tx| {
                    for key_id in &removed_keys {
                        tx.execute("DELETE FROM snapshots WHERE key_id = ?1", params![key_id])?;
                    }
                    Ok(())
                },
            )
            .map_err(io::Error::other)?;
        }

        if !opts.dry_run && !removed_keys.is_empty() {
            let _ = reclaim_state_db_pages_in(&self.conn, &|| false);
            let _ =
                crate::cache_lib::sqlite_open::idle_wal_checkpoint_passive_in(&self.conn, &|| {
                    false
                });
        }

        Ok(SnapshotGcReport {
            scanned,
            removed_count: removed_keys.len(),
            removed_bytes,
            kept_count,
            kept_bytes,
            removed_keys,
            dry_run: opts.dry_run,
        })
    }

    fn find_by_commit(
        &self,
        bases_dir: &Path,
        repo: &str,
        compat_key: &str,
        commit_sha: &str,
    ) -> io::Result<Option<SnapshotRecord>> {
        self.find_first_present(
            bases_dir,
            "SELECT key_id, repo, branch, commit_sha, parent_shas_json, tree_hash,
                    compat_key, toolchain_hash, target_triple, lockfile_hash,
                    zccache_compat, zccache_version, zccache_entries, zccache_outputs,
                    base_bytes, created_unix_ms, last_used_unix_ms
             FROM snapshots
             WHERE repo = ?1 AND compat_key = ?2 AND commit_sha = ?3
             ORDER BY created_unix_ms DESC",
            params![repo, compat_key, commit_sha],
        )
    }

    fn find_by_tree(
        &self,
        bases_dir: &Path,
        repo: &str,
        compat_key: &str,
        tree_hash: &str,
    ) -> io::Result<Option<SnapshotRecord>> {
        self.find_first_present(
            bases_dir,
            "SELECT key_id, repo, branch, commit_sha, parent_shas_json, tree_hash,
                    compat_key, toolchain_hash, target_triple, lockfile_hash,
                    zccache_compat, zccache_version, zccache_entries, zccache_outputs,
                    base_bytes, created_unix_ms, last_used_unix_ms
             FROM snapshots
             WHERE repo = ?1 AND compat_key = ?2 AND tree_hash = ?3
             ORDER BY created_unix_ms DESC",
            params![repo, compat_key, tree_hash],
        )
    }

    fn find_by_branch(
        &self,
        bases_dir: &Path,
        repo: &str,
        compat_key: &str,
        branch: &str,
    ) -> io::Result<Option<SnapshotRecord>> {
        self.find_first_present(
            bases_dir,
            "SELECT key_id, repo, branch, commit_sha, parent_shas_json, tree_hash,
                    compat_key, toolchain_hash, target_triple, lockfile_hash,
                    zccache_compat, zccache_version, zccache_entries, zccache_outputs,
                    base_bytes, created_unix_ms, last_used_unix_ms
             FROM snapshots
             WHERE repo = ?1 AND compat_key = ?2 AND branch = ?3
             ORDER BY last_used_unix_ms DESC, created_unix_ms DESC",
            params![repo, compat_key, branch],
        )
    }

    fn find_newest_for_repo(
        &self,
        bases_dir: &Path,
        repo: &str,
        compat_key: &str,
    ) -> io::Result<Option<SnapshotRecord>> {
        let mut stmt = self
            .conn
            .prepare(
                "SELECT key_id, repo, branch, commit_sha, parent_shas_json, tree_hash,
                        compat_key, toolchain_hash, target_triple, lockfile_hash,
                        zccache_compat, zccache_version, zccache_entries, zccache_outputs,
                        base_bytes, created_unix_ms, last_used_unix_ms
                 FROM snapshots
                 WHERE repo = ?1 AND compat_key = ?2
                 ORDER BY last_used_unix_ms DESC, created_unix_ms DESC",
            )
            .map_err(io::Error::other)?;
        let rows = stmt
            .query_map(params![repo, compat_key], row_to_record)
            .map_err(io::Error::other)?;
        for row in rows {
            let rec = row.map_err(io::Error::other)?;
            if base_exists(bases_dir, &rec.manifest.key_id) {
                return Ok(Some(rec));
            }
        }
        Ok(None)
    }

    fn find_first_present<P: rusqlite::Params>(
        &self,
        bases_dir: &Path,
        sql: &str,
        query_params: P,
    ) -> io::Result<Option<SnapshotRecord>> {
        let mut stmt = self.conn.prepare(sql).map_err(io::Error::other)?;
        let rows = stmt
            .query_map(query_params, row_to_record)
            .map_err(io::Error::other)?;
        for row in rows {
            let rec = row.map_err(io::Error::other)?;
            if base_exists(bases_dir, &rec.manifest.key_id) {
                return Ok(Some(rec));
            }
        }
        Ok(None)
    }

    /// Query a single record by `key_id`.
    pub fn get(&self, key_id: &str) -> io::Result<Option<SnapshotRecord>> {
        self.conn
            .query_row(
                "SELECT key_id, repo, branch, commit_sha, parent_shas_json, tree_hash,
                        compat_key, toolchain_hash, target_triple, lockfile_hash,
                        zccache_compat, zccache_version, zccache_entries, zccache_outputs,
                        base_bytes, created_unix_ms, last_used_unix_ms
                 FROM snapshots WHERE key_id = ?1",
                params![key_id],
                row_to_record,
            )
            .optional()
            .map_err(io::Error::other)
    }
}

fn base_exists(bases_dir: &Path, key_id: &str) -> bool {
    bases_dir
        .join(key_id)
        .join("zccache")
        .join("snapshot.json")
        .is_file()
}

fn ensure_schema(conn: &Connection) -> rusqlite::Result<()> {
    conn.execute_batch(
        "CREATE TABLE IF NOT EXISTS snapshots (
            key_id TEXT PRIMARY KEY,
            repo TEXT NOT NULL,
            branch TEXT NOT NULL,
            commit_sha TEXT NOT NULL,
            parent_shas_json TEXT NOT NULL,
            tree_hash TEXT NOT NULL,
            compat_key TEXT NOT NULL,
            toolchain_hash TEXT NOT NULL,
            target_triple TEXT NOT NULL,
            lockfile_hash TEXT NOT NULL,
            zccache_compat TEXT NOT NULL,
            zccache_version TEXT NOT NULL,
            zccache_entries INTEGER NOT NULL,
            zccache_outputs INTEGER NOT NULL,
            base_bytes INTEGER NOT NULL,
            created_unix_ms INTEGER NOT NULL,
            last_used_unix_ms INTEGER NOT NULL
        );
        CREATE INDEX IF NOT EXISTS snapshots_by_repo_commit
            ON snapshots(repo, compat_key, commit_sha, created_unix_ms DESC);
        CREATE INDEX IF NOT EXISTS snapshots_by_repo_tree
            ON snapshots(repo, compat_key, tree_hash, created_unix_ms DESC);
        CREATE INDEX IF NOT EXISTS snapshots_by_repo_branch
            ON snapshots(repo, compat_key, branch, last_used_unix_ms DESC);
        CREATE INDEX IF NOT EXISTS snapshots_by_lru
            ON snapshots(last_used_unix_ms ASC);",
    )
}

fn row_to_record(row: &rusqlite::Row<'_>) -> rusqlite::Result<SnapshotRecord> {
    let parent_shas_json: String = row.get(4)?;
    let parent_shas: Vec<String> = serde_json::from_str(&parent_shas_json).unwrap_or_default();
    Ok(SnapshotRecord {
        manifest: SnapshotManifest {
            schema_version: SNAPSHOT_SCHEMA_VERSION,
            key_id: row.get(0)?,
            repo: row.get(1)?,
            branch: row.get(2)?,
            commit_sha: row.get(3)?,
            parent_shas,
            tree_hash: row.get(5)?,
            compat_key: row.get(6)?,
            toolchain_hash: row.get(7)?,
            target_triple: soldr_core::core::TargetSpec::from_stored(&row.get::<_, String>(8)?),
            lockfile_hash: row.get(9)?,
            zccache_compat: row.get(10)?,
            zccache_version: row.get(11)?,
            zccache_entries: row.get::<_, i64>(12)?.max(0) as usize,
            zccache_outputs: row.get::<_, i64>(13)?.max(0) as usize,
            created_unix_ms: row.get::<_, i64>(15)?.max(0) as u64,
        },
        base_bytes: row.get::<_, i64>(14)?.max(0) as u64,
        last_used_unix_ms: row.get::<_, i64>(16)?.max(0) as u64,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::cache_lib::state_store_retention::validate_table_retention_against;

    fn seed_base(bases_dir: &Path, key_id: &str) {
        let dir = bases_dir.join(key_id).join("zccache");
        std::fs::create_dir_all(&dir).expect("mkdir base");
        std::fs::write(dir.join("snapshot.json"), b"{}").expect("write marker");
    }

    fn sample_record(
        key_id: &str,
        branch: &str,
        commit: &str,
        tree: &str,
        bytes: u64,
        ts: u64,
    ) -> SnapshotRecord {
        SnapshotRecord {
            manifest: SnapshotManifest {
                schema_version: SNAPSHOT_SCHEMA_VERSION,
                key_id: key_id.into(),
                compat_key: "compat-1".into(),
                repo: "https://github.com/forge-ci/soldr".into(),
                branch: branch.into(),
                commit_sha: commit.into(),
                parent_shas: vec![],
                tree_hash: tree.into(),
                toolchain_hash: "tc-1".into(),
                target_triple: soldr_core::core::TargetTriple::X86_64_UNKNOWN_LINUX_GNU.into(),
                lockfile_hash: "lock-1".into(),
                zccache_compat: "a".repeat(64),
                zccache_version: "0.1.0".into(),
                zccache_entries: 4,
                zccache_outputs: 8,
                created_unix_ms: ts,
            },
            base_bytes: bytes,
            last_used_unix_ms: ts,
        }
    }

    #[test]
    fn snapshot_ledger_uses_wal_synchronous_off_incremental_and_retention_spec() {
        let root = kernal_api::fs::TemporaryDirectory::new().expect("tempdir");
        let ledger = SnapshotLedger::open(&root.path().join("snapshots.sqlite3")).expect("open");
        let conn = ledger.connection();
        let mode: String = conn
            .query_row("PRAGMA journal_mode", [], |r| r.get(0))
            .expect("journal_mode");
        let sync: i64 = conn
            .query_row("PRAGMA synchronous", [], |r| r.get(0))
            .expect("synchronous");
        let av: i64 = conn
            .query_row("PRAGMA auto_vacuum", [], |r| r.get(0))
            .expect("auto_vacuum");
        assert_eq!(mode.to_ascii_lowercase(), "wal");
        assert_eq!(sync, 0, "snapshots.sqlite3 must use synchronous=OFF");
        assert_eq!(av, 2, "snapshots.sqlite3 must use auto_vacuum=INCREMENTAL");
        validate_table_retention_against(conn, "snapshots.sqlite3", SNAPSHOT_DB_RETENTION_SPECS)
            .expect("all snapshot ledger tables must have TableRetentionSpec");
    }

    #[test]
    fn resolve_best_prefers_exact_then_nearest_ancestor_then_branch_fallback() {
        let root = kernal_api::fs::TemporaryDirectory::new().expect("tempdir");
        let bases = root.path().join("bases");
        let ledger = SnapshotLedger::open(&root.path().join("snapshots.sqlite3")).expect("open");

        let main_rec = sample_record("k-main", "main", "c1", "t1", 100, 1000);
        let anc_rec = sample_record("k-anc", "feat", "c2", "t2", 100, 2000);
        let head_rec = sample_record("k-head", "feat", "c3", "t3", 100, 3000);
        for rec in [&main_rec, &anc_rec, &head_rec] {
            seed_base(&bases, &rec.manifest.key_id);
            ledger.upsert(rec).expect("upsert");
        }

        // ExactHead
        let exact = ledger
            .resolve_best(
                &bases,
                &ResolveQuery {
                    repo: "https://github.com/forge-ci/soldr",
                    compat_key: "compat-1",
                    head_commit: Some("c3"),
                    head_tree: Some("t3"),
                    first_parent_ancestors: &["c3".into(), "c2".into(), "c1".into()],
                    branch_lineage: &["feat".into(), "main".into()],
                },
            )
            .expect("resolve")
            .expect("hit");
        assert_eq!(exact.match_kind, SnapshotMatchKind::ExactHead);
        assert_eq!(exact.ancestor_distance, Some(0));
        assert_eq!(exact.record.manifest.key_id, "k-head");

        // NearestAncestor (HEAD = c4 whose parents are [c4, c2, c1])
        let nearest = ledger
            .resolve_best(
                &bases,
                &ResolveQuery {
                    repo: "https://github.com/forge-ci/soldr",
                    compat_key: "compat-1",
                    head_commit: Some("c4"),
                    head_tree: Some("t4"),
                    first_parent_ancestors: &["c4".into(), "c2".into(), "c1".into()],
                    branch_lineage: &["feat".into(), "main".into()],
                },
            )
            .expect("resolve")
            .expect("hit");
        assert_eq!(nearest.match_kind, SnapshotMatchKind::NearestAncestor);
        assert_eq!(nearest.ancestor_distance, Some(1));
        assert_eq!(nearest.record.manifest.key_id, "k-anc");

        // BranchFallback (unrelated history)
        let fallback = ledger
            .resolve_best(
                &bases,
                &ResolveQuery {
                    repo: "https://github.com/forge-ci/soldr",
                    compat_key: "compat-1",
                    head_commit: Some("c99"),
                    head_tree: Some("t99"),
                    first_parent_ancestors: &["c99".into()],
                    branch_lineage: &["other".into(), "main".into()],
                },
            )
            .expect("resolve")
            .expect("hit");
        assert_eq!(fallback.match_kind, SnapshotMatchKind::BranchFallback);
        assert_eq!(fallback.ancestor_distance, None);
        assert_eq!(fallback.record.manifest.key_id, "k-main");
    }

    #[test]
    fn gc_supersedes_older_branch_snapshots_and_enforces_lru_cap() {
        let root = kernal_api::fs::TemporaryDirectory::new().expect("tempdir");
        let bases = root.path().join("bases");
        let ledger = SnapshotLedger::open(&root.path().join("snapshots.sqlite3")).expect("open");

        let r1 = sample_record("k-old-main", "main", "c1", "t1", 500, 1000);
        let r2 = sample_record("k-new-main", "main", "c2", "t2", 500, 2000);
        let r3 = sample_record("k-feat", "feat", "c3", "t3", 500, 3000);
        for rec in [&r1, &r2, &r3] {
            seed_base(&bases, &rec.manifest.key_id);
            ledger.upsert(rec).expect("upsert");
        }

        // Dry run removes nothing on disk.
        let dry = ledger
            .gc(
                &bases,
                SnapshotGcOptions {
                    max_bytes: Some(600),
                    max_count: None,
                    dry_run: true,
                },
            )
            .expect("dry gc");
        assert_eq!(dry.removed_count, 2);
        assert!(bases.join("k-old-main").exists());

        // Real GC removes superseded k-old-main + oldest surviving k-new-main to fit 600 bytes.
        let report = ledger
            .gc(
                &bases,
                SnapshotGcOptions {
                    max_bytes: Some(600),
                    max_count: None,
                    dry_run: false,
                },
            )
            .expect("gc");
        assert_eq!(report.removed_count, 2);
        assert_eq!(report.kept_count, 1);
        assert!(!bases.join("k-old-main").exists());
        assert!(!bases.join("k-new-main").exists());
        assert!(bases.join("k-feat").exists());
    }

    #[test]
    fn snapshot_ledger_gc_passively_checkpoints_wal_without_blocking_readers() {
        let dir = kernal_api::fs::TemporaryDirectory::new().expect("tempdir");
        let db_path = dir.path().join("snapshots.sqlite3");
        let bases = dir.path().join("bases");
        let ledger = SnapshotLedger::open(&db_path).expect("open ledger");
        ledger
            .connection()
            .execute_batch("PRAGMA wal_autocheckpoint = 0;")
            .expect("disable autocheckpoint");

        let r1 = sample_record("k1", "main", "c1", "t1", 500, 10);
        let r2 = sample_record("k2", "main", "c2", "t2", 500, 20);
        let r3 = sample_record("k3", "feat", "c3", "t3", 500, 30);
        for rec in [&r1, &r2, &r3] {
            seed_base(&bases, &rec.manifest.key_id);
            ledger.upsert(rec).expect("upsert");
        }

        let report = ledger
            .gc(
                &bases,
                SnapshotGcOptions {
                    max_bytes: None,
                    max_count: Some(2),
                    dry_run: false,
                },
            )
            .expect("gc 1");
        assert_eq!(report.removed_count, 1);

        let (busy, log, checkpointed): (i32, i32, i32) = ledger
            .connection()
            .query_row("PRAGMA wal_checkpoint(PASSIVE)", [], |r| {
                Ok((r.get(0)?, r.get(1)?, r.get(2)?))
            })
            .expect("check wal checkpoint");
        assert_eq!(
            (busy, log),
            (0, checkpointed),
            "snapshot_store GC must passively checkpoint WAL frames (soldr#5098)"
        );

        let reader = crate::cache_lib::sqlite_open::open_read_only(
            &db_path,
            std::time::Duration::from_secs(5),
        )
        .expect("open ro reader");
        reader
            .with_read_snapshot(|reader| {
                let _: i64 =
                    reader.query_row("SELECT COUNT(*) FROM snapshots", [], |r| r.get(0))?;

                let started = std::time::Instant::now();
                let report2 = ledger
                    .gc(
                        &bases,
                        SnapshotGcOptions {
                            max_bytes: None,
                            max_count: Some(1),
                            dry_run: false,
                        },
                    )
                    .expect("gc 2 under active reader");
                assert_eq!(report2.removed_count, 1);
                assert!(
                    started.elapsed() < std::time::Duration::from_secs(10),
                    "snapshot_store GC must not stall behind an active WAL reader (elapsed={:?})",
                    started.elapsed()
                );
                Ok(())
            })
            .unwrap();
    }
}
