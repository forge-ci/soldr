//! Standalone Git-DAG compiler-cache snapshot ledger (`snapshots.sqlite3`,
//! soldr#4707).
//!
//! Isolated from the daemon's domain SQLite stores so CLI
//! capture/restore/list/gc commands never contend with daemon build
//! telemetry. Opened with `auto_vacuum=INCREMENTAL`,
//! `journal_mode=WAL`, `synchronous=OFF`, and `busy_timeout=5000`.

use std::collections::{BTreeMap, HashSet};
use std::fmt;
use std::io;
use std::path::{Component, Path, PathBuf};
use std::str::FromStr;

use rusqlite::{params, Connection, OptionalExtension};
use serde::{Deserialize, Deserializer, Serialize, Serializer};
use soldr_core::core::{Blake3Digest, Sha256Hex};
use thiserror::Error;

use crate::cache_lib::state_store_retention::{
    reclaim_state_db_pages_in, TableRetentionKind, TableRetentionSpec,
};
use crate::core::SoldrPaths;

/// Maximum byte length of a [`SnapshotKeyId`].
pub const MAX_SNAPSHOT_KEY_ID_LEN: usize = 128;

/// Validation error returned when parsing a [`SnapshotKeyId`].
#[derive(Debug, Clone, PartialEq, Eq, Error)]
#[error("invalid snapshot key id {raw:?}: must be a single safe path segment without `/`, `\\`, `..`, NUL, or whitespace")]
pub struct InvalidSnapshotKeyId {
    pub raw: String,
}

/// Validated snapshot base identifier guaranteed safe to join beneath
/// `<cache>/snapshots/bases/` (soldr#5753).
///
/// Rejects empty strings, whitespace, NUL, path separators (`/`, `\`), parent
/// traversal (`..`), leading `.`, drive prefixes, and overly long keys so
/// [`snapshot_base_dir`] can never escape `bases/`.
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize)]
#[serde(transparent)]
pub struct SnapshotKeyId(String);

impl SnapshotKeyId {
    /// Parse and validate a snapshot key identifier.
    pub fn parse(raw: &str) -> Result<Self, InvalidSnapshotKeyId> {
        let invalid = || InvalidSnapshotKeyId {
            raw: raw.to_owned(),
        };
        if raw.is_empty()
            || raw.len() > MAX_SNAPSHOT_KEY_ID_LEN
            || raw.starts_with('.')
            || raw.contains("..")
            || !raw
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'-' | b'_'))
        {
            return Err(invalid());
        }
        let mut components = Path::new(raw).components();
        match (components.next(), components.next()) {
            (Some(Component::Normal(segment)), None) if segment == raw => Ok(Self(raw.to_owned())),
            _ => Err(invalid()),
        }
    }

    /// Construct a [`SnapshotKeyId`] directly from a validated [`Sha256Hex`].
    #[must_use]
    pub fn from_sha256(digest: Sha256Hex) -> Self {
        Self(digest.to_hex())
    }

    #[must_use]
    pub fn as_str(&self) -> &str {
        &self.0
    }

    #[must_use]
    pub fn into_string(self) -> String {
        self.0
    }
}

impl From<Sha256Hex> for SnapshotKeyId {
    fn from(digest: Sha256Hex) -> Self {
        Self::from_sha256(digest)
    }
}

impl AsRef<str> for SnapshotKeyId {
    fn as_ref(&self) -> &str {
        self.as_str()
    }
}

impl AsRef<Path> for SnapshotKeyId {
    fn as_ref(&self) -> &Path {
        Path::new(self.as_str())
    }
}

impl fmt::Display for SnapshotKeyId {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0)
    }
}

impl FromStr for SnapshotKeyId {
    type Err = InvalidSnapshotKeyId;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        Self::parse(s)
    }
}

impl PartialEq<&str> for SnapshotKeyId {
    fn eq(&self, other: &&str) -> bool {
        self.0 == *other
    }
}

