//! Attestation snapshot base layers and `delta-layer-1` management (soldr#4498, soldr#5835).
//!
//! Freezes passing gate `target/` trees into immutable, content-addressed base
//! snapshots keyed by `(repo, tree_hash, toolchain_hash, target_triple,
//! feature_set, lockfile_hash, dylint_driver_abi, codegen_env)`.
//!
//! CI jobs and descendant commits check out the nearest attested ancestor base
//! snapshot as a writable `delta-layer-1` (depth 1, never stacked). Exclusive
//! per-job bytes are measured against the base manifest, and snapshots are
//! garbage-collected by branch supersession and LRU.

use std::collections::BTreeMap;
use std::fs;
use std::io;
use std::path::{Path, PathBuf};
use std::time::{SystemTime, UNIX_EPOCH};

use rusqlite::{params, OptionalExtension};

#[path = "attest_snapshot_cli.rs"]
mod cli;
#[path = "attest_snapshot_io.rs"]
mod snap_io;
#[path = "attest_snapshot_types.rs"]
mod types;

pub use cli::maybe_freeze_worker_target;
pub use cli::{run_cli, SnapshotArgs, SnapshotCommand};
pub use types::{
    DeltaLayerMarker, DeltaStatus, FlatDeltaDepth, GcReport, InvalidSnapshotKeyId,
    InvalidStoredBackend, ManifestEntry, MatchKind, RealizedSnapshotBackend,
    RequestedSnapshotBackend, ResolvedSnapshot, Sha256Hex, SnapshotKey, SnapshotKeyId,
    SnapshotRecord, DEFAULT_MAX_DELTA_BYTES, DELTA_LAYER_MARKER, SNAPSHOT_STORE_ENV,
};

use snap_io::{
    classify_tree_root, delete_victim_tree, materialize_immutable_base, materialize_writable_delta,
    remove_tree_classified, scan_tree_manifest, write_json_atomic,
};
use types::TreeDeletedProof;

const ATTEST_SNAPSHOT_SCHEMA_VERSION: i32 = 1;
const WAL_AUTOCHECKPOINT_PAGES: i64 = 2000;
const WAL_JOURNAL_SIZE_LIMIT_BYTES: i64 = 16 * 1024 * 1024;

/// Resolve SQLite `PRAGMA synchronous` from [`DurabilityMode`] so strict
/// durability is never silently downgraded to `OFF` (Adv-6.2).
pub(crate) fn synchronous_pragma_for(
    mode: crate::platform::durability::DurabilityMode,
) -> &'static str {
    match mode {
        crate::platform::durability::DurabilityMode::Strict => "NORMAL",
        crate::platform::durability::DurabilityMode::AsyncOnExit
        | crate::platform::durability::DurabilityMode::None => "OFF",
    }
}

