//! Attestation snapshot base layers and `delta-layer-1` management (soldr#4498).
//!
//! Freezes passing gate `target/` trees into immutable, content-addressed base
//! snapshots keyed by `(repo, tree_hash, toolchain_hash, target_triple,
//! feature_set, lockfile_hash, dylint_driver_abi, codegen_env)`.
//!
//! CI jobs and descendant commits check out the nearest attested ancestor base
//! snapshot as a writable `delta-layer-1` (depth 1, never stacked). Exclusive
//! per-job bytes are measured against the base manifest, and snapshots are
//! garbage-collected by branch supersession and LRU.

use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::io::{self, Write as _};
use std::path::{Path, PathBuf};
use std::time::{SystemTime, UNIX_EPOCH};

use clap::ValueEnum;
use kernal_api::hash::Sha256Hasher;
use rusqlite::{params, OptionalExtension};
use serde::{Deserialize, Serialize};

#[path = "attest_snapshot_cli.rs"]
mod cli;
pub use cli::maybe_freeze_worker_target;
pub use cli::{run_cli, SnapshotArgs, SnapshotCommand};

pub const SNAPSHOT_STORE_ENV: &str = "SOLDR_ATTEST_SNAPSHOT_STORE";
pub const DELTA_LAYER_MARKER: &str = ".soldr-delta-layer.json";
pub const DEFAULT_MAX_DELTA_BYTES: u64 = 4 * 1024 * 1024 * 1024; // 4 GiB
const KEY_DOMAIN: &str = "soldr-attest-snapshot-key-v1";
const COMPAT_DOMAIN: &str = "soldr-attest-snapshot-compat-v1";

/// Storage backend used to materialize immutable base layers and `delta-layer-1`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, ValueEnum, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SnapshotBackend {
    Auto,
    Btrfs,
    Reflink,
    Copy,
}

impl SnapshotBackend {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Auto => "auto",
            Self::Btrfs => "btrfs",
            Self::Reflink => "reflink",
            Self::Copy => "copy",
        }
    }

    pub fn parse_stored(value: &str) -> Self {
        match value {
            "btrfs" => Self::Btrfs,
            "reflink" => Self::Reflink,
            _ => Self::Copy,
        }
    }
}

/// Canonical content-addressing key for an attestation base snapshot.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SnapshotKey {
    pub repo: String,
    pub tree_hash: String,
    pub toolchain_hash: String,
    pub target_triple: soldr_core::core::TargetSpec,
    pub feature_set: BTreeSet<String>,
    pub lockfile_hash: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub dylint_driver_abi: Option<String>,
    #[serde(default)]
    pub codegen_env: BTreeMap<String, String>,
}

impl SnapshotKey {
    pub fn normalized_repo(&self) -> String {
        self.repo.trim().to_ascii_lowercase()
    }

    /// Deterministic SHA-256 over the full key including `tree_hash`.
    pub fn key_id(&self) -> io::Result<String> {
        let canonical = serde_json::to_vec(&serde_json::json!({
            "repo": self.normalized_repo(),
            "tree_hash": self.tree_hash,
            "toolchain_hash": self.toolchain_hash,
            "target_triple": self.target_triple,
            "feature_set": self.feature_set,
            "lockfile_hash": self.lockfile_hash,
            "dylint_driver_abi": self.dylint_driver_abi,
            "codegen_env": self.codegen_env,
        }))
        .map_err(io::Error::other)?;
        let mut buf = Vec::with_capacity(KEY_DOMAIN.len() + 1 + canonical.len());
        buf.extend_from_slice(KEY_DOMAIN.as_bytes());
        buf.push(0);
        buf.extend_from_slice(&canonical);
        Ok(Sha256Hasher::digest(&buf).to_hex())
    }