impl PartialEq<str> for SnapshotKeyId {
    fn eq(&self, other: &str) -> bool {
        self.0 == other
    }
}

impl PartialEq<String> for SnapshotKeyId {
    fn eq(&self, other: &String) -> bool {
        &self.0 == other
    }
}

impl<'de> Deserialize<'de> for SnapshotKeyId {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        let raw = String::deserialize(deserializer)?;
        Self::parse(&raw).map_err(serde::de::Error::custom)
    }
}

mod opt_sha256_or_empty {
    use super::*;

    pub fn serialize<S: Serializer>(
        value: &Option<Sha256Hex>,
        serializer: S,
    ) -> Result<S::Ok, S::Error> {
        match value {
            Some(digest) => serializer.serialize_str(&digest.to_hex()),
            None => serializer.serialize_str(""),
        }
    }

    pub fn deserialize<'de, D: Deserializer<'de>>(
        deserializer: D,
    ) -> Result<Option<Sha256Hex>, D::Error> {
        let raw = Option::<String>::deserialize(deserializer)?;
        match raw.as_deref() {
            None | Some("") => Ok(None),
            Some(hex) => Sha256Hex::parse(hex)
                .map(Some)
                .map_err(serde::de::Error::custom),
        }
    }
}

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
///
/// Accepting [`SnapshotKeyId`] guarantees at compile time that arbitrary raw
/// strings or traversal sequences cannot be joined beneath `bases/`.
pub fn snapshot_base_dir(paths: &SoldrPaths, key_id: &SnapshotKeyId) -> PathBuf {
    snapshot_bases_dir(paths).join(key_id.as_str())
}

/// Portable metadata written as `snapshot-manifest.json` inside sealed bases
/// and as Entry 1 of portable PAX `.tar.zst` snapshot archives.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SnapshotManifest {
    pub schema_version: u32,
    pub key_id: SnapshotKeyId,
    pub compat_key: Sha256Hex,
    pub repo: String,
    pub branch: String,
    pub commit_sha: String,
    pub parent_shas: Vec<String>,
    pub tree_hash: String,
    pub toolchain_hash: Sha256Hex,
    pub target_triple: soldr_core::core::TargetSpec,
    #[serde(default, with = "opt_sha256_or_empty")]
    pub lockfile_hash: Option<Sha256Hex>,
    pub zccache_compat: Blake3Digest,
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
    pub compat_key: &'a Sha256Hex,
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

/// Unforgeable proof that a snapshot base directory (or Btrfs subvolume) is
/// confirmed absent on disk, authorizing deletion of its SQLite ledger row
/// (soldr#5828, ADV1-12, ST-08).
///
/// Private fields prevent callers from constructing a proof without either
/// verifying absence or successfully deleting the on-disk tree.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TreeDeletedProof {
    key_id: SnapshotKeyId,
}

impl TreeDeletedProof {
    #[must_use]
    pub fn key_id(&self) -> &SnapshotKeyId {
        &self.key_id
    }

    /// Construct a proof only after confirming `base` does not exist on disk.
    pub fn verify_absent(key_id: SnapshotKeyId, base: &Path) -> io::Result<Self> {
        match std::fs::symlink_metadata(base) {
            Err(err) if err.kind() == io::ErrorKind::NotFound => Ok(Self { key_id }),
            Err(err) => Err(err),
            Ok(_) => Err(io::Error::other(format!(
                "cannot construct TreeDeletedProof: path still exists at {}",
                base.display()
            ))),
        }
    }

    /// Remove `base` via `remove_tree` and return a [`TreeDeletedProof`] ONLY
    /// if removal succeeded and `base` is genuinely absent on disk.
    pub fn remove_and_prove<F>(
        key_id: SnapshotKeyId,
        base: &Path,
        mut remove_tree: F,
    ) -> io::Result<Self>
    where
        F: FnMut(&Path) -> io::Result<()>,
    {
        match std::fs::symlink_metadata(base) {
            Err(err) if err.kind() == io::ErrorKind::NotFound => return Ok(Self { key_id }),
            Err(err) => return Err(err),
            Ok(_) => {}
        }
        match remove_tree(base) {
            Ok(()) => {}
            Err(err) if err.kind() == io::ErrorKind::NotFound => {}
            Err(err) => return Err(err),
        }
        Self::verify_absent(key_id, base)
    }
}