fn open_store_db(db_path: &Path) -> io::Result<crate::cache_lib::sqlite_open::WalReadWriteConn> {
    let sync_mode = synchronous_pragma_for(crate::platform::durability::DurabilityMode::current());
    // soldr#4704 + #4695 + #5081 + #5084 + #5835: retried WAL open with
    // corruption recovery, bounded WAL autocheckpoint + journal_size_limit +
    // NO_CKPT_ON_CLOSE, durability-aware synchronous pragma, and user_version
    // fast path to skip per-open DDL.
    crate::cache_lib::sqlite_open::open_with_setup_or_recover(
        db_path,
        crate::cache_lib::sqlite_open::DEFAULT_BUSY_TIMEOUT,
        |conn| {
            conn.execute_batch(&format!(
                "PRAGMA synchronous={sync_mode}; \
                 PRAGMA wal_autocheckpoint={WAL_AUTOCHECKPOINT_PAGES}; \
                 PRAGMA journal_size_limit={WAL_JOURNAL_SIZE_LIMIT_BYTES};"
            ))?;
            conn.set_db_config(
                rusqlite::config::DbConfig::SQLITE_DBCONFIG_NO_CKPT_ON_CLOSE,
                true,
            )?;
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
    .map_err(crate::cache_lib::sqlite_open::into_io_error)
}

/// Content-addressed store of immutable attestation base snapshots.
///
/// Holds a single persistent, watchdog-bounded WAL connection instead of
/// reopening SQLite on every method call (Adv-6.4, ST-16). The mutex guard is
/// never held across `.await` points.
pub struct SnapshotStore {
    root: PathBuf,
    conn: crate::platform::sync::Mutex<crate::cache_lib::sqlite_open::WalReadWriteConn>,
}

impl SnapshotStore {
    pub fn open(root: impl Into<PathBuf>) -> io::Result<Self> {
        let root = root.into();
        fs::create_dir_all(root.join("bases"))?;
        fs::create_dir_all(root.join("manifests"))?;
        let conn = open_store_db(&root.join("snapshots.sqlite3"))?;
        Ok(Self {
            root,
            conn: crate::platform::sync::Mutex::new(conn),
        })
    }

    fn with_conn<T>(
        &self,
        op: impl FnOnce(&crate::cache_lib::sqlite_open::WalReadWriteConn) -> io::Result<T>,
    ) -> io::Result<T> {
        let conn = self.conn.lock();
        op(&conn)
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
        backend: RequestedSnapshotBackend,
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
            compat_key,
            repo: key.normalized_repo(),
            branch: branch.to_owned(),
            tree_hash: key.tree_hash.clone(),
            toolchain_hash: key.toolchain_hash,
            target_triple: key.target_triple.clone(),
            lockfile_hash: key.lockfile_hash,
            created_unix_ms: now,
            last_used_unix_ms: now,
            total_bytes,
            file_count,
            backend: chosen_backend,
            path: base_dir,
            superseded_by: None,
        };

        let path_str = record.path.to_string_lossy().into_owned();
        let compat_hex = compat_key.to_hex();
        let toolchain_hex = record.toolchain_hash.to_hex();
        let lockfile_hex = record.lockfile_hash.to_hex();
        self.with_conn(|conn| {
            crate::cache_lib::sqlite_open::retry_write_txn(
                conn,
                crate::cache_lib::sqlite_open::DEFAULT_BUSY_TIMEOUT,
                |tx| {
                    // Mark earlier snapshots on the same (repo, branch, compat_key) as superseded.
                    tx.execute(
                        "UPDATE snapshots SET superseded_by = ?1
                         WHERE repo = ?2 AND branch = ?3 AND compat_key = ?4
                           AND key_id != ?1 AND superseded_by IS NULL",
                        params![key_id.as_str(), record.repo, record.branch, compat_hex],
                    )?;
                    tx.execute(
                        "INSERT OR REPLACE INTO snapshots (
                            key_id, compat_key, repo, branch, tree_hash, toolchain_hash,
                            target_triple, lockfile_hash, created_unix_ms, last_used_unix_ms,
                            total_bytes, file_count, backend, path, superseded_by
                        ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12, ?13, ?14, NULL)",
                        params![
                            record.key_id.as_str(),
                            compat_hex,
                            record.repo,
                            record.branch,
                            record.tree_hash,
                            toolchain_hex,
                            record.target_triple.as_str(),
                            lockfile_hex,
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
            .map_err(crate::cache_lib::sqlite_open::into_io_error)
        })?;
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
        let compat_hex = key.compat_key()?.to_hex();
        let now = now_ms.unwrap_or_else(current_unix_ms);
        self.with_conn(|conn| {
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
                        params![compat_hex, tree],
                        row_to_record,
                    )
                    .optional()
                    .map_err(crate::cache_lib::sqlite_open::into_io_error)?;
                if let Some(mut record) = found {
                    if !record.path.is_dir() {
                        continue;
                    }
                    touch_lru_in(conn, &record.key_id, now)?;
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
        })
    }

    /// Materialize a writable `delta-layer-1` working target directory directly
    /// from an immutable base snapshot. Never stacks deltas.
    pub async fn checkout_delta_layer_1(
        &self,
        key_id: &SnapshotKeyId,
        dest_target_dir: &Path,
        max_delta_bytes: u64,
        backend: RequestedSnapshotBackend,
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
        if fs::symlink_metadata(dest_target_dir).is_ok() {
            let existing_kind = classify_tree_root(dest_target_dir, None).await;
            remove_tree_classified(dest_target_dir, existing_kind).await?;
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
            depth: FlatDeltaDepth,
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
    ///
    /// A SQLite row is NEVER deleted unless on-disk tree removal succeeds and
    /// mints a [`TreeDeletedProof`], preventing orphan Btrfs subvolumes and
    /// partial-GC ghost rows (ST-08, ADV1-10).
    pub async fn gc(&self, max_snapshots: usize, max_bytes: u64) -> io::Result<GcReport> {
        let mut all = self.list(None)?;
        let mut candidate_victims: Vec<(SnapshotRecord, bool)> = Vec::new();

        // Pass 1: evict all snapshots superseded by a newer attestation on the same branch.
        let mut active = Vec::new();
        for record in all.drain(..) {
            if record.superseded_by.is_some() {
                candidate_victims.push((record, true));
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
            remaining_bytes = remaining_bytes.saturating_sub(victim.total_bytes);
            candidate_victims.push((victim, false));
            keep_start += 1;
        }

        // Evict victim trees asynchronously before locking SQLite so no mutex
        // guard crosses `.await`. Track only victims with verified deletion
        // proofs so failed removals keep their SQLite rows intact.
        let mut deleted_proofs: Vec<TreeDeletedProof> = Vec::new();
        let mut evicted_superseded = Vec::new();
        let mut evicted_lru = Vec::new();
        let mut reclaimed_bytes = 0u64;
        let mut first_error: Option<io::Error> = None;

        for (victim, is_superseded) in &candidate_victims {
            match delete_victim_tree(&victim.key_id, &victim.path, victim.backend).await {
                Ok(proof) => {
                    let manifest_path = self.manifest_path(&victim.key_id);
                    if manifest_path.exists() {
                        let _ = fs::remove_file(&manifest_path);
                    }
                    reclaimed_bytes = reclaimed_bytes.saturating_add(victim.total_bytes);
                    if *is_superseded {
                        evicted_superseded.push(victim.key_id.clone());
                    } else {
                        evicted_lru.push(victim.key_id.clone());
                    }
                    deleted_proofs.push(proof);
                }
                Err(err) => {
                    if first_error.is_none() {
                        first_error = Some(err);
                    }
                }
            }
        }

        if !deleted_proofs.is_empty() {
            self.with_conn(|conn| {
                delete_verified_records(conn, &deleted_proofs)?;
                let _ = crate::cache_lib::state_store::reclaim_state_db_pages_in(conn, &|| false);
                let _ =
                    crate::cache_lib::sqlite_open::idle_wal_checkpoint_passive_in(conn, &|| false);
                Ok(())
            })?;
        }

        if let Some(err) = first_error {
            return Err(err);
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
        self.with_conn(|conn| {
            let mut out = Vec::new();
            if let Some(repo) = repo_filter {
                let mut stmt = conn
                    .prepare(
                        "SELECT key_id, compat_key, repo, branch, tree_hash, toolchain_hash,
                                target_triple, lockfile_hash, created_unix_ms, last_used_unix_ms,
                                total_bytes, file_count, backend, path, superseded_by
                         FROM snapshots WHERE repo = ?1 ORDER BY last_used_unix_ms DESC",
                    )
                    .map_err(crate::cache_lib::sqlite_open::into_io_error)?;
                let rows = stmt
                    .query_map([repo.to_ascii_lowercase()], row_to_record)
                    .map_err(crate::cache_lib::sqlite_open::into_io_error)?;
                for row in rows {
                    out.push(row.map_err(crate::cache_lib::sqlite_open::into_io_error)?);
                }
            } else {
                let mut stmt = conn
                    .prepare(
                        "SELECT key_id, compat_key, repo, branch, tree_hash, toolchain_hash,
                                target_triple, lockfile_hash, created_unix_ms, last_used_unix_ms,
                                total_bytes, file_count, backend, path, superseded_by
                         FROM snapshots ORDER BY last_used_unix_ms DESC",
                    )
                    .map_err(crate::cache_lib::sqlite_open::into_io_error)?;
                let rows = stmt
                    .query_map([], row_to_record)
                    .map_err(crate::cache_lib::sqlite_open::into_io_error)?;
                for row in rows {
                    out.push(row.map_err(crate::cache_lib::sqlite_open::into_io_error)?);
                }
            }
            Ok(out)
        })
    }

    pub fn get_by_key(&self, key_id: &SnapshotKeyId) -> io::Result<Option<SnapshotRecord>> {
        self.with_conn(|conn| {
            conn.query_row(
                "SELECT key_id, compat_key, repo, branch, tree_hash, toolchain_hash,
                        target_triple, lockfile_hash, created_unix_ms, last_used_unix_ms,
                        total_bytes, file_count, backend, path, superseded_by
                 FROM snapshots WHERE key_id = ?1",
                [key_id.as_str()],
                row_to_record,
            )
            .optional()
            .map_err(crate::cache_lib::sqlite_open::into_io_error)
        })
    }

    fn touch_lru(&self, key_id: &SnapshotKeyId, now_ms: u64) -> io::Result<()> {
        self.with_conn(|conn| touch_lru_in(conn, key_id, now_ms))
    }

    fn manifest_path(&self, key_id: &SnapshotKeyId) -> PathBuf {
        self.root
            .join("manifests")
            .join(format!("{}.json", key_id.as_str()))
    }
}

fn delete_verified_records(
    conn: &crate::cache_lib::sqlite_open::WalReadWriteConn,
    proofs: &[TreeDeletedProof],
) -> io::Result<()> {
    crate::cache_lib::sqlite_open::retry_write_txn(
        conn,
        crate::cache_lib::sqlite_open::DEFAULT_BUSY_TIMEOUT,
        |tx| {
            for proof in proofs {
                tx.execute(
                    "DELETE FROM snapshots WHERE key_id = ?1",
                    [proof.key_id().as_str()],
                )?;
            }
            Ok(())
        },
    )
    .map_err(crate::cache_lib::sqlite_open::into_io_error)?;
    Ok(())
}

fn touch_lru_in(
    conn: &crate::cache_lib::sqlite_open::WalReadWriteConn,
    key_id: &SnapshotKeyId,
    now_ms: u64,
) -> io::Result<()> {
    crate::cache_lib::sqlite_open::retry_write_txn(
        conn,
        crate::cache_lib::sqlite_open::DEFAULT_BUSY_TIMEOUT,
        |tx| {
            tx.execute(
                "UPDATE snapshots SET last_used_unix_ms = ?1 WHERE key_id = ?2",
                params![i64::try_from(now_ms).unwrap_or(i64::MAX), key_id.as_str()],
            )?;
            Ok(())
        },
    )
    .map_err(crate::cache_lib::sqlite_open::into_io_error)?;
    Ok(())
}

fn sql_parse_err<E>(col: usize, err: E) -> rusqlite::Error
where
    E: std::error::Error + Send + Sync + 'static,
{
    rusqlite::Error::FromSqlConversionFailure(col, rusqlite::types::Type::Text, Box::new(err))
}

fn row_to_record(row: &rusqlite::Row<'_>) -> rusqlite::Result<SnapshotRecord> {
    let raw_key_id: String = row.get(0)?;
    let raw_compat_key: String = row.get(1)?;
    let raw_toolchain_hash: String = row.get(5)?;
    let raw_lockfile_hash: String = row.get(7)?;
    let backend_str: String = row.get(12)?;
    let path_str: String = row.get(13)?;
    let raw_superseded_by: Option<String> = row.get(14)?;

    let key_id = SnapshotKeyId::parse(&raw_key_id).map_err(|e| sql_parse_err(0, e))?;
    let compat_key = Sha256Hex::parse(&raw_compat_key).map_err(|e| sql_parse_err(1, e))?;
    let toolchain_hash = Sha256Hex::parse(&raw_toolchain_hash).map_err(|e| sql_parse_err(5, e))?;
    let lockfile_hash = Sha256Hex::parse(&raw_lockfile_hash).map_err(|e| sql_parse_err(7, e))?;
    let backend =
        RealizedSnapshotBackend::parse_stored(&backend_str).map_err(|e| sql_parse_err(12, e))?;
    let superseded_by = raw_superseded_by
        .map(|raw| SnapshotKeyId::parse(&raw).map_err(|e| sql_parse_err(14, e)))
        .transpose()?;

    Ok(SnapshotRecord {
        key_id,
        compat_key,
        repo: row.get(2)?,
        branch: row.get(3)?,
        tree_hash: row.get(4)?,
        toolchain_hash,
        target_triple: soldr_core::core::TargetSpec::from_stored(&row.get::<_, String>(6)?),
        lockfile_hash,
        created_unix_ms: row.get::<_, i64>(8)?.max(0) as u64,
        last_used_unix_ms: row.get::<_, i64>(9)?.max(0) as u64,
        total_bytes: row.get::<_, i64>(10)?.max(0) as u64,
        file_count: row.get::<_, i64>(11)?.max(0) as u64,
        backend,
        path: PathBuf::from(path_str),
        superseded_by,
    })
}

fn current_unix_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_millis() as u64
}

#[cfg(test)]
#[path = "attest_snapshot_tests.rs"]
mod tests;
