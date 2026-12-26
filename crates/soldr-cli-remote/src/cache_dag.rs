//! Attested Merkle-DAG ("blockchain") cache block format, chunk CAS,
//! Ed25519 attestation binding, branch-fork ancestry resolver, and SQLite
//! ref-counted GC (soldr#5031).
//!
//! Block identity is deterministic:
//! `block_id = BLAKE3("soldr-cache-block-v1\0" || canonical_json(BlockHeader))`.
//! Chunks are content-addressed compressed slices stored under
//! `<dag_root>/chunks/<prefix>/<blake3>`, deduplicated across forked branches.

use std::collections::{BTreeMap, BTreeSet, VecDeque};
use std::fs;
use std::io::{self, Write};
use std::path::{Path, PathBuf};
use std::time::{SystemTime, UNIX_EPOCH};

use kernal_api::crypto::ed25519;
use rusqlite::params;
use serde::{Deserialize, Serialize};

use crate::attestation_v2::{decode_hex_fixed, AttestationSigner};

pub const CACHE_BLOCK_SCHEMA: u32 = 1;
pub const CACHE_BLOCK_DOMAIN: &[u8] = b"soldr-cache-block-v1\0";
pub const CACHE_BLOCK_ATTEST_DOMAIN: &[u8] = b"soldr-cache-block-attest-v1\0";
pub const DEFAULT_CHUNK_SIZE: usize = 4 * 1024 * 1024;

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum BuildDirLayout {
    Classic,
    NewLayout,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum TrustTier {
    Unverified = 0,
    DeveloperSigned = 1,
    FleetAttested = 2,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ChunkRef {
    pub index: u32,
    pub blake3: String,
    pub raw_blake3: String,
    pub raw_len: u64,
    pub wire_len: u64,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ChunkManifest {
    pub chunk_size: usize,
    pub chunks: Vec<ChunkRef>,
}

impl ChunkManifest {
    pub fn merkle_root(&self) -> String {
        let mut payload = Vec::with_capacity(64 + self.chunks.len() * 140);
        payload.extend_from_slice(b"soldr-chunk-merkle-v1\0");
        payload.extend_from_slice(&(self.chunk_size as u64).to_le_bytes());
        for chunk in &self.chunks {
            payload.extend_from_slice(&chunk.index.to_le_bytes());
            payload.extend_from_slice(chunk.blake3.as_bytes());
            payload.push(0);
            payload.extend_from_slice(chunk.raw_blake3.as_bytes());
            payload.push(0);
            payload.extend_from_slice(&chunk.raw_len.to_le_bytes());
            payload.extend_from_slice(&chunk.wire_len.to_le_bytes());
        }
        zccache::hash::hash_bytes(&payload).to_hex()
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct BlockHeader {
    pub schema_version: u32,
    pub parent_block_ids: Vec<String>,
    pub compat_key: String,
    pub repo: String,
    pub branch: String,
    pub git_commit: String,
    pub git_tree_id: String,
    pub toolchain_hash: String,
    pub target_triple: soldr_core::core::TargetSpec,
    pub profile: String,
    pub build_dir_layout: BuildDirLayout,
    pub lockfile_hash: String,
    pub feature_set: String,
    pub dylint_driver_abi: String,
    pub codegen_env: String,
    pub chunks_merkle_root: String,
    pub tree_manifest_blake3: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub cargo_global_cache_digest: Option<String>,
}

impl BlockHeader {
    pub fn compute_block_id(&self) -> Result<String, String> {
        let canonical = serde_json::to_string(self).map_err(|e| e.to_string())?;
        let mut msg = Vec::with_capacity(CACHE_BLOCK_DOMAIN.len() + canonical.len());
        msg.extend_from_slice(CACHE_BLOCK_DOMAIN);
        msg.extend_from_slice(canonical.as_bytes());
        Ok(zccache::hash::hash_bytes(&msg).to_hex())
    }

    pub fn soft_family_key(&self) -> String {
        format!(
            "{}:{}:{}",
            self.toolchain_hash, self.target_triple, self.profile
        )
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct BlockAttestationRef {
    pub block_id: String,
    pub attestation_v2_sha256: String,
    pub trust_tier: TrustTier,
    pub key_id: String,
    pub public_key_hex: String,
    pub signature_hex: String,
}

impl BlockAttestationRef {
    fn signing_bytes(block_id: &str, attestation_v2_sha256: &str) -> Vec<u8> {
        let mut msg = Vec::with_capacity(
            CACHE_BLOCK_ATTEST_DOMAIN.len() + block_id.len() + attestation_v2_sha256.len() + 2,
        );
        msg.extend_from_slice(CACHE_BLOCK_ATTEST_DOMAIN);
        msg.extend_from_slice(block_id.as_bytes());
        msg.push(0);
        msg.extend_from_slice(attestation_v2_sha256.as_bytes());
        msg
    }

    pub fn sign(
        signer: &AttestationSigner,
        block_id: &str,
        attestation_v2_sha256: &str,
        trust_tier: TrustTier,
    ) -> Self {
        let msg = Self::signing_bytes(block_id, attestation_v2_sha256);
        let sig = signer.sign_raw(&msg);
        Self {
            block_id: block_id.to_owned(),
            attestation_v2_sha256: attestation_v2_sha256.to_owned(),
            trust_tier,
            key_id: signer.key_id(),
            public_key_hex: signer.public_key_hex(),
            signature_hex: crate::core::hex_lower(&sig),
        }
    }

    pub fn verify_for_block(&self, expected_block_id: &str) -> Result<(), String> {
        if self.block_id != expected_block_id {
            return Err(format!(
                "attestation block_id {} does not match block {expected_block_id}",
                self.block_id
            ));
        }
        let pubkey = decode_hex_fixed::<32>(&self.public_key_hex)
            .ok_or_else(|| "invalid attestation public_key_hex".to_owned())?;
        let sig = decode_hex_fixed::<64>(&self.signature_hex)
            .ok_or_else(|| "invalid attestation signature_hex".to_owned())?;
        let msg = Self::signing_bytes(&self.block_id, &self.attestation_v2_sha256);
        ed25519::verify_strict(&pubkey, &msg, &sig)
            .map_err(|_| "Ed25519 block attestation signature verification failed".to_owned())
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CacheBlock {
    pub block_id: String,
    pub header: BlockHeader,
    pub manifest: ChunkManifest,
    pub attestations: Vec<BlockAttestationRef>,
}

impl CacheBlock {
    pub fn seal(mut header: BlockHeader, manifest: ChunkManifest) -> Result<Self, String> {
        header.schema_version = CACHE_BLOCK_SCHEMA;
        header.chunks_merkle_root = manifest.merkle_root();
        let block_id = header.compute_block_id()?;
        Ok(Self {
            block_id,
            header,
            manifest,
            attestations: Vec::new(),
        })
    }

    pub fn max_trust_tier(&self) -> TrustTier {
        self.attestations
            .iter()
            .filter(|a| a.verify_for_block(&self.block_id).is_ok())
            .map(|a| a.trust_tier)
            .max()
            .unwrap_or(TrustTier::Unverified)
    }

    pub fn verify(&self, chunk_store: Option<&ChunkStore>) -> Result<(), String> {
        if self.header.schema_version != CACHE_BLOCK_SCHEMA {
            return Err(format!(
                "unsupported cache block schema {}",
                self.header.schema_version
            ));
        }
        let expected_merkle = self.manifest.merkle_root();
        if self.header.chunks_merkle_root != expected_merkle {
            return Err("chunks_merkle_root mismatch".to_owned());
        }
        let expected_id = self.header.compute_block_id()?;
        if self.block_id != expected_id {
            return Err(format!(
                "block_id mismatch: stored {} != computed {expected_id}",
                self.block_id
            ));
        }
        for att in &self.attestations {
            att.verify_for_block(&self.block_id)?;
        }
        if let Some(store) = chunk_store {
            for chunk in &self.manifest.chunks {
                let bytes = store
                    .read_chunk(&chunk.blake3)
                    .map_err(|e| format!("missing chunk {}: {e}", chunk.blake3))?;
                let actual = zccache::hash::hash_bytes(&bytes).to_hex();
                if actual != chunk.blake3 {
                    return Err(format!(
                        "corrupt chunk {}: digest {actual} mismatch",
                        chunk.blake3
                    ));
                }
            }
        }
        Ok(())
    }
}

/// Content-addressed chunk store under `<root>/chunks/<prefix>/<blake3>`.
#[derive(Debug, Clone)]
pub struct ChunkStore {
    root: PathBuf,
}

impl ChunkStore {
    pub fn new(root: impl Into<PathBuf>) -> Self {
        Self { root: root.into() }
    }

    pub fn chunk_path(&self, blake3: &str) -> PathBuf {
        let prefix = blake3.get(..2).unwrap_or("00");
        self.root.join("chunks").join(prefix).join(blake3)
    }

    pub fn has_chunk(&self, blake3: &str) -> bool {
        self.chunk_path(blake3).is_file()
    }

    pub fn put_chunk(&self, data: &[u8]) -> io::Result<String> {
        let digest = zccache::hash::hash_bytes(data).to_hex();
        let dest = self.chunk_path(&digest);
        if dest.is_file() {
            return Ok(digest);
        }
        if let Some(parent) = dest.parent() {
            fs::create_dir_all(parent)?;
        }
        let mut tmp =
            kernal_api::fs::TemporaryFile::new_in(dest.parent().unwrap_or_else(|| Path::new(".")))?;
        tmp.write_all(data)?;
        let _ = tmp.persist(&dest);
        Ok(digest)
    }

    pub fn read_chunk(&self, blake3: &str) -> io::Result<Vec<u8>> {
        fs::read(self.chunk_path(blake3))
    }

    pub fn remove_chunk(&self, blake3: &str) -> io::Result<bool> {
        let path = self.chunk_path(blake3);
        match fs::remove_file(path) {
            Ok(()) => Ok(true),
            Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(false),
            Err(e) => Err(e),
        }
    }

    /// Slice `payload` into fixed-size chunks, store each in CAS, and return
    /// the deterministic [`ChunkManifest`].
    pub fn ingest_bytes(&self, payload: &[u8], chunk_size: usize) -> io::Result<ChunkManifest> {
        let chunk_size = chunk_size.max(1);
        let mut chunks = Vec::new();
        for (idx, slice) in payload.chunks(chunk_size).enumerate() {
            let raw_blake3 = zccache::hash::hash_bytes(slice).to_hex();
            let wire_blake3 = self.put_chunk(slice)?;
            chunks.push(ChunkRef {
                index: idx as u32,
                blake3: wire_blake3,
                raw_blake3,
                raw_len: slice.len() as u64,
                wire_len: slice.len() as u64,
            });
        }
        Ok(ChunkManifest { chunk_size, chunks })
    }

    /// Reassemble and verify every chunk of `manifest` into a contiguous byte vector.
    pub fn assemble_bytes(&self, manifest: &ChunkManifest) -> Result<Vec<u8>, String> {
        let mut out = Vec::new();
        for chunk in &manifest.chunks {
            let bytes = self
                .read_chunk(&chunk.blake3)
                .map_err(|e| format!("missing chunk {}: {e}", chunk.blake3))?;
            let actual = zccache::hash::hash_bytes(&bytes).to_hex();
            if actual != chunk.blake3 {
                return Err(format!("chunk {} failed BLAKE3 verification", chunk.blake3));
            }
            out.extend_from_slice(&bytes);
        }
        Ok(out)
    }
}

#[derive(Debug, Clone)]
pub struct ResolveQuery {
    pub repo: String,
    pub compat_key: String,
    pub soft_family_key: Option<String>,
    pub git_ancestors: Vec<String>,
    pub min_trust_tier: TrustTier,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ResolvedBlock {
    pub block: CacheBlock,
    pub distance: usize,
    pub exact_compat: bool,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct DagGcReport {
    pub blocks_removed: usize,
    pub chunks_removed: usize,
    pub chunks_retained: usize,
}

/// SQLite-backed Merkle-DAG block index + ref-counted chunk store.
pub struct DagStore {
    root: PathBuf,
    chunks: ChunkStore,
    conn: crate::cache_lib::sqlite_open::WalReadWriteConn,
}

impl DagStore {
    pub fn open(root: impl Into<PathBuf>) -> Result<Self, String> {
        const DAG_SCHEMA_VERSION: i32 = 1;
        let root = root.into();
        fs::create_dir_all(&root).map_err(|e| format!("create dag root: {e}"))?;
        let db_path = root.join("dag.sqlite3");
        let conn = crate::cache_lib::sqlite_open::open_with_setup_or_recover(
            &db_path,
            crate::cache_lib::sqlite_open::DEFAULT_BUSY_TIMEOUT,
            |conn| {
                conn.execute_batch("PRAGMA synchronous=NORMAL;")?;
                let uv: i32 = conn.query_row("PRAGMA user_version", [], |row| row.get(0))?;
                let mode: String = conn.query_row("PRAGMA journal_mode", [], |row| row.get(0))?;
                if uv == DAG_SCHEMA_VERSION && mode.eq_ignore_ascii_case("wal") {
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
                    "CREATE TABLE IF NOT EXISTS blocks (
                        block_id TEXT PRIMARY KEY,
                        repo TEXT NOT NULL,
                        branch TEXT NOT NULL,
                        git_commit TEXT NOT NULL,
                        git_tree_id TEXT NOT NULL,
                        compat_key TEXT NOT NULL,
                        soft_family TEXT NOT NULL,
                        trust_tier INTEGER NOT NULL,
                        created_ms INTEGER NOT NULL,
                        block_json TEXT NOT NULL
                    );
                    CREATE TABLE IF NOT EXISTS block_parents (
                        child_id TEXT NOT NULL,
                        parent_id TEXT NOT NULL,
                        PRIMARY KEY (child_id, parent_id)
                    );
                    CREATE TABLE IF NOT EXISTS block_chunks (
                        block_id TEXT NOT NULL,
                        chunk_blake3 TEXT NOT NULL,
                        PRIMARY KEY (block_id, chunk_blake3)
                    );",
                )?;
                conn.execute_batch(&format!("PRAGMA user_version = {DAG_SCHEMA_VERSION};"))?;
                Ok(())
            },
        )
        .map_err(|e| format!("open dag.sqlite3: {e}"))?;
        let chunks = ChunkStore::new(&root);
        Ok(Self { root, chunks, conn })
    }

    pub fn root(&self) -> &Path {
        &self.root
    }

    pub fn chunks(&self) -> &ChunkStore {
        &self.chunks
    }

    pub fn put_block(&self, block: &CacheBlock) -> Result<(), String> {
        block.verify(Some(&self.chunks))?;
        let json = serde_json::to_string(block).map_err(|e| e.to_string())?;
        let now_ms = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map_or(0, |d| d.as_millis() as i64);
        let tier = block.max_trust_tier() as i64;
        let soft_family = block.header.soft_family_key();
        crate::cache_lib::sqlite_open::retry_write_txn(
            &self.conn,
            crate::cache_lib::sqlite_open::DEFAULT_BUSY_TIMEOUT,
            |tx| {
                tx.execute(
                    "INSERT OR REPLACE INTO blocks
                     (block_id, repo, branch, git_commit, git_tree_id, compat_key, soft_family, trust_tier, created_ms, block_json)
                     VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10)",
                    params![
                        block.block_id,
                        block.header.repo,
                        block.header.branch,
                        block.header.git_commit,
                        block.header.git_tree_id,
                        block.header.compat_key,
                        soft_family,
                        tier,
                        now_ms,
                        json
                    ],
                )?;
                tx.execute(
                    "DELETE FROM block_parents WHERE child_id = ?1",
                    params![block.block_id],
                )?;
                for parent in &block.header.parent_block_ids {
                    tx.execute(
                        "INSERT OR IGNORE INTO block_parents (child_id, parent_id) VALUES (?1, ?2)",
                        params![block.block_id, parent],
                    )?;
                }
                tx.execute(
                    "DELETE FROM block_chunks WHERE block_id = ?1",
                    params![block.block_id],
                )?;
                for chunk in &block.manifest.chunks {
                    tx.execute(
                        "INSERT OR IGNORE INTO block_chunks (block_id, chunk_blake3) VALUES (?1, ?2)",
                        params![block.block_id, chunk.blake3],
                    )?;
                }
                Ok(())
            },
        )
        .map_err(|e| format!("put_block txn: {e}"))?;
        Ok(())
    }

    pub fn get_block(&self, block_id: &str) -> Result<Option<CacheBlock>, String> {
        let mut stmt = self
            .conn
            .prepare("SELECT block_json FROM blocks WHERE block_id = ?1")
            .map_err(|e| e.to_string())?;
        let mut rows = stmt.query(params![block_id]).map_err(|e| e.to_string())?;
        if let Some(row) = rows.next().map_err(|e| e.to_string())? {
            let json: String = row.get(0).map_err(|e| e.to_string())?;
            let block: CacheBlock = serde_json::from_str(&json).map_err(|e| e.to_string())?;
            Ok(Some(block))
        } else {
            Ok(None)
        }
    }

    /// Resolve the best matching block across forked branch DAG lineage:
    /// prefers exact `compat_key`, then shortest Git ancestor index, then
    /// shortest BFS DAG edge distance, then highest `TrustTier`.
    pub fn resolve_base(&self, query: &ResolveQuery) -> Result<Option<ResolvedBlock>, String> {
        let mut stmt = self
            .conn
            .prepare(
                "SELECT block_id, git_commit, compat_key, soft_family, trust_tier, block_json
                 FROM blocks WHERE repo = ?1",
            )
            .map_err(|e| e.to_string())?;
        let mut all_blocks: BTreeMap<String, CacheBlock> = BTreeMap::new();
        let mut rows = stmt.query(params![query.repo]).map_err(|e| e.to_string())?;
        while let Some(row) = rows.next().map_err(|e| e.to_string())? {
            let block_id: String = row.get(0).map_err(|e| e.to_string())?;
            let json: String = row.get(5).map_err(|e| e.to_string())?;
            if let Ok(block) = serde_json::from_str::<CacheBlock>(&json) {
                all_blocks.insert(block_id, block);
            }
        }

        let ancestor_rank: BTreeMap<&str, usize> = query
            .git_ancestors
            .iter()
            .enumerate()
            .map(|(idx, sha)| (sha.as_str(), idx))
            .collect();

        // BFS from any block matching a known git ancestor commit to score DAG distance.
        let mut dist: BTreeMap<String, usize> = BTreeMap::new();
        let mut queue: VecDeque<(String, usize)> = VecDeque::new();
        for (id, blk) in &all_blocks {
            if let Some(&rank) = ancestor_rank.get(blk.header.git_commit.as_str()) {
                dist.insert(id.clone(), rank);
                queue.push_back((id.clone(), rank));
            }
        }
        while let Some((id, d)) = queue.pop_front() {
            if let Some(blk) = all_blocks.get(&id) {
                for parent in &blk.header.parent_block_ids {
                    let next_d = d.saturating_add(1);
                    if dist.get(parent).is_none_or(|&prev| next_d < prev) {
                        dist.insert(parent.clone(), next_d);
                        queue.push_back((parent.clone(), next_d));
                    }
                }
            }
        }

        let mut best: Option<ResolvedBlock> = None;
        for (id, block) in all_blocks {
            let Some(&distance) = dist.get(&id) else {
                continue;
            };
            if block.max_trust_tier() < query.min_trust_tier {
                continue;
            }
            let exact_compat = block.header.compat_key == query.compat_key;
            let soft_match = query
                .soft_family_key
                .as_deref()
                .is_some_and(|sf| block.header.soft_family_key() == sf);
            if !exact_compat && !soft_match {
                continue;
            }
            let replace = match &best {
                None => true,
                Some(prev) => {
                    (
                        exact_compat,
                        std::cmp::Reverse(distance),
                        block.max_trust_tier(),
                    ) > (
                        prev.exact_compat,
                        std::cmp::Reverse(prev.distance),
                        prev.block.max_trust_tier(),
                    )
                }
            };
            if replace {
                best = Some(ResolvedBlock {
                    block,
                    distance,
                    exact_compat,
                });
            }
        }
        Ok(best)
    }

    /// Delete a block and sweep any unreferenced chunks while preserving
    /// chunks still referenced by other blocks (ref-counted GC).
    pub fn delete_block_and_gc(&self, block_id: &str) -> Result<DagGcReport, String> {
        let (candidate_chunks, removed_blocks, live) =
            crate::cache_lib::sqlite_open::retry_write_txn(
                &self.conn,
                crate::cache_lib::sqlite_open::DEFAULT_BUSY_TIMEOUT,
                |tx| {
                    let candidate_chunks: Vec<String> = {
                        let mut stmt = tx
                            .prepare("SELECT chunk_blake3 FROM block_chunks WHERE block_id = ?1")?;
                        let rows = stmt.query_map(params![block_id], |row| row.get(0))?;
                        rows.filter_map(Result::ok).collect()
                    };
                    let removed_blocks =
                        tx.execute("DELETE FROM blocks WHERE block_id = ?1", params![block_id])?;
                    tx.execute(
                        "DELETE FROM block_parents WHERE child_id = ?1 OR parent_id = ?1",
                        params![block_id],
                    )?;
                    tx.execute(
                        "DELETE FROM block_chunks WHERE block_id = ?1",
                        params![block_id],
                    )?;
                    let live: BTreeSet<String> = {
                        let mut stmt =
                            tx.prepare("SELECT DISTINCT chunk_blake3 FROM block_chunks")?;
                        let rows = stmt.query_map([], |row| row.get(0))?;
                        rows.filter_map(Result::ok).collect()
                    };
                    Ok((candidate_chunks, removed_blocks, live))
                },
            )
            .map_err(|e| e.to_string())?;

        let mut chunks_removed = 0usize;
        let mut chunks_retained = 0usize;
        for chunk in candidate_chunks {
            if live.contains(&chunk) {
                chunks_retained += 1;
            } else if self.chunks.remove_chunk(&chunk).unwrap_or(false) {
                chunks_removed += 1;
            }
        }
        if removed_blocks > 0 {
            let _ = crate::cache_lib::state_store::reclaim_state_db_pages_in(&self.conn, &|| false);
            let _ =
                crate::cache_lib::sqlite_open::idle_wal_checkpoint_passive_in(&self.conn, &|| {
                    false
                });
        }
        Ok(DagGcReport {
            blocks_removed: removed_blocks,
            chunks_removed,
            chunks_retained,
        })
    }
}

#[cfg(test)]
#[path = "cache_dag_tests.rs"]
mod tests;
