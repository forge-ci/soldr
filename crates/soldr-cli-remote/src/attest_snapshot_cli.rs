//! CLI surface and worker hook for attestation base snapshots (soldr#4498, soldr#5835).

use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::io;
use std::path::{Path, PathBuf};

use clap::{Args, Subcommand};
use kernal_api::hash::Sha256Hasher;
use serde::Serialize;

use super::{
    RequestedSnapshotBackend, Sha256Hex, SnapshotKey, SnapshotKeyId, SnapshotStore,
    DEFAULT_MAX_DELTA_BYTES,
};

/// CLI subcommands exposed under `soldr attestation snapshot`.
#[derive(Args)]
pub struct SnapshotArgs {
    #[command(subcommand)]
    pub command: SnapshotCommand,
}

#[derive(Subcommand)]
pub enum SnapshotCommand {
    /// Freeze a passing gate `target/` directory into an immutable base snapshot.
    Freeze {
        #[arg(long)]
        store: PathBuf,
        #[arg(long)]
        target_dir: PathBuf,
        #[arg(long)]
        repo: String,
        #[arg(long)]
        tree: String,
        #[arg(long)]
        branch: String,
        #[arg(long)]
        toolchain_hash: String,
        #[arg(long)]
        target: String,
        #[arg(long)]
        lockfile_hash: String,
        #[arg(long, value_delimiter = ',')]
        features: Vec<String>,
        #[arg(long)]
        dylint_abi: Option<String>,
        #[arg(long, value_delimiter = ',')]
        codegen_env: Vec<String>,
        #[arg(long, value_enum, default_value_t = RequestedSnapshotBackend::Auto)]
        backend: RequestedSnapshotBackend,
        #[arg(long)]
        json: bool,
    },
    /// Resolve the exact head or nearest attested ancestor base snapshot.
    Resolve {
        #[arg(long)]
        store: PathBuf,
        #[arg(long)]
        repo: String,
        #[arg(long, value_delimiter = ',', required = true)]
        ancestors: Vec<String>,
        #[arg(long)]
        toolchain_hash: String,
        #[arg(long)]
        target: String,
        #[arg(long)]
        lockfile_hash: String,
        #[arg(long, value_delimiter = ',')]
        features: Vec<String>,
        #[arg(long)]
        dylint_abi: Option<String>,
        #[arg(long, value_delimiter = ',')]
        codegen_env: Vec<String>,
        #[arg(long)]
        json: bool,
    },
    /// Check out an immutable base snapshot into a writable `delta-layer-1` dir.
    Checkout {
        #[arg(long)]
        store: PathBuf,
        #[arg(long)]
        key: String,
        #[arg(long)]
        dest: PathBuf,
        #[arg(long, default_value_t = DEFAULT_MAX_DELTA_BYTES)]
        max_delta_bytes: u64,
        #[arg(long, value_enum, default_value_t = RequestedSnapshotBackend::Auto)]
        backend: RequestedSnapshotBackend,
        #[arg(long)]
        json: bool,
    },
    /// Measure warm-start hit rate and exclusive delta bytes for a `delta-layer-1` dir.
    DeltaStatus {
        #[arg(long)]
        store: PathBuf,
        #[arg(long)]
        dest: PathBuf,
        #[arg(long)]
        max_delta_bytes: Option<u64>,
        #[arg(long)]
        json: bool,
    },
    /// Garbage-collect superseded and LRU snapshots.
    Gc {
        #[arg(long)]
        store: PathBuf,
        #[arg(long, default_value_t = 32)]
        max_snapshots: usize,
        #[arg(long, default_value_t = 32 * 1024 * 1024 * 1024)]
        max_bytes: u64,
        #[arg(long)]
        json: bool,
    },
    /// List stored base snapshots.
    List {
        #[arg(long)]
        store: PathBuf,
        #[arg(long)]
        repo: Option<String>,
        #[arg(long)]
        json: bool,
    },
}

fn parse_codegen_env(pairs: &[String]) -> io::Result<BTreeMap<String, String>> {
    let mut map = BTreeMap::new();
    for item in pairs {
        if item.is_empty() {
            continue;
        }
        let (k, v) = item.split_once('=').ok_or_else(|| {
            io::Error::new(
                io::ErrorKind::InvalidInput,
                format!("codegen env must be KEY=VALUE, got {item:?}"),
            )
        })?;
        map.insert(k.to_owned(), v.to_owned());
    }
    Ok(map)
}

