//! CLI commands for attested Merkle-DAG cache blocks, experimental P2P
//! Wormhole transfer, reflink-first materialization, and bidirectional Cargo
//! state auditing (soldr#5030, #5031, #5032, #5034, #5035).

use std::collections::BTreeMap;
use std::net::SocketAddr;
use std::path::{Path, PathBuf};

use serde::Serialize;
use soldr_cache::cache_lib::cargo_state_audit::{
    audit_forward, audit_reverse, materialize_block_tree,
};
use soldr_cli_remote::cache_dag::{
    BlockHeader, BuildDirLayout, CacheBlock, DagStore, ResolveQuery, TrustTier, CACHE_BLOCK_SCHEMA,
    DEFAULT_CHUNK_SIZE,
};
use soldr_cli_remote::cache_wormhole::{receive_once, serve_once};

use crate::cli_args::{
    CacheAuditArgs, CacheDagArgs, CacheDagSubcommand, CacheMaterializeArgs, CachePeerArgs,
    CachePeerSubcommand,
};
use crate::core::{SoldrError, SoldrPaths};
use crate::JSON_SCHEMA_VERSION;

fn default_dag_store_root() -> Result<PathBuf, SoldrError> {
    let paths = SoldrPaths::new()?;
    Ok(paths.cache.join("dag-store"))
}

fn parse_trust_tier(raw: &str) -> Result<TrustTier, SoldrError> {
    match raw.to_ascii_lowercase().as_str() {
        "fleet_attested" | "fleet-attested" | "fleet" => Ok(TrustTier::FleetAttested),
        "developer_signed" | "developer-signed" | "developer" => Ok(TrustTier::DeveloperSigned),
        "unverified" | "local" | "local_only" => Ok(TrustTier::Unverified),
        other => Err(SoldrError::Other(format!(
            "unknown trust tier `{other}`; expected fleet_attested, developer_signed, or unverified"
        ))),
    }
}

fn parse_build_dir_layout(raw: &str) -> Result<BuildDirLayout, SoldrError> {
    match raw.to_ascii_lowercase().as_str() {
        "new" | "new_layout" | "new-layout" => Ok(BuildDirLayout::NewLayout),
        "classic" | "legacy" => Ok(BuildDirLayout::Classic),
        other => Err(SoldrError::Other(format!(
            "unknown build-dir layout `{other}`; expected new or classic"
        ))),
    }
}

#[derive(Serialize)]
struct DagSealOutput {
    schema_version: u32,
    command: &'static str,
    block_id: String,
    merkle_root: String,
    chunk_count: usize,
    total_bytes: u64,
    store_root: String,
}

#[derive(Serialize)]
struct DagVerifyOutput {
    schema_version: u32,
    command: &'static str,
    block_id: String,
    verified: bool,
    max_trust_tier: TrustTier,
}

#[derive(Serialize)]
struct DagResolveOutput {
    schema_version: u32,
    command: &'static str,
    found: bool,
    block_id: Option<String>,
    distance: Option<usize>,
    exact_compat: Option<bool>,
}

fn run_dag_seal(
    store: &DagStore,
    store_root: &Path,
    payload: &Path,
    mut header: BlockHeader,
    json: bool,
) -> Result<(), SoldrError> {
    let bytes = std::fs::read(payload)
        .map_err(|e| SoldrError::Other(format!("read payload {}: {e}", payload.display())))?;
    let manifest = store
        .chunks()
        .ingest_bytes(&bytes, DEFAULT_CHUNK_SIZE)
        .map_err(|e| SoldrError::Other(format!("ingest chunks: {e}")))?;
    header.tree_manifest_blake3 = zccache::hash::hash_bytes(&bytes).to_hex();
    let block = CacheBlock::seal(header, manifest).map_err(SoldrError::Other)?;
    store.put_block(&block).map_err(SoldrError::Other)?;
    let total_bytes: u64 = block.manifest.chunks.iter().map(|c| c.raw_len).sum();
    let out = DagSealOutput {
        schema_version: JSON_SCHEMA_VERSION,
        command: "cache.dag.seal",
        block_id: block.block_id.clone(),
        merkle_root: block.header.chunks_merkle_root.clone(),
        chunk_count: block.manifest.chunks.len(),
        total_bytes,
        store_root: store_root.display().to_string(),
    };
    if json {
        super::print_json(&out)?;
    } else {
        println!(
            "sealed block {} ({} chunks, {} bytes)",
            out.block_id, out.chunk_count, out.total_bytes
        );
    }
    Ok(())
}