/// Summary returned by [`SnapshotLedger::gc`].
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize)]
pub struct SnapshotGcReport {
    pub scanned: usize,
    pub removed_count: usize,
    pub removed_bytes: u64,
    pub kept_count: usize,
    pub kept_bytes: u64,
    pub removed_keys: Vec<SnapshotKeyId>,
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
        let compat_key = m.compat_key.to_hex();
        let toolchain_hash = m.toolchain_hash.to_hex();
        let lockfile_hash = m
            .lockfile_hash
            .as_ref()
            .map(Sha256Hex::to_hex)
            .unwrap_or_default();
        let zccache_compat = m.zccache_compat.to_hex();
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
                        m.key_id.as_str(),
                        m.repo,
                        m.branch,
                        m.commit_sha,
                        parent_shas_json,
                        m.tree_hash,
                        compat_key,
                        toolchain_hash,
                        m.target_triple.as_str(),
                        lockfile_hash,
                        zccache_compat,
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
    pub fn touch(&self, key_id: &SnapshotKeyId, now_unix_ms: u64) -> io::Result<()> {
        crate::cache_lib::sqlite_open::retry_write_txn(
            &self.conn,
            crate::cache_lib::sqlite_open::DEFAULT_BUSY_TIMEOUT,
            |tx| {
                tx.execute(
                    "UPDATE snapshots SET last_used_unix_ms = MAX(last_used_unix_ms, ?2) WHERE key_id = ?1",
                    params![key_id.as_str(), now_unix_ms as i64],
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
        let compat_key_hex = query.compat_key.to_hex();
        // 1. ExactHead by commit SHA or identical tree hash.
        if let Some(commit) = query.head_commit.filter(|s| !s.is_empty()) {
            if let Some(record) =
                self.find_by_commit(bases_dir, query.repo, &compat_key_hex, commit)?
            {
                return Ok(Some(ResolvedSnapshot {
                    record,
                    match_kind: SnapshotMatchKind::ExactHead,
                    ancestor_distance: Some(0),
                }));
            }
        }
        if let Some(tree) = query.head_tree.filter(|s| !s.is_empty()) {
            if let Some(record) = self.find_by_tree(bases_dir, query.repo, &compat_key_hex, tree)? {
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
                self.find_by_commit(bases_dir, query.repo, &compat_key_hex, ancestor)?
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
                self.find_by_branch(bases_dir, query.repo, &compat_key_hex, branch)?
            {
                return Ok(Some(ResolvedSnapshot {
                    record,
                    match_kind: SnapshotMatchKind::BranchFallback,
                    ancestor_distance: None,
                }));
            }
        }
        if let Some(record) = self.find_newest_for_repo(bases_dir, query.repo, &compat_key_hex)? {
            return Ok(Some(ResolvedSnapshot {
                record,
                match_kind: SnapshotMatchKind::BranchFallback,
                ancestor_distance: None,
            }));
        }
        Ok(None)
    }

    /// Delete ledger rows ONLY for snapshot keys accompanied by a
    /// [`TreeDeletedProof`] confirming on-disk absence (soldr#5828, ST-08).
    pub fn delete_rows_with_proofs(&self, proofs: &[TreeDeletedProof]) -> io::Result<()> {
        if proofs.is_empty() {
            return Ok(());
        }
        crate::cache_lib::sqlite_open::retry_write_txn(
            &self.conn,
            crate::cache_lib::sqlite_open::DEFAULT_BUSY_TIMEOUT,
            |tx| {
                for proof in proofs {
                    tx.execute(
                        "DELETE FROM snapshots WHERE key_id = ?1",
                        params![proof.key_id().as_str()],
                    )?;
                }
                Ok(())
            },
        )
        .map_err(io::Error::other)?;
        Ok(())
    }

    /// Garbage-collect superseded same-branch snapshots and enforce optional
    /// LRU byte/count limits, removing evicted bases from `bases_dir`.
    ///
    /// Never deletes a SQLite ledger row unless on-disk removal succeeds and
    /// produces a [`TreeDeletedProof`] (preventing orphan Btrfs subvolume
    /// leaks, soldr#5828).
    pub fn gc(&self, bases_dir: &Path, opts: SnapshotGcOptions) -> io::Result<SnapshotGcReport> {
        self.gc_with_remover(bases_dir, opts, |base| {
            if soldr_platform::fs::volume::is_btrfs_subvolume(base) {
                soldr_platform::fs::volume::delete_btrfs_subvolume_sync(base)
            } else {
                std::fs::remove_dir_all(base)
            }
        })
    }

    /// Injectable-remover implementation of [`Self::gc`].
    pub fn gc_with_remover<F>(
        &self,
        bases_dir: &Path,
        opts: SnapshotGcOptions,
        mut remover: F,
    ) -> io::Result<SnapshotGcReport>
    where
        F: FnMut(&Path) -> io::Result<()>,
    {
        let records = self.list(None)?;
        let scanned = records.len();
        let mut to_remove: HashSet<SnapshotKeyId> = HashSet::new();

        // Phase 1: Drop rows whose on-disk sealed base is already gone.
        for rec in &records {
            if !base_exists(bases_dir, &rec.manifest.key_id) {
                to_remove.insert(rec.manifest.key_id.clone());
            }
        }

        // Phase 2: Branch supersession — for each `(repo, branch, compat_key)`
        // with a non-empty branch, keep only the newest snapshot (`records` is
        // already ordered by `created_unix_ms DESC`).
        let mut newest_per_branch: BTreeMap<(String, String, Sha256Hex), SnapshotKeyId> =
            BTreeMap::new();
        for rec in &records {
            if to_remove.contains(&rec.manifest.key_id) || rec.manifest.branch.is_empty() {
                continue;
            }
            let key = (
                rec.manifest.repo.clone(),
                rec.manifest.branch.clone(),
                rec.manifest.compat_key,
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

        let mut deleted_proofs: Vec<TreeDeletedProof> = Vec::new();
        let mut removed_keys: Vec<SnapshotKeyId> = Vec::new();
        let mut removed_bytes: u64 = 0;
        let mut kept_count: usize = 0;
        let mut kept_bytes: u64 = 0;

        for rec in &records {
            if to_remove.contains(&rec.manifest.key_id) {
                if opts.dry_run {
                    removed_keys.push(rec.manifest.key_id.clone());
                    removed_bytes = removed_bytes.saturating_add(rec.base_bytes);
                } else {
                    let base = bases_dir.join(rec.manifest.key_id.as_str());
                    match TreeDeletedProof::remove_and_prove(
                        rec.manifest.key_id.clone(),
                        &base,
                        &mut remover,
                    ) {
                        Ok(proof) => {
                            removed_keys.push(rec.manifest.key_id.clone());
                            removed_bytes = removed_bytes.saturating_add(rec.base_bytes);
                            deleted_proofs.push(proof);
                        }
                        Err(error) => {
                            kernal_api::log::tracing::warn!(
                                key_id = %rec.manifest.key_id,
                                base = %base.display(),
                                %error,
                                "snapshot gc retained SQLite row because on-disk base removal failed"
                            );
                            kept_count += 1;
                            kept_bytes = kept_bytes.saturating_add(rec.base_bytes);
                        }
                    }
                }
            } else {
                kept_count += 1;
                kept_bytes = kept_bytes.saturating_add(rec.base_bytes);
            }
        }
        if !opts.dry_run && !deleted_proofs.is_empty() {
            self.delete_rows_with_proofs(&deleted_proofs)?;
        }

        if !opts.dry_run && !deleted_proofs.is_empty() {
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
    pub fn get(&self, key_id: &SnapshotKeyId) -> io::Result<Option<SnapshotRecord>> {
        self.conn
            .query_row(
                "SELECT key_id, repo, branch, commit_sha, parent_shas_json, tree_hash,
                        compat_key, toolchain_hash, target_triple, lockfile_hash,
                        zccache_compat, zccache_version, zccache_entries, zccache_outputs,
                        base_bytes, created_unix_ms, last_used_unix_ms
                 FROM snapshots WHERE key_id = ?1",
                params![key_id.as_str()],
                row_to_record,
            )
            .optional()
            .map_err(io::Error::other)
    }
}

fn base_exists(bases_dir: &Path, key_id: &SnapshotKeyId) -> bool {
    bases_dir
        .join(key_id.as_str())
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
    let raw_key_id: String = row.get(0)?;
    let key_id = SnapshotKeyId::parse(&raw_key_id).map_err(|err| {
        rusqlite::Error::FromSqlConversionFailure(0, rusqlite::types::Type::Text, Box::new(err))
    })?;
    let parent_shas_json: String = row.get(4)?;
    let parent_shas: Vec<String> = serde_json::from_str(&parent_shas_json).unwrap_or_default();
    let raw_compat_key: String = row.get(6)?;
    let compat_key = Sha256Hex::parse(&raw_compat_key).map_err(|err| {
        rusqlite::Error::FromSqlConversionFailure(6, rusqlite::types::Type::Text, Box::new(err))
    })?;
    let raw_toolchain_hash: String = row.get(7)?;
    let toolchain_hash = Sha256Hex::parse(&raw_toolchain_hash).map_err(|err| {
        rusqlite::Error::FromSqlConversionFailure(7, rusqlite::types::Type::Text, Box::new(err))
    })?;
    let raw_lockfile_hash: String = row.get(9)?;
    let lockfile_hash = if raw_lockfile_hash.is_empty() {
        None
    } else {
        Some(Sha256Hex::parse(&raw_lockfile_hash).map_err(|err| {
            rusqlite::Error::FromSqlConversionFailure(9, rusqlite::types::Type::Text, Box::new(err))
        })?)
    };
    let raw_zccache_compat: String = row.get(10)?;
    let zccache_compat = Blake3Digest::parse_hex(&raw_zccache_compat).map_err(|err| {
        rusqlite::Error::FromSqlConversionFailure(10, rusqlite::types::Type::Text, Box::new(err))
    })?;
    Ok(SnapshotRecord {
        manifest: SnapshotManifest {
            schema_version: SNAPSHOT_SCHEMA_VERSION,
            key_id,
            repo: row.get(1)?,
            branch: row.get(2)?,
            commit_sha: row.get(3)?,
            parent_shas,
            tree_hash: row.get(5)?,
            compat_key,
            toolchain_hash,
            target_triple: soldr_core::core::TargetSpec::from_stored(&row.get::<_, String>(8)?),
            lockfile_hash,
            zccache_compat,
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
#[path = "snapshot_store_tests.rs"]
mod tests;

#[cfg(test)]
mod gc_proof_tests {
    use super::*;

    fn seed_base_dir(bases_dir: &Path, key_id: &SnapshotKeyId) {
        let dir = bases_dir.join(key_id.as_str()).join("zccache");
        std::fs::create_dir_all(&dir).expect("mkdir base");
        std::fs::write(dir.join("snapshot.json"), b"{}").expect("write marker");
    }

    fn record(key_id: &str, branch: &str, bytes: u64, ts: u64) -> SnapshotRecord {
        SnapshotRecord {
            manifest: SnapshotManifest {
                schema_version: SNAPSHOT_SCHEMA_VERSION,
                key_id: SnapshotKeyId::parse(key_id).unwrap(),
                compat_key: Sha256Hex::from_bytes([0x11; 32]),
                repo: "https://github.com/forge-ci/soldr".into(),
                branch: branch.into(),
                commit_sha: format!("commit-{key_id}"),
                parent_shas: vec![],
                tree_hash: format!("tree-{key_id}"),
                toolchain_hash: Sha256Hex::from_bytes([0x22; 32]),
                target_triple: soldr_core::core::TargetTriple::X86_64_UNKNOWN_LINUX_GNU.into(),
                lockfile_hash: None,
                zccache_compat: Blake3Digest::from_bytes([0xAA; 32]),
                zccache_version: "0.1.0".into(),
                zccache_entries: 1,
                zccache_outputs: 1,
                created_unix_ms: ts,
            },
            base_bytes: bytes,
            last_used_unix_ms: ts,
        }
    }

    #[test]
    fn tree_deleted_proof_refuses_existing_dir_and_accepts_absent_dir() {
        let root = kernal_api::fs::TemporaryDirectory::new().unwrap();
        let existing = root.path().join("present");
        std::fs::create_dir_all(&existing).unwrap();
        let key = SnapshotKeyId::parse("k-present").unwrap();

        assert!(
            TreeDeletedProof::verify_absent(key.clone(), &existing).is_err(),
            "proof must NOT be constructible while directory still exists"
        );
        // A lying remover that returns Ok(()) without deleting the path must also be rejected!
        assert!(
            TreeDeletedProof::remove_and_prove(key.clone(), &existing, |_| Ok(())).is_err(),
            "proof must verify on-disk absence even if remover returned Ok(())"
        );

        let proof = TreeDeletedProof::remove_and_prove(key.clone(), &existing, |p| {
            std::fs::remove_dir_all(p)
        })
        .expect("real removal produces TreeDeletedProof");
        assert_eq!(proof.key_id(), &key);
        assert!(!existing.exists());
    }

    #[test]
    fn gc_retains_sqlite_row_when_on_disk_base_deletion_fails() {
        let root = kernal_api::fs::TemporaryDirectory::new().unwrap();
        let bases = root.path().join("bases");
        let ledger = SnapshotLedger::open(&root.path().join("snapshots.sqlite3")).unwrap();

        let stuck_ro = record("k-ro-subvol", "main", 500, 1000);
        let removable = record("k-plain-old", "main", 500, 2000);
        let newest = record("k-newest", "main", 500, 3000);
        for rec in [&stuck_ro, &removable, &newest] {
            seed_base_dir(&bases, &rec.manifest.key_id);
            ledger.upsert(rec).unwrap();
        }

        let report = ledger
            .gc_with_remover(
                &bases,
                SnapshotGcOptions {
                    max_bytes: None,
                    max_count: Some(1),
                    dry_run: false,
                },
                |path| {
                    if path.file_name().is_some_and(|n| n == "k-ro-subvol") {
                        Err(io::Error::from(io::ErrorKind::ReadOnlyFilesystem))
                    } else {
                        std::fs::remove_dir_all(path)
                    }
                },
            )
            .expect("gc finishes without losing failed victim row");

        // k-plain-old was genuinely deleted on disk -> row dropped.
        assert_eq!(report.removed_count, 1);
        assert_eq!(report.removed_keys, vec![removable.manifest.key_id.clone()]);
        assert!(!bases.join("k-plain-old").exists());
        assert!(ledger.get(&removable.manifest.key_id).unwrap().is_none());

        // k-ro-subvol failed on-disk removal -> SQLite row MUST be retained (no orphan leak!).
        assert_eq!(report.kept_count, 2);
        assert!(bases.join("k-ro-subvol").exists());
        assert!(
            ledger.get(&stuck_ro.manifest.key_id).unwrap().is_some(),
            "SQLite row must NOT be deleted when on-disk removal failed"
        );
        assert!(ledger.get(&newest.manifest.key_id).unwrap().is_some());
    }
}