fn parse_sha256_flag(flag: &str, raw: &str) -> io::Result<Sha256Hex> {
    Sha256Hex::parse_ascii_case_insensitive(raw).map_err(|err| {
        io::Error::new(
            io::ErrorKind::InvalidInput,
            format!("invalid {flag}: {err}"),
        )
    })
}

pub async fn run_cli(args: SnapshotArgs) -> io::Result<i32> {
    match args.command {
        SnapshotCommand::Freeze {
            store,
            target_dir,
            repo,
            tree,
            branch,
            toolchain_hash,
            target,
            lockfile_hash,
            features,
            dylint_abi,
            codegen_env,
            backend,
            json,
        } => {
            let key = build_key(
                repo,
                tree,
                toolchain_hash,
                target,
                lockfile_hash,
                features,
                dylint_abi,
                &codegen_env,
            )?;
            run_freeze(&store, &target_dir, &key, &branch, backend, json).await
        }
        SnapshotCommand::Resolve {
            store,
            repo,
            ancestors,
            toolchain_hash,
            target,
            lockfile_hash,
            features,
            dylint_abi,
            codegen_env,
            json,
        } => {
            let key = build_key(
                repo,
                ancestors.first().cloned().unwrap_or_default(),
                toolchain_hash,
                target,
                lockfile_hash,
                features,
                dylint_abi,
                &codegen_env,
            )?;
            run_resolve(&store, &key, &ancestors, json)
        }
        SnapshotCommand::Checkout {
            store,
            key,
            dest,
            max_delta_bytes,
            backend,
            json,
        } => {
            let key_id = SnapshotKeyId::parse(&key)
                .map_err(|err| io::Error::new(io::ErrorKind::InvalidInput, err.to_string()))?;
            run_checkout(&store, &key_id, &dest, max_delta_bytes, backend, json).await
        }
        SnapshotCommand::DeltaStatus {
            store,
            dest,
            max_delta_bytes,
            json,
        } => run_delta_status(&store, &dest, max_delta_bytes, json),
        SnapshotCommand::Gc {
            store,
            max_snapshots,
            max_bytes,
            json,
        } => run_gc(&store, max_snapshots, max_bytes, json).await,
        SnapshotCommand::List { store, repo, json } => {
            let records = SnapshotStore::open(store)?.list(repo.as_deref())?;
            emit_value(
                &records,
                json,
                &format!("{} stored base snapshot(s)", records.len()),
            )?;
            Ok(0)
        }
    }
}

#[expect(
    clippy::too_many_arguments,
    reason = "assembles attestation snapshot key from independent CLI flags"
)]
fn build_key(
    repo: String,
    tree_hash: String,
    toolchain_hash: String,
    target_triple: String,
    lockfile_hash: String,
    features: Vec<String>,
    dylint_driver_abi: Option<String>,
    codegen_env: &[String],
) -> io::Result<SnapshotKey> {
    let toolchain_hash = parse_sha256_flag("--toolchain-hash", &toolchain_hash)?;
    let lockfile_hash = parse_sha256_flag("--lockfile-hash", &lockfile_hash)?;
    Ok(SnapshotKey {
        repo,
        tree_hash,
        toolchain_hash,
        target_triple: soldr_core::core::TargetSpec::from_stored(&target_triple),
        feature_set: features.into_iter().filter(|f| !f.is_empty()).collect(),
        lockfile_hash,
        dylint_driver_abi,
        codegen_env: parse_codegen_env(codegen_env)?,
    })
}

async fn run_freeze(
    store: &Path,
    target_dir: &Path,
    key: &SnapshotKey,
    branch: &str,
    backend: RequestedSnapshotBackend,
    json: bool,
) -> io::Result<i32> {
    let record = SnapshotStore::open(store)?
        .freeze(target_dir, key, branch, backend, None)
        .await?;
    emit_value(
        &record,
        json,
        &format!(
            "frozen snapshot {} ({} bytes)",
            record.key_id, record.total_bytes
        ),
    )?;
    Ok(0)
}

async fn run_checkout(
    store: &Path,
    key: &SnapshotKeyId,
    dest: &Path,
    max_delta_bytes: u64,
    backend: RequestedSnapshotBackend,
    json: bool,
) -> io::Result<i32> {
    let marker = SnapshotStore::open(store)?
        .checkout_delta_layer_1(key, dest, max_delta_bytes, backend, None)
        .await?;
    emit_value(
        &marker,
        json,
        &format!(
            "checked out delta-layer-1 at {} from base {}",
            dest.display(),
            marker.base_snapshot_key
        ),
    )?;
    Ok(0)
}