    /// Deterministic SHA-256 over compatibility dimensions (excluding `tree_hash`).
    /// Descendant commits can only share a base snapshot with identical `compat_key`.
    pub fn compat_key(&self) -> io::Result<String> {
        let canonical = serde_json::to_vec(&serde_json::json!({
            "repo": self.normalized_repo(),
            "toolchain_hash": self.toolchain_hash,
            "target_triple": self.target_triple,
            "feature_set": self.feature_set,
            "lockfile_hash": self.lockfile_hash,
            "dylint_driver_abi": self.dylint_driver_abi,
            "codegen_env": self.codegen_env,
        }))
        .map_err(io::Error::other)?;
        let mut buf = Vec::with_capacity(COMPAT_DOMAIN.len() + 1 + canonical.len());
        buf.extend_from_slice(COMPAT_DOMAIN.as_bytes());
        buf.push(0);
        buf.extend_from_slice(&canonical);
        Ok(Sha256Hasher::digest(&buf).to_hex())
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ManifestEntry {
    pub size: u64,
    pub sha256: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SnapshotRecord {
    pub key_id: String,
    pub compat_key: String,
    pub repo: String,
    pub branch: String,
    pub tree_hash: String,
    pub toolchain_hash: String,
    pub target_triple: soldr_core::core::TargetSpec,
    pub lockfile_hash: String,
    pub created_unix_ms: u64,
    pub last_used_unix_ms: u64,
    pub total_bytes: u64,
    pub file_count: u64,
    pub backend: SnapshotBackend,
    pub path: PathBuf,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub superseded_by: Option<String>,
}

/// Marker stored inside a checked-out CI job target dir recording its flat
/// `delta-layer-1` binding (depth is always 1; deltas never stack).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct DeltaLayerMarker {
    pub schema_version: u32,
    pub depth: u8,
    pub base_snapshot_key: String,
    pub base_compat_key: String,
    pub base_tree_hash: String,
    pub base_repo: String,
    pub base_branch: String,
    pub base_file_count: u64,
    pub base_total_bytes: u64,
    pub max_delta_bytes: u64,
    pub backend: SnapshotBackend,
    pub base_manifest: BTreeMap<String, ManifestEntry>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum MatchKind {
    ExactHead,
    NearestAncestor { distance: usize },
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ResolvedSnapshot {
    pub match_kind: MatchKind,
    pub record: SnapshotRecord,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct DeltaStatus {
    pub depth: u8,
    pub base_snapshot_key: String,
    pub base_tree_hash: String,
    pub reused_files: u64,
    pub reused_bytes: u64,
    pub delta_files: u64,
    pub delta_bytes: u64,
    pub deleted_files: u64,
    pub warm_start_hit_rate: f64,
    pub max_delta_bytes: u64,
    pub delta_exceeds_threshold: bool,
    pub superseded_by: Option<String>,
    pub needs_rebase: bool,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct GcReport {
    pub evicted_superseded: Vec<String>,
    pub evicted_lru: Vec<String>,
    pub reclaimed_bytes: u64,
    pub remaining_snapshots: usize,
    pub remaining_bytes: u64,
}

/// Content-addressed store of immutable attestation base snapshots.
pub struct SnapshotStore {
    root: PathBuf,
}

impl SnapshotStore {
    pub fn open(root: impl Into<PathBuf>) -> io::Result<Self> {
        let root = root.into();
        fs::create_dir_all(root.join("bases"))?;
        fs::create_dir_all(root.join("manifests"))?;
        let store = Self { root };
        store.init_db()?;
        Ok(store)
    }

    fn db(&self) -> io::Result<crate::cache_lib::sqlite_open::WalReadWriteConn> {
        const ATTEST_SNAPSHOT_SCHEMA_VERSION: i32 = 1;
        // soldr#4704 + #4695 + #5081 + #5084: retried WAL open with corruption
        // recovery, user_version fast path to skip per-open DDL, and
        // synchronous=OFF on disposable snapshot catalogs.
        crate::cache_lib::sqlite_open::open_with_setup_or_recover(
            &self.root.join("snapshots.sqlite3"),
            crate::cache_lib::sqlite_open::DEFAULT_BUSY_TIMEOUT,
            |conn| {
                conn.execute_batch("PRAGMA synchronous=OFF;")?;
                let uv: i32 = conn.query_row("PRAGMA user_version", [], |row| row.get(0))?;
                let mode: String = conn.query_row("PRAGMA journal_mode", [], |row| row.get(0))?;
                if uv == ATTEST_SNAPSHOT_SCHEMA_VERSION && mode.eq_ignore_ascii_case("wal") {
                    return Ok(());
                }
                let page_count: i64 = conn.query_row("PRAGMA page_count", [], |row| row.get(0))?;
                if page_count == 0 {
                    conn.execute_batch("PRAGMA auto_vacuum = INCREMENTAL;")?;
                }
                if !mode.eq_ignore_ascii_case("wal") {
                    let _switched: String =
                        conn.query_row("PRAGMA journal_mode=WAL", [], |row| row.get(0))?;
                }
                conn.execute_batch(
                    "CREATE TABLE IF NOT EXISTS snapshots (
                        key_id TEXT PRIMARY KEY,
                        compat_key TEXT NOT NULL,
                        repo TEXT NOT NULL,
                        branch TEXT NOT NULL,
                        tree_hash TEXT NOT NULL,
                        toolchain_hash TEXT NOT NULL,
                        target_triple TEXT NOT NULL,
                        lockfile_hash TEXT NOT NULL,
                        created_unix_ms INTEGER NOT NULL,
                        last_used_unix_ms INTEGER NOT NULL,
                        total_bytes INTEGER NOT NULL,
                        file_count INTEGER NOT NULL,
                        backend TEXT NOT NULL,
                        path TEXT NOT NULL,
                        superseded_by TEXT
                    );
                    CREATE INDEX IF NOT EXISTS idx_snapshots_compat_tree
                        ON snapshots(compat_key, tree_hash);
                    CREATE INDEX IF NOT EXISTS idx_snapshots_branch
                        ON snapshots(repo, branch, compat_key);
                    CREATE INDEX IF NOT EXISTS idx_snapshots_lru
                        ON snapshots(last_used_unix_ms);",
                )?;
                conn.execute_batch(&format!(
                    "PRAGMA user_version = {ATTEST_SNAPSHOT_SCHEMA_VERSION};"
                ))?;
                Ok(())
            },
        )
        .map_err(io::Error::other)
    }

    fn init_db(&self) -> io::Result<()> {
        let _conn = self.db()?;
        Ok(())
    }

    /// Freeze a passing gate `target/` directory into an immutable base snapshot.
    ///
    /// Always produces a flat base snapshot (depth 0): if `source_target_dir`
    /// itself carried a `delta-layer-1` marker, that marker is stripped so deltas
    /// never stack. Marks older snapshots on the same `(repo, branch, compat_key)`
    /// as superseded by this snapshot.
    pub async fn freeze(
        &self,
        source_target_dir: &Path,
        key: &SnapshotKey,
        branch: &str,
        backend: SnapshotBackend,
        now_ms: Option<u64>,
    ) -> io::Result<SnapshotRecord> {
        if !source_target_dir.is_dir() {
            return Err(io::Error::new(
                io::ErrorKind::NotFound,
                format!(
                    "target directory does not exist: {}",
                    source_target_dir.display()
                ),
            ));
        }
        let key_id = key.key_id()?;
        let compat_key = key.compat_key()?;
        let now = now_ms.unwrap_or_else(current_unix_ms);

        // Repeat gate of the exact same tree/key: refresh LRU and return existing base.
        if let Some(existing) = self.get_by_key(&key_id)? {
            if existing.path.is_dir() {
                self.touch_lru(&key_id, now)?;
                let mut refreshed = existing;
                refreshed.last_used_unix_ms = now;
                return Ok(refreshed);
            }
        }

        let bases_dir = self.root.join("bases");
        let (base_dir, chosen_backend, manifest, total_bytes) =
            materialize_immutable_base(source_target_dir, &bases_dir, &key_id, backend).await?;
        let file_count = manifest.len() as u64;

        let manifest_path = self.manifest_path(&key_id);
        write_json_atomic(&manifest_path, &manifest)?;

        let record = SnapshotRecord {
            key_id: key_id.clone(),
            compat_key: compat_key.clone(),
            repo: key.normalized_repo(),
            branch: branch.to_owned(),
            tree_hash: key.tree_hash.clone(),
            toolchain_hash: key.toolchain_hash.clone(),
            target_triple: key.target_triple.clone(),
            lockfile_hash: key.lockfile_hash.clone(),
            created_unix_ms: now,
            last_used_unix_ms: now,
            total_bytes,
            file_count,
            backend: chosen_backend,
            path: base_dir,
            superseded_by: None,
        };

        let conn = self.db()?;
        let path_str = record.path.to_string_lossy().into_owned();
        crate::cache_lib::sqlite_open::retry_write_txn(
            &conn,
            crate::cache_lib::sqlite_open::DEFAULT_BUSY_TIMEOUT,
            |tx| {
                // Mark earlier snapshots on the same (repo, branch, compat_key) as superseded.
                tx.execute(
                    "UPDATE snapshots SET superseded_by = ?1
                     WHERE repo = ?2 AND branch = ?3 AND compat_key = ?4
                       AND key_id != ?1 AND superseded_by IS NULL",
                    params![key_id, record.repo, record.branch, compat_key],
                )?;
                tx.execute(
                    "INSERT OR REPLACE INTO snapshots (
                        key_id, compat_key, repo, branch, tree_hash, toolchain_hash,
                        target_triple, lockfile_hash, created_unix_ms, last_used_unix_ms,
                        total_bytes, file_count, backend, path, superseded_by
                    ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12, ?13, ?14, NULL)",
                    params![
                        record.key_id,
                        record.compat_key,
                        record.repo,
                        record.branch,
                        record.tree_hash,
                        record.toolchain_hash,
                        record.target_triple.as_str(),
                        record.lockfile_hash,
                        i64::try_from(record.created_unix_ms).unwrap_or(i64::MAX),
                        i64::try_from(record.last_used_unix_ms).unwrap_or(i64::MAX),
                        i64::try_from(record.total_bytes).unwrap_or(i64::MAX),
                        i64::try_from(record.file_count).unwrap_or(i64::MAX),
                        record.backend.as_str(),
                        path_str,
                    ],
                )?;
                Ok(())
            },
        )
        .map_err(io::Error::other)?;
        Ok(record)
    }

    /// Resolve the exact head snapshot or nearest attested ancestor matching
    /// `key.compat_key()`. `ancestors` must be ordered nearest-first starting
    /// with `HEAD^{tree}`.
    pub fn resolve_base(
        &self,
        key: &SnapshotKey,
        ancestors: &[String],
        now_ms: Option<u64>,
    ) -> io::Result<Option<ResolvedSnapshot>> {
        let compat_key = key.compat_key()?;
        let now = now_ms.unwrap_or_else(current_unix_ms);
        let conn = self.db()?;
        for (distance, tree) in ancestors.iter().enumerate() {
            let found = conn
                .query_row(
                    "SELECT key_id, compat_key, repo, branch, tree_hash, toolchain_hash,
                            target_triple, lockfile_hash, created_unix_ms, last_used_unix_ms,
                            total_bytes, file_count, backend, path, superseded_by
                     FROM snapshots
                     WHERE compat_key = ?1 AND tree_hash = ?2
                     ORDER BY created_unix_ms DESC
                     LIMIT 1",
                    params![compat_key, tree],
                    row_to_record,
                )
                .optional()
                .map_err(io::Error::other)?;
            if let Some(mut record) = found {
                if !record.path.is_dir() {
                    continue;
                }
                // soldr#5083: touch LRU on the already-open connection (after
                // the read statement finished) instead of opening a second
                // nested write handle while `conn` is still live.
                touch_lru_in(&conn, &record.key_id, now)?;
                record.last_used_unix_ms = now;
                let match_kind = if distance == 0 {
                    MatchKind::ExactHead
                } else {
                    MatchKind::NearestAncestor { distance }
                };
                return Ok(Some(ResolvedSnapshot { match_kind, record }));
            }
        }
        Ok(None)
    }

    /// Materialize a writable `delta-layer-1` working target directory directly
    /// from an immutable base snapshot. Never stacks deltas.
    pub async fn checkout_delta_layer_1(
        &self,
        key_id: &str,
        dest_target_dir: &Path,
        max_delta_bytes: u64,
        backend: SnapshotBackend,
        now_ms: Option<u64>,
    ) -> io::Result<DeltaLayerMarker> {
        let record = self.get_by_key(key_id)?.ok_or_else(|| {
            io::Error::new(
                io::ErrorKind::NotFound,
                format!("snapshot {key_id} not found in store"),
            )
        })?;
        if !record.path.is_dir() {
            return Err(io::Error::new(
                io::ErrorKind::NotFound,
                format!("snapshot base directory missing: {}", record.path.display()),
            ));
        }
        if record.path.join(DELTA_LAYER_MARKER).exists() {
            return Err(io::Error::other(
                "refusing to stack deltas: base snapshot contains a delta-layer marker",
            ));
        }
        if dest_target_dir.exists() {
            remove_tree(dest_target_dir, SnapshotBackend::Copy).await?;
        }
        let manifest: BTreeMap<String, ManifestEntry> =
            serde_json::from_slice(&fs::read(self.manifest_path(key_id))?)
                .map_err(io::Error::other)?;
        let effective_backend =
            materialize_writable_delta(&record.path, dest_target_dir, record.backend, backend)
                .await?;
        let now = now_ms.unwrap_or_else(current_unix_ms);
        self.touch_lru(key_id, now)?;

        let marker = DeltaLayerMarker {
            schema_version: 1,
            depth: 1,
            base_snapshot_key: record.key_id,
            base_compat_key: record.compat_key,
            base_tree_hash: record.tree_hash,
            base_repo: record.repo,
            base_branch: record.branch,
            base_file_count: record.file_count,
            base_total_bytes: record.total_bytes,
            max_delta_bytes,
            backend: effective_backend,
            base_manifest: manifest,
        };
        write_json_atomic(&dest_target_dir.join(DELTA_LAYER_MARKER), &marker)?;
        Ok(marker)
    }

    /// Measure warm-start reuse and exclusive delta bytes for a checked-out
    /// `delta-layer-1` target directory, and indicate whether rebase is needed.
    pub fn measure_delta(
        &self,
        dest_target_dir: &Path,
        override_max_delta_bytes: Option<u64>,
    ) -> io::Result<DeltaStatus> {
        let marker: DeltaLayerMarker =
            serde_json::from_slice(&fs::read(dest_target_dir.join(DELTA_LAYER_MARKER))?)
                .map_err(io::Error::other)?;
        let current = scan_tree_manifest(dest_target_dir)?;
        let mut reused_files = 0u64;
        let mut reused_bytes = 0u64;
        let mut delta_files = 0u64;
        let mut delta_bytes = 0u64;
        for (path, entry) in &current {
            if marker.base_manifest.get(path) == Some(entry) {
                reused_files += 1;
                reused_bytes = reused_bytes.saturating_add(entry.size);
            } else {
                delta_files += 1;
                delta_bytes = delta_bytes.saturating_add(entry.size);
            }
        }
        let deleted_files = marker
            .base_manifest
            .keys()
            .filter(|path| !current.contains_key(*path))
            .count() as u64;
        let total = reused_bytes.saturating_add(delta_bytes);
        let warm_start_hit_rate = if total == 0 {
            1.0
        } else {
            reused_bytes as f64 / total as f64
        };
        let threshold = override_max_delta_bytes.unwrap_or(marker.max_delta_bytes);
        let delta_exceeds_threshold = delta_bytes > threshold;
        let superseded_by = self
            .get_by_key(&marker.base_snapshot_key)?
            .and_then(|rec| rec.superseded_by);
        let needs_rebase = delta_exceeds_threshold || superseded_by.is_some();
        Ok(DeltaStatus {
            depth: marker.depth,
            base_snapshot_key: marker.base_snapshot_key,
            base_tree_hash: marker.base_tree_hash,
            reused_files,
            reused_bytes,
            delta_files,
            delta_bytes,
            deleted_files,
            warm_start_hit_rate,
            max_delta_bytes: threshold,
            delta_exceeds_threshold,
            superseded_by,
            needs_rebase,
        })
    }

    /// Garbage-collect snapshots: evict branch-superseded snapshots first, then
    /// evict remaining snapshots in LRU order until both count and byte budgets
    /// are satisfied.
    pub async fn gc(&self, max_snapshots: usize, max_bytes: u64) -> io::Result<GcReport> {
        let mut all = self.list(None)?;
        let mut evicted_superseded = Vec::new();
        let mut evicted_lru = Vec::new();
        let mut victims = Vec::new();
        let mut reclaimed_bytes = 0u64;

        // Pass 1: evict all snapshots superseded by a newer attestation on the same branch.
        let mut active = Vec::new();
        for record in all.drain(..) {
            if record.superseded_by.is_some() {
                reclaimed_bytes = reclaimed_bytes.saturating_add(record.total_bytes);
                evicted_superseded.push(record.key_id.clone());
                victims.push(record);
            } else {
                active.push(record);
            }
        }

        // Pass 2: evict remaining snapshots by LRU (oldest last_used_unix_ms first).
        active.sort_by_key(|r| (r.last_used_unix_ms, r.created_unix_ms));
        let mut remaining_bytes: u64 = active.iter().map(|r| r.total_bytes).sum();
        let mut keep_start = 0usize;
        while keep_start < active.len()
            && ((active.len() - keep_start) > max_snapshots || remaining_bytes > max_bytes)
        {
            let victim = active[keep_start].clone();
            reclaimed_bytes = reclaimed_bytes.saturating_add(victim.total_bytes);
            remaining_bytes = remaining_bytes.saturating_sub(victim.total_bytes);
            evicted_lru.push(victim.key_id.clone());
            victims.push(victim);
            keep_start += 1;
        }

        // Evict victim trees asynchronously before opening SQLite so no !Send
        // connection crosses `.await` and one connection deletes every row.
        for victim in &victims {
            if victim.path.exists() {
                remove_tree(&victim.path, victim.backend).await?;
            }
            let manifest_path = self.manifest_path(&victim.key_id);
            if manifest_path.exists() {
                let _ = fs::remove_file(&manifest_path);
            }
        }
        if !victims.is_empty() {
            let conn = self.db()?;
            self.delete_records(&conn, &victims)?;
            let _ = crate::cache_lib::state_store::reclaim_state_db_pages_in(&conn, &|| false);
            let _ = crate::cache_lib::sqlite_open::idle_wal_checkpoint_passive_in(&conn, &|| false);
        }

        Ok(GcReport {
            evicted_superseded,
            evicted_lru,
            reclaimed_bytes,
            remaining_snapshots: active.len() - keep_start,
            remaining_bytes,
        })
    }

    pub fn list(&self, repo_filter: Option<&str>) -> io::Result<Vec<SnapshotRecord>> {
        let conn = self.db()?;
        let mut out = Vec::new();
        if let Some(repo) = repo_filter {
            let mut stmt = conn
                .prepare(
                    "SELECT key_id, compat_key, repo, branch, tree_hash, toolchain_hash,
                            target_triple, lockfile_hash, created_unix_ms, last_used_unix_ms,
                            total_bytes, file_count, backend, path, superseded_by
                     FROM snapshots WHERE repo = ?1 ORDER BY last_used_unix_ms DESC",
                )
                .map_err(io::Error::other)?;
            let rows = stmt
                .query_map([repo.to_ascii_lowercase()], row_to_record)
                .map_err(io::Error::other)?;
            for row in rows {
                out.push(row.map_err(io::Error::other)?);
            }
        } else {
            let mut stmt = conn
                .prepare(
                    "SELECT key_id, compat_key, repo, branch, tree_hash, toolchain_hash,
                            target_triple, lockfile_hash, created_unix_ms, last_used_unix_ms,
                            total_bytes, file_count, backend, path, superseded_by
                     FROM snapshots ORDER BY last_used_unix_ms DESC",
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

    pub fn get_by_key(&self, key_id: &str) -> io::Result<Option<SnapshotRecord>> {
        let conn = self.db()?;
        conn.query_row(
            "SELECT key_id, compat_key, repo, branch, tree_hash, toolchain_hash,
                    target_triple, lockfile_hash, created_unix_ms, last_used_unix_ms,
                    total_bytes, file_count, backend, path, superseded_by
             FROM snapshots WHERE key_id = ?1",
            [key_id],
            row_to_record,
        )
        .optional()
        .map_err(io::Error::other)
    }

    fn touch_lru(&self, key_id: &str, now_ms: u64) -> io::Result<()> {
        let conn = self.db()?;
        touch_lru_in(&conn, key_id, now_ms)
    }

    fn delete_records(
        &self,
        conn: &crate::cache_lib::sqlite_open::WalReadWriteConn,
        records: &[SnapshotRecord],
    ) -> io::Result<()> {
        crate::cache_lib::sqlite_open::retry_write_txn(
            conn,
            crate::cache_lib::sqlite_open::DEFAULT_BUSY_TIMEOUT,
            |tx| {
                for record in records {
                    tx.execute("DELETE FROM snapshots WHERE key_id = ?1", [&record.key_id])?;
                }
                Ok(())
            },
        )
        .map_err(io::Error::other)?;
        Ok(())
    }

    fn manifest_path(&self, key_id: &str) -> PathBuf {
        self.root.join("manifests").join(format!("{key_id}.json"))
    }
}

fn touch_lru_in(
    conn: &crate::cache_lib::sqlite_open::WalReadWriteConn,
    key_id: &str,
    now_ms: u64,
) -> io::Result<()> {
    crate::cache_lib::sqlite_open::retry_write_txn(
        conn,
        crate::cache_lib::sqlite_open::DEFAULT_BUSY_TIMEOUT,
        |tx| {
            tx.execute(
                "UPDATE snapshots SET last_used_unix_ms = ?1 WHERE key_id = ?2",
                params![i64::try_from(now_ms).unwrap_or(i64::MAX), key_id],
            )?;
            Ok(())
        },
    )
    .map_err(io::Error::other)?;
    Ok(())
}

fn row_to_record(row: &rusqlite::Row<'_>) -> rusqlite::Result<SnapshotRecord> {
    let backend_str: String = row.get(12)?;
    let path_str: String = row.get(13)?;
    Ok(SnapshotRecord {
        key_id: row.get(0)?,
        compat_key: row.get(1)?,
        repo: row.get(2)?,
        branch: row.get(3)?,
        tree_hash: row.get(4)?,
        toolchain_hash: row.get(5)?,
        target_triple: soldr_core::core::TargetSpec::from_stored(&row.get::<_, String>(6)?),
        lockfile_hash: row.get(7)?,
        created_unix_ms: row.get::<_, i64>(8)?.max(0) as u64,
        last_used_unix_ms: row.get::<_, i64>(9)?.max(0) as u64,
        total_bytes: row.get::<_, i64>(10)?.max(0) as u64,
        file_count: row.get::<_, i64>(11)?.max(0) as u64,
        backend: SnapshotBackend::parse_stored(&backend_str),
        path: PathBuf::from(path_str),
        superseded_by: row.get(14)?,
    })
}

fn current_unix_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_millis() as u64
}

fn write_json_atomic(path: &Path, value: &impl Serialize) -> io::Result<()> {
    let parent = path
        .parent()
        .filter(|p| !p.as_os_str().is_empty())
        .unwrap_or_else(|| Path::new("."));
    fs::create_dir_all(parent)?;
    let bytes = serde_json::to_vec_pretty(value).map_err(io::Error::other)?;
    let mut staging = kernal_api::fs::TemporaryFile::new_in(parent)?;
    staging.write_all(&bytes)?;
    staging.persist(path).map_err(|e| e.error)?;
    Ok(())
}

fn scan_tree_manifest(root: &Path) -> io::Result<BTreeMap<String, ManifestEntry>> {
    let mut manifest = BTreeMap::new();
    for entry in kernal_api::fs::DirectoryWalk::new(root.to_path_buf()).walk() {
        let entry = entry.map_err(io::Error::other)?;
        if entry.depth() == 0 || !entry.is_file() {
            continue;
        }
        let abs = entry.into_path();
        let rel = abs.strip_prefix(root).map_err(io::Error::other)?;
        let rel_str = rel
            .components()
            .map(|c| {
                c.as_os_str()
                    .to_str()
                    .ok_or_else(|| io::Error::other("non-UTF-8 snapshot path"))
            })
            .collect::<io::Result<Vec<_>>>()?
            .join("/");
        if rel_str == DELTA_LAYER_MARKER {
            continue;
        }
        let data = fs::read(&abs)?;
        manifest.insert(
            rel_str,
            ManifestEntry {
                size: data.len() as u64,
                sha256: Sha256Hasher::digest(&data).to_hex(),
            },
        );
    }
    Ok(manifest)
}

async fn try_btrfs_snapshot(src: &Path, dest: &Path, readonly: bool) -> bool {
    use crate::cache_lib::tools::btrfs::{BtrfsOptions, BtrfsSnapshotMode, BtrfsTool};
    let mode = if readonly {
        BtrfsSnapshotMode::ReadOnly
    } else {
        BtrfsSnapshotMode::ReadWrite
    };
    BtrfsTool::new(BtrfsOptions::default())
        .create_snapshot(src, dest, mode)
        .await
        .is_ok()
}

async fn try_btrfs_delete(path: &Path) -> bool {
    use crate::cache_lib::tools::btrfs::{BtrfsOptions, BtrfsTool};
    BtrfsTool::new(BtrfsOptions::default())
        .delete_subvolume(path)
        .await
        .is_ok()
}

fn copy_tree_with_mode(
    src: &Path,
    dest: &Path,
    prefer_reflink: bool,
    skip_delta_marker: bool,
) -> io::Result<bool> {
    if prefer_reflink {
        let report = crate::cache_lib::reflink_tree::materialize_tree_reflink_or_copy(
            src,
            dest,
            crate::cache_lib::reflink_tree::MaterializeOptions {
                skip_existing: false,
            },
        )?;
        if skip_delta_marker {
            let marker = dest.join(DELTA_LAYER_MARKER);
            if marker.exists() {
                let _ = fs::remove_file(&marker);
            }
        }
        return Ok(report.files_reflinked > 0 || report.files_materialized == 0);
    }

    fs::create_dir_all(dest)?;
    for entry in kernal_api::fs::DirectoryWalk::new(src.to_path_buf()).walk() {
        let entry = entry.map_err(io::Error::other)?;
        if entry.depth() == 0 {
            continue;
        }
        let is_dir = entry.is_directory();
        let is_file = entry.is_file();
        let abs = entry.into_path();
        let rel = abs.strip_prefix(src).map_err(io::Error::other)?;
        if skip_delta_marker && rel == Path::new(DELTA_LAYER_MARKER) {
            continue;
        }
        let target = dest.join(rel);
        if is_dir {
            fs::create_dir_all(&target)?;
        } else if is_file {
            if let Some(parent) = target.parent() {
                fs::create_dir_all(parent)?;
            }
            let meta = fs::metadata(&abs)?;
            let src_mode = crate::platform::fs::permissions::mode(&abs);
            let src_mtime = meta
                .modified()
                .ok()
                .map(zccache::core::mtime::FileTime::from_system_time);
            fs::copy(&abs, &target)?;
            crate::platform::fs::permissions::restore_mode(
                &target,
                src_mode.map(|bits| (bits & 0o777) | 0o200),
            )?;
            if let Some(mtime) = src_mtime {
                zccache::core::mtime::stamp_mtime(&target, mtime)?;
            }
        }
    }
    Ok(false)
}

fn set_tree_readonly(root: &Path, readonly: bool) -> io::Result<()> {
    let mut dirs = Vec::new();
    for entry in kernal_api::fs::DirectoryWalk::new(root.to_path_buf()).walk() {
        let entry = entry.map_err(io::Error::other)?;
        let is_dir = entry.is_directory();
        let is_file = entry.is_file();
        let path = entry.into_path();
        if is_dir {
            dirs.push(path);
        } else if is_file {
            let mut perms = fs::metadata(&path)?.permissions();
            perms.set_readonly(readonly);
            fs::set_permissions(&path, perms)?;
        }
    }
    // When setting read-only, lock directories deepest-first; when unlocking,
    // unlock shallowest-first so child entries are accessible.
    if readonly {
        dirs.sort_by_key(|d| std::cmp::Reverse(d.components().count()));
    } else {
        dirs.sort_by_key(|d| d.components().count());
    }
    for dir in dirs {
        if let Ok(meta) = fs::metadata(&dir) {
            let mut perms = meta.permissions();
            perms.set_readonly(readonly);
            let _ = fs::set_permissions(&dir, perms);
        }
    }
    Ok(())
}

async fn remove_tree(path: &Path, backend: SnapshotBackend) -> io::Result<()> {
    if backend == SnapshotBackend::Btrfs && try_btrfs_delete(path).await {
        return Ok(());
    }
    let _ = set_tree_readonly(path, false);
    if path.is_dir() {
        soldr_cache::cache_lib::artifact_lease::remove_dir_all_exclusive(path)
    } else if path.exists() {
        fs::remove_file(path)
    } else {
        Ok(())
    }
}

async fn materialize_immutable_base(
    src: &Path,
    bases_dir: &Path,
    key_id: &str,
    requested: SnapshotBackend,
) -> io::Result<(
    PathBuf,
    SnapshotBackend,
    BTreeMap<String, ManifestEntry>,
    u64,
)> {
    let manifest = scan_tree_manifest(src)?;
    let total_bytes: u64 = manifest.values().map(|e| e.size).sum();
    let dest = bases_dir.join(key_id);

    let use_btrfs = matches!(requested, SnapshotBackend::Auto | SnapshotBackend::Btrfs)
        && !src.join(DELTA_LAYER_MARKER).exists();
    if use_btrfs && !dest.is_dir() {
        fs::create_dir_all(bases_dir)?;
        if try_btrfs_snapshot(src, &dest, true).await {
            return Ok((dest, SnapshotBackend::Btrfs, manifest, total_bytes));
        }
    }
    if requested == SnapshotBackend::Btrfs {
        return Err(io::Error::other(
            "btrfs backend explicitly requested, but btrfs subvolume snapshot failed",
        ));
    }

    let prefer_reflink = matches!(requested, SnapshotBackend::Auto | SnapshotBackend::Reflink);
    let mut used_reflink = false;
    let (published_dir, _outcome) =
        crate::cache_lib::reflink_tree::publish_immutable_dir(bases_dir, key_id, |staging| {
            let reflinked = copy_tree_with_mode(src, staging, prefer_reflink, true)?;
            if requested == SnapshotBackend::Reflink && !reflinked && !manifest.is_empty() {
                return Err(io::Error::other(
                    "reflink backend explicitly requested, but volume does not support reflinks",
                ));
            }
            used_reflink = reflinked;
            Ok(())
        })?;

    // Sealed base files stay writable 0644/0755 (never 0444) so copy-fallback
    // checkouts never inherit read-only bits while relying on immutable atomic
    // directory publication (#4707/#4708).
    let actual = if used_reflink && prefer_reflink {
        SnapshotBackend::Reflink
    } else {
        SnapshotBackend::Copy
    };
    Ok((published_dir, actual, manifest, total_bytes))
}

async fn materialize_writable_delta(
    base_dir: &Path,
    dest_dir: &Path,
    base_backend: SnapshotBackend,
    requested: SnapshotBackend,
) -> io::Result<SnapshotBackend> {
    if base_backend == SnapshotBackend::Btrfs
        && matches!(requested, SnapshotBackend::Auto | SnapshotBackend::Btrfs)
        && try_btrfs_snapshot(base_dir, dest_dir, false).await
    {
        return Ok(SnapshotBackend::Btrfs);
    }
    let prefer_reflink = matches!(requested, SnapshotBackend::Auto | SnapshotBackend::Reflink);
    let used_reflink = copy_tree_with_mode(base_dir, dest_dir, prefer_reflink, true)?;
    Ok(if used_reflink && prefer_reflink {
        SnapshotBackend::Reflink
    } else {
        SnapshotBackend::Copy
    })
}

#[cfg(test)]
#[path = "attest_snapshot_tests.rs"]
mod tests;