fn run_dag_resolve(store: &DagStore, query: ResolveQuery, json: bool) -> Result<(), SoldrError> {
    let resolved = store.resolve_base(&query).map_err(SoldrError::Other)?;
    let out = DagResolveOutput {
        schema_version: JSON_SCHEMA_VERSION,
        command: "cache.dag.resolve",
        found: resolved.is_some(),
        block_id: resolved.as_ref().map(|r| r.block.block_id.clone()),
        distance: resolved.as_ref().map(|r| r.distance),
        exact_compat: resolved.as_ref().map(|r| r.exact_compat),
    };
    if json {
        super::print_json(&out)?;
    } else if let Some(id) = &out.block_id {
        println!(
            "resolved block {id} (distance={}, exact_compat={})",
            out.distance.unwrap_or(0),
            out.exact_compat.unwrap_or(false)
        );
    } else {
        println!("no compatible block found");
    }
    Ok(())
}

fn run_dag_verify(
    store: &DagStore,
    block_id: &str,
    check_chunks: bool,
    json: bool,
) -> Result<(), SoldrError> {
    let block = store
        .get_block(block_id)
        .map_err(SoldrError::Other)?
        .ok_or_else(|| SoldrError::Other(format!("block not found: {block_id}")))?;
    block
        .verify(check_chunks.then_some(store.chunks()))
        .map_err(SoldrError::Other)?;
    let out = DagVerifyOutput {
        schema_version: JSON_SCHEMA_VERSION,
        command: "cache.dag.verify",
        block_id: block.block_id.clone(),
        verified: true,
        max_trust_tier: block.max_trust_tier(),
    };
    if json {
        super::print_json(&out)?;
    } else {
        println!("verified block {} ({:?})", out.block_id, out.max_trust_tier);
    }
    Ok(())
}

fn run_dag_inspect(store: &DagStore, block_id: &str, json: bool) -> Result<(), SoldrError> {
    let block = store
        .get_block(block_id)
        .map_err(SoldrError::Other)?
        .ok_or_else(|| SoldrError::Other(format!("block not found: {block_id}")))?;
    if json {
        super::print_json(&block)?;
    } else {
        let total_bytes: u64 = block.manifest.chunks.iter().map(|c| c.raw_len).sum();
        println!(
            "block {} repo={} commit={} chunks={} bytes={}",
            block.block_id,
            block.header.repo,
            block.header.git_commit,
            block.manifest.chunks.len(),
            total_bytes
        );
    }
    Ok(())
}