fn run_resolve(
    store: &Path,
    key: &SnapshotKey,
    ancestors: &[String],
    json: bool,
) -> io::Result<i32> {
    let resolved = SnapshotStore::open(store)?.resolve_base(key, ancestors, None)?;
    if json {
        println!(
            "{}",
            serde_json::to_string_pretty(&resolved).map_err(io::Error::other)?
        );
    } else if let Some(hit) = &resolved {
        println!(
            "resolved snapshot {} ({:?}, tree={})",
            hit.record.key_id, hit.match_kind, hit.record.tree_hash
        );
    } else {
        println!("no matching base snapshot");
    }
    Ok(if resolved.is_some() { 0 } else { 1 })
}

fn run_delta_status(
    store: &Path,
    dest: &Path,
    max_delta_bytes: Option<u64>,
    json: bool,
) -> io::Result<i32> {
    let status = SnapshotStore::open(store)?.measure_delta(dest, max_delta_bytes)?;
    emit_value(
        &status,
        json,
        &format!(
            "delta-layer-{} hit_rate={:.1}% reused={}B delta={}B needs_rebase={}",
            status.depth,
            status.warm_start_hit_rate * 100.0,
            status.reused_bytes,
            status.delta_bytes,
            status.needs_rebase
        ),
    )?;
    Ok(0)
}

async fn run_gc(store: &Path, max_snapshots: usize, max_bytes: u64, json: bool) -> io::Result<i32> {
    let report = SnapshotStore::open(store)?
        .gc(max_snapshots, max_bytes)
        .await?;
    emit_value(
        &report,
        json,
        &format!(
            "gc evicted {} superseded + {} lru ({} bytes reclaimed, {} remaining)",
            report.evicted_superseded.len(),
            report.evicted_lru.len(),
            report.reclaimed_bytes,
            report.remaining_snapshots
        ),
    )?;
    Ok(0)
}

fn emit_value(value: &impl Serialize, json: bool, summary: &str) -> io::Result<()> {
    if json {
        println!(
            "{}",
            serde_json::to_string_pretty(value).map_err(io::Error::other)?
        );
    } else {
        println!("{summary}");
    }
    Ok(())
}

fn sha256_bytes(bytes: &[u8]) -> Sha256Hex {
    Sha256Hex::from_bytes(*Sha256Hasher::digest(bytes).as_bytes())
}

/// When a worker configures `SOLDR_ATTEST_SNAPSHOT_STORE`, freeze the passing
/// gate's `target/` directory keyed by the worker-derived `tree_id`.
pub async fn maybe_freeze_worker_target(
    source_dir: &Path,
    target_dir: &Path,
    repo: &str,
    branch: &str,
    tree_id: &str,
) -> Option<String> {
    let store_path = soldr_core::core::EnvKey::SoldrAttestSnapshotStore
        .get_os()
        .filter(|v| !v.is_empty())?;
    if !target_dir.is_dir() {
        return None;
    }
    let lockfile_hash = fs::read(source_dir.join("Cargo.lock"))
        .map(|bytes| sha256_bytes(&bytes))
        .unwrap_or_else(|_| sha256_bytes(b"no-lockfile"));
    let toolchain_hash = fs::read(source_dir.join("rust-toolchain.toml"))
        .map(|bytes| sha256_bytes(&bytes))
        .unwrap_or_else(|_| sha256_bytes(env!("CARGO_PKG_VERSION").as_bytes()));
    let host = crate::platform::host::facts::triple().to_owned();
    let mut codegen_env = BTreeMap::new();
    codegen_env.insert(
        "CARGO_INCREMENTAL".to_owned(),
        soldr_core::core::EnvKey::CargoIncremental
            .var()
            .unwrap_or_else(|_| "0".to_owned()),
    );
    for var in [
        soldr_core::core::EnvKey::Rustflags,
        soldr_core::core::EnvKey::CargoEncodedRustflags,
    ] {
        if let Ok(val) = var.var() {
            codegen_env.insert(var.name().to_owned(), val);
        }
    }
    let key = SnapshotKey {
        repo: repo.to_owned(),
        tree_hash: tree_id.to_owned(),
        toolchain_hash,
        target_triple: soldr_core::core::TargetSpec::from_stored(&host),
        feature_set: BTreeSet::from(["default".to_owned()]),
        lockfile_hash,
        dylint_driver_abi: None,
        codegen_env,
    };
    let store = SnapshotStore::open(PathBuf::from(store_path)).ok()?;
    store
        .freeze(
            target_dir,
            &key,
            branch,
            RequestedSnapshotBackend::Auto,
            None,
        )
        .await
        .ok()
        .map(|rec| rec.key_id.into_string())
}