pub(crate) fn run_cache_dag_command(
    args: CacheDagArgs,
    parent_json: bool,
) -> Result<(), SoldrError> {
    let store_root = match args.store {
        Some(path) => path,
        None => default_dag_store_root()?,
    };
    let store = DagStore::open(&store_root).map_err(SoldrError::Other)?;
    match args.command {
        CacheDagSubcommand::Seal {
            payload,
            repo,
            branch,
            commit,
            tree_id,
            compat_key,
            toolchain_hash,
            target_triple,
            profile,
            layout,
            lockfile_hash,
            parent,
            json,
        } => {
            let header = BlockHeader {
                schema_version: CACHE_BLOCK_SCHEMA,
                parent_block_ids: parent,
                compat_key,
                repo,
                branch,
                git_commit: commit,
                git_tree_id: tree_id,
                toolchain_hash,
                target_triple: crate::core::TargetSpec::from_stored(&target_triple),
                profile,
                build_dir_layout: parse_build_dir_layout(&layout)?,
                lockfile_hash,
                feature_set: String::new(),
                dylint_driver_abi: String::new(),
                codegen_env: String::new(),
                chunks_merkle_root: String::new(),
                tree_manifest_blake3: String::new(),
                cargo_global_cache_digest: None,
            };
            run_dag_seal(&store, &store_root, &payload, header, json || parent_json)
        }
        CacheDagSubcommand::Verify {
            block_id,
            check_chunks,
            json,
        } => run_dag_verify(&store, &block_id, check_chunks, json || parent_json),
        CacheDagSubcommand::Inspect { block_id, json } => {
            run_dag_inspect(&store, &block_id, json || parent_json)
        }
        CacheDagSubcommand::Resolve {
            repo,
            compat_key,
            soft_family_key,
            ancestors,
            min_trust_tier,
            json,
        } => {
            let query = ResolveQuery {
                repo,
                compat_key,
                soft_family_key,
                git_ancestors: ancestors,
                min_trust_tier: parse_trust_tier(&min_trust_tier)?,
            };
            run_dag_resolve(&store, query, json || parent_json)
        }
        CacheDagSubcommand::Gc { block_id, json } => {
            let report = store
                .delete_block_and_gc(&block_id)
                .map_err(SoldrError::Other)?;
            if json || parent_json {
                super::print_json(&report)?;
            } else {
                println!(
                    "gc removed {} block(s), {} chunk(s), retained {} chunk(s)",
                    report.blocks_removed, report.chunks_removed, report.chunks_retained
                );
            }
            Ok(())
        }
    }
}

pub(crate) fn run_cache_materialize_command(
    args: CacheMaterializeArgs,
    parent_json: bool,
) -> Result<(), SoldrError> {
    let report = materialize_block_tree(&args.src, &args.dst)
        .map_err(|e| SoldrError::Other(format!("materialize block tree: {e}")))?;
    if args.json || parent_json {
        super::print_json(&report)?;
    } else {
        println!(
            "materialized {} files ({} reflinked, {} copied, {} fingerprint dir(s) last)",
            report.files_copied_or_reflinked,
            report.reflinked_files,
            report.copied_files,
            report.fingerprint_dirs_committed_last
        );
    }
    Ok(())
}

#[derive(Serialize)]
struct CombinedAuditOutput<F, R> {
    schema_version: u32,
    command: &'static str,
    forward: Option<F>,
    reverse: Option<R>,
}

fn load_string_map(path: &Path) -> Result<BTreeMap<String, String>, SoldrError> {
    let raw = std::fs::read_to_string(path)
        .map_err(|e| SoldrError::Other(format!("read {}: {e}", path.display())))?;
    serde_json::from_str(&raw)
        .map_err(|e| SoldrError::Other(format!("parse JSON map {}: {e}", path.display())))
}

pub(crate) fn run_cache_audit_command(
    args: CacheAuditArgs,
    parent_json: bool,
) -> Result<(), SoldrError> {
    let run_forward = args.forward || !args.reverse;
    let forward = if run_forward {
        let cargo_home = args.cargo_home.unwrap_or_else(|| {
            crate::binaries::build_cargo_home(None)
                .map(|(p, _)| p)
                .unwrap_or_else(|| PathBuf::from(".cargo"))
        });
        Some(audit_forward(
            &args.target,
            &cargo_home,
            args.expected_root.as_deref(),
        ))
    } else {
        None
    };

    let reverse = if args.reverse {
        let dirty = match args.cargo_dirty_json.as_deref() {
            Some(path) => load_string_map(path)?,
            None => BTreeMap::new(),
        };
        let outcomes = match args.soldr_outcomes_json.as_deref() {
            Some(path) => load_string_map(path)?,
            None => BTreeMap::new(),
        };
        Some(audit_reverse(&dirty, &outcomes))
    } else {
        None
    };

    let out = CombinedAuditOutput {
        schema_version: JSON_SCHEMA_VERSION,
        command: "cache.audit",
        forward,
        reverse,
    };
    if args.json || parent_json {
        super::print_json(&out)?;
    } else {
        if let Some(fwd) = &out.forward {
            println!(
                "forward audit: layout={:?} units={} findings={}",
                fwd.layout,
                fwd.fingerprint_units,
                fwd.findings.len()
            );
        }
        if let Some(rev) = &out.reverse {
            println!(
                "reverse audit: dirty={} hits={} anomalies={}",
                rev.cargo_dirty_count,
                rev.soldr_hit_count,
                rev.anomalies.len()
            );
        }
    }
    Ok(())
}

pub(crate) async fn run_cache_peer_command(
    args: CachePeerArgs,
    parent_json: bool,
) -> Result<(), SoldrError> {
    let store_root = match args.store {
        Some(path) => path,
        None => default_dag_store_root()?,
    };
    let store = DagStore::open(&store_root).map_err(SoldrError::Other)?;
    match args.command {
        CachePeerSubcommand::Swarm { plan, block_id } => {
            let report = soldr_cli_remote::swarm::run(&store, plan.as_path(), &block_id).await?;
            super::print_json(&report)
        }
        CachePeerSubcommand::Serve {
            bind,
            code,
            block_id,
            json,
        } => {
            let bind_addr: SocketAddr = bind
                .parse()
                .map_err(|e| SoldrError::Other(format!("invalid --bind `{bind}`: {e}")))?;
            let block = store
                .get_block(&block_id)
                .map_err(SoldrError::Other)?
                .ok_or_else(|| SoldrError::Other(format!("block not found: {block_id}")))?;
            let (addr, handle) = serve_once(bind_addr, &code, &block, store.chunks(), None)
                .map_err(SoldrError::Other)?;
            eprintln!("serving block {block_id} on {addr}");
            let bytes = kernal_api::rt::tokio::task::spawn_blocking(move || {
                crate::platform::wait::join_for(handle, std::time::Duration::from_secs(30))
            })
            .await
            .map_err(|e| SoldrError::Other(format!("peer serve task failed: {e}")))?
            .map_err(|(_, err)| SoldrError::Other(format!("peer serve thread failed: {err}")))?
            .map_err(SoldrError::Other)?;
            if json || parent_json {
                let payload = serde_json::json!({
                    "schema_version": JSON_SCHEMA_VERSION,
                    "command": "cache.peer.serve",
                    "addr": addr.to_string(),
                    "block_id": block_id,
                    "bytes_sent": bytes,
                });
                super::print_json(&payload)?;
            } else {
                println!("sent {bytes} bytes for block {block_id}");
            }
            Ok(())
        }
        CachePeerSubcommand::Receive {
            addr,
            code,
            block_id,
            json,
        } => {
            let peer_addr: SocketAddr = addr
                .parse()
                .map_err(|e| SoldrError::Other(format!("invalid --addr `{addr}`: {e}")))?;
            let chunks = store.chunks().clone();
            let (block, metrics) = kernal_api::rt::tokio::task::spawn_blocking(move || {
                receive_once(peer_addr, &code, &block_id, &chunks)
            })
            .await
            .map_err(|e| SoldrError::Other(format!("peer receive task failed: {e}")))?
            .map_err(SoldrError::Other)?;
            store.put_block(&block).map_err(SoldrError::Other)?;
            if json || parent_json {
                super::print_json(&metrics)?;
            } else {
                println!(
                    "received block {} ({} bytes, {:.1} MB/s)",
                    block.block_id, metrics.bytes_transferred, metrics.throughput_mb_s
                );
            }
            Ok(())
        }
    }
}

#[cfg(test)]
#[path = "dag_cmd_tests.rs"]
mod tests;
