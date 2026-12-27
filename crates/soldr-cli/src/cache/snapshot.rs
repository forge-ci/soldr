//! Native Git-DAG compiler-cache snapshot plane (`soldr cache snapshot`,
//! soldr#4707).
//!
//! Captures verified `compiler-snapshot-v1` trees via
//! `zccache_embedded_snapshot::export()` into immutable sealed bases under
//! `~/.soldr/cache/snapshots/bases/<key_id>/`, indexes them in
//! `~/.soldr/cache/snapshots/snapshots.sqlite3`, streams portable POSIX PAX
//! `.tar.zst` archives (`snapshot-manifest.json` + `zccache/`), and restores
//! cold or `--replace-store` embedded stores via parallel copy-on-write
//! reflinks.

use std::fs::File;
use std::io::{self, Read, Write};
use std::path::{Component, Path, PathBuf};
use std::time::{Instant, SystemTime, UNIX_EPOCH};

use kernal_api::archive::streaming;
use kernal_api::hash::Sha256Hasher;
use serde::{Deserialize, Serialize};
use soldr_daemon::zccache_embedded_snapshot as backend;

use crate::cache_lib::reflink_tree::{
    dir_regular_bytes, materialize_tree_reflink_or_copy, publish_immutable_dir, MaterializeOptions,
    MaterializeReport,
};
use crate::cache_lib::snapshot_store::{
    snapshot_base_dir, snapshot_bases_dir, ResolveQuery, SnapshotGcOptions, SnapshotLedger,
    SnapshotManifest, SnapshotMatchKind, SnapshotRecord, SNAPSHOT_SCHEMA_VERSION,
};
use crate::cli_args::{CacheSnapshotArgs, CacheSnapshotSubcommand};
use crate::core::git::{
    branch_lineage, current_branch_name, first_parent_ancestors, head_commit_and_tree,
    normalize_origin_url, origin_url,
};
use crate::core::{
    hex_lower, probe_toolchain_binary, read_rust_toolchain_manifest, SoldrError, SoldrPaths,
    TargetTriple,
};

const MANIFEST_ENTRY_NAME: &str = "snapshot-manifest.json";
const ZCCACHE_SUBDIR: &str = "zccache";
const MAX_FIRST_PARENT_ANCESTORS: usize = 64;

#[derive(Debug, Deserialize)]
struct BackendSnapshotJson {
    schema: u32,
    compatibility: String,
    index_digest: String,
}

#[derive(Debug, Serialize)]
struct CaptureJsonOutput {
    schema_version: u32,
    action: &'static str,
    key_id: String,
    compat_key: String,
    repo: String,
    branch: String,
    commit_sha: String,
    tree_hash: String,
    zccache_entries: usize,
    zccache_outputs: usize,
    base_bytes: u64,
    archive_path: Option<String>,
    archive_bytes: Option<u64>,
    remote_url: Option<String>,
    zccache_seed: &'static str,
    files_materialized: u64,
    elapsed_ms: u64,
}

#[derive(Debug, Serialize)]
struct RestoreJsonOutput {
    schema_version: u32,
    action: &'static str,
    key_id: Option<String>,
    compat_key: String,
    match_kind: Option<SnapshotMatchKind>,
    ancestor_distance: Option<u32>,
    zccache_seed: &'static str,
    files_materialized: u64,
    files_reflinked: u64,
    files_copied: u64,
    elapsed_ms: u64,
}

#[derive(Debug, Serialize)]
struct ListJsonOutput {
    schema_version: u32,
    action: &'static str,
    count: usize,
    snapshots: Vec<SnapshotRecord>,
    elapsed_ms: u64,
}

#[derive(Debug, Serialize)]
struct GcJsonOutput {
    schema_version: u32,
    action: &'static str,
    scanned: usize,
    removed_count: usize,
    removed_bytes: u64,
    kept_count: usize,
    kept_bytes: u64,
    removed_keys: Vec<String>,
    dry_run: bool,
    elapsed_ms: u64,
}

pub(crate) async fn run_cache_snapshot_command(
    args: CacheSnapshotArgs,
    parent_json: bool,
) -> Result<(), SoldrError> {
    match args.command {
        CacheSnapshotSubcommand::Capture {
            workspace,
            out,
            remote,
            zstd_level,
            json,
        } => run_capture(workspace, out, remote, zstd_level, json || parent_json).await,
        CacheSnapshotSubcommand::Restore {
            workspace,
            archive,
            remote,
            replace_store,
            json,
        } => {
            run_restore(
                workspace,
                archive,
                remote,
                replace_store,
                json || parent_json,
            )
            .await
        }
        CacheSnapshotSubcommand::List { repo, json } => run_list(repo, json || parent_json),
        CacheSnapshotSubcommand::Gc {
            max_bytes,
            max_count,
            dry_run,
            json,
        } => run_gc(max_bytes, max_count, dry_run, json || parent_json),
    }
}

async fn run_capture(
    workspace: Option<PathBuf>,
    out: Option<PathBuf>,
    remote: Option<String>,
    zstd_level: i32,
    json: bool,
) -> Result<(), SoldrError> {
    let started = Instant::now();
    let paths = SoldrPaths::new()?;
    let workspace = resolve_workspace(workspace)?;
    let identity = workspace_identity(&workspace).await;

    crate::save_load::quiesce_embedded_daemon(&paths, "soldr cache snapshot capture")
        .map_err(SoldrError::Other)?;

    let bases_dir = snapshot_bases_dir(&paths);
    std::fs::create_dir_all(&bases_dir)?;
    let export_tmp = kernal_api::fs::TemporaryDirectory::in_directory(&bases_dir, ".export-")?;
    let exported_zccache = export_tmp.path().join(ZCCACHE_SUBDIR);

    let receipt = backend::export(&paths, &exported_zccache)?
        .ok_or_else(|| SoldrError::Other("no embedded compiler store exists to capture".into()))?;
    let backend_meta = verify_zccache_snapshot_dir(&exported_zccache)?;

    let key_id = compute_key_id(
        &identity.repo,
        &identity.commit_sha,
        &identity.tree_hash,
        &identity.compat_key,
        &backend_meta.index_digest,
    );
    let now_ms = current_unix_ms();
    let manifest = SnapshotManifest {
        schema_version: SNAPSHOT_SCHEMA_VERSION,
        key_id: key_id.clone(),
        compat_key: identity.compat_key.clone(),
        repo: identity.repo.clone(),
        branch: identity.branch.clone(),
        commit_sha: identity.commit_sha.clone(),
        parent_shas: identity.parent_shas,
        tree_hash: identity.tree_hash.clone(),
        toolchain_hash: identity.toolchain_hash,
        target_triple: identity.target_triple,
        lockfile_hash: identity.lockfile_hash,
        zccache_compat: backend_meta.compatibility,
        zccache_version: zccache::core::VERSION.to_string(),
        zccache_entries: receipt.entries,
        zccache_outputs: receipt.outputs,
        created_unix_ms: now_ms,
    };

    let manifest_bytes = serde_json::to_vec_pretty(&manifest)
        .map_err(|err| SoldrError::Other(format!("serialize snapshot manifest: {err}")))?;
    let (base_dir, _outcome) = publish_immutable_dir(&bases_dir, &key_id, |staging| {
        std::fs::write(staging.join(MANIFEST_ENTRY_NAME), &manifest_bytes)?;
        soldr_platform::fs::permissions::restore_mode(
            &staging.join(MANIFEST_ENTRY_NAME),
            Some(0o644),
        )?;
        let staged_zccache = staging.join(ZCCACHE_SUBDIR);
        kernal_api::platform::fs::replacement::rename_generation(
            &exported_zccache,
            &staged_zccache,
        )?;
        let _ = super::snapshot_kv::export_repo_kv_shard_to_dir(&paths, &identity.repo, staging)
            .map_err(std::io::Error::other)?;
        Ok(())
    })?;
    drop(export_tmp);

    let base_bytes = dir_regular_bytes(&base_dir);
    let ledger = SnapshotLedger::open_for_paths(&paths)?;
    ledger.upsert(&SnapshotRecord {
        manifest: manifest.clone(),
        base_bytes,
        last_used_unix_ms: now_ms,
    })?;

    let (archive_path, archive_bytes, remote_url) = publish_capture_outputs(
        &base_dir,
        &manifest,
        &manifest_bytes,
        out,
        remote,
        zstd_level,
    )
    .await?;

    let elapsed_ms = started.elapsed().as_millis() as u64;
    emit_capture_output(
        json,
        CaptureJsonOutput {
            schema_version: SNAPSHOT_SCHEMA_VERSION,
            action: "capture",
            key_id: manifest.key_id,
            compat_key: manifest.compat_key,
            repo: manifest.repo,
            branch: manifest.branch,
            commit_sha: manifest.commit_sha,
            tree_hash: manifest.tree_hash,
            zccache_entries: manifest.zccache_entries,
            zccache_outputs: manifest.zccache_outputs,
            base_bytes,
            archive_path,
            archive_bytes,
            remote_url,
            zccache_seed: "captured",
            files_materialized: 0,
            elapsed_ms,
        },
    )
}

async fn publish_capture_outputs(
    base_dir: &Path,
    manifest: &SnapshotManifest,
    manifest_bytes: &[u8],
    out: Option<PathBuf>,
    remote: Option<String>,
    zstd_level: i32,
) -> Result<(Option<String>, Option<u64>, Option<String>), SoldrError> {
    let mut temp_archive_dir: Option<kernal_api::fs::TemporaryDirectory> = None;
    let effective_out = match (out, remote.is_some()) {
        (Some(path), _) => Some((path, true)),
        (None, true) => {
            let dir = kernal_api::fs::TemporaryDirectory::in_directory(
                std::env::temp_dir(),
                "soldr-remote-pub-",
            )?;
            let path = dir.path().join(format!("{}.tar.zst", manifest.key_id));
            temp_archive_dir = Some(dir);
            Some((path, false))
        }
        (None, false) => None,
    };

    let (archive_file, archive_bytes, keep_path) = match effective_out {
        Some((path, keep)) => {
            let bytes = write_pax_snapshot_archive(base_dir, manifest_bytes, &path, zstd_level)?;
            (Some(path), Some(bytes), keep)
        }
        None => (None, None, false),
    };

    let published_url = match (remote.as_deref(), archive_file.as_deref()) {
        (Some(url), Some(path)) => {
            let receipt = super::snapshot_remote::publish_snapshot_archive(
                url,
                path,
                &manifest.key_id,
                &manifest.repo,
                &manifest.compat_key,
                manifest.created_unix_ms,
            )
            .await?;
            Some(receipt.archive_url)
        }
        _ => None,
    };
    drop(temp_archive_dir);
    let reported_path = archive_file
        .filter(|_| keep_path)
        .map(|p| p.display().to_string());
    Ok((reported_path, archive_bytes, published_url))
}

fn emit_capture_output(json: bool, output: CaptureJsonOutput) -> Result<(), SoldrError> {
    if json {
        crate::cache::print_json(&output)?;
    } else {
        println!(
            "soldr cache snapshot capture: key_id={} entries={} outputs={} base_bytes={} elapsed_ms={}",
            &output.key_id[..12.min(output.key_id.len())],
            output.zccache_entries,
            output.zccache_outputs,
            output.base_bytes,
            output.elapsed_ms
        );
        if let (Some(path), Some(bytes)) = (&output.archive_path, output.archive_bytes) {
            println!("  archive={path} ({bytes} bytes)");
        }
    }
    Ok(())
}

struct SelectedRestore {
    key_id: String,
    compat_key: String,
    match_kind: Option<SnapshotMatchKind>,
    ancestor_distance: Option<u32>,
}

async fn select_restore_target(
    source: super::snapshot_remote::ResolvedRestoreSource,
    paths: &SoldrPaths,
    workspace: &Path,
    identity: &WorkspaceIdentity,
    ledger: &SnapshotLedger,
    bases_dir: &Path,
    now_ms: u64,
) -> Result<Option<SelectedRestore>, SoldrError> {
    match source {
        super::snapshot_remote::ResolvedRestoreSource::AlreadyPresent { key_id, compat_key } => {
            let _ = ledger.touch(&key_id, now_ms);
            Ok(Some(SelectedRestore {
                key_id,
                compat_key,
                match_kind: Some(SnapshotMatchKind::ExplicitArchive),
                ancestor_distance: None,
            }))
        }
        super::snapshot_remote::ResolvedRestoreSource::Archive {
            path: archive_path,
            _fetched_dir,
        } => {
            let manifest = unpack_archive_into_base_if_needed(&archive_path, bases_dir)?;
            drop(_fetched_dir);
            let base_dir = snapshot_base_dir(paths, &manifest.key_id);
            let base_bytes = dir_regular_bytes(&base_dir);
            ledger.upsert(&SnapshotRecord {
                manifest: manifest.clone(),
                base_bytes,
                last_used_unix_ms: now_ms,
            })?;
            Ok(Some(SelectedRestore {
                key_id: manifest.key_id,
                compat_key: manifest.compat_key,
                match_kind: Some(SnapshotMatchKind::ExplicitArchive),
                ancestor_distance: None,
            }))
        }
        super::snapshot_remote::ResolvedRestoreSource::None => {
            let (ancestors, branches) = kernal_api::rt::tokio::join!(
                first_parent_ancestors(workspace, MAX_FIRST_PARENT_ANCESTORS),
                branch_lineage(workspace),
            );
            let resolved = ledger.resolve_best(
                bases_dir,
                &ResolveQuery {
                    repo: &identity.repo,
                    compat_key: &identity.compat_key,
                    head_commit: Some(identity.commit_sha.as_str()),
                    head_tree: Some(identity.tree_hash.as_str()),
                    first_parent_ancestors: &ancestors,
                    branch_lineage: &branches,
                },
            )?;
            let Some(hit) = resolved else {
                return Ok(None);
            };
            ledger.touch(&hit.record.manifest.key_id, now_ms)?;
            Ok(Some(SelectedRestore {
                key_id: hit.record.manifest.key_id,
                compat_key: hit.record.manifest.compat_key,
                match_kind: Some(hit.match_kind),
                ancestor_distance: hit.ancestor_distance,
            }))
        }
    }
}

async fn run_restore(
    workspace: Option<PathBuf>,
    archive: Option<PathBuf>,
    remote: Option<String>,
    replace_store: bool,
    json: bool,
) -> Result<(), SoldrError> {
    let started = Instant::now();
    let paths = SoldrPaths::new()?;
    let workspace = resolve_workspace(workspace)?;
    let identity = workspace_identity(&workspace).await;
    let ledger = SnapshotLedger::open_for_paths(&paths)?;
    let bases_dir = snapshot_bases_dir(&paths);
    let now_ms = current_unix_ms();

    let source = super::snapshot_remote::resolve_restore_source(
        archive,
        remote.as_deref(),
        &identity.repo,
        &identity.compat_key,
        &bases_dir,
    )
    .await?;

    let Some(selected) = select_restore_target(
        source, &paths, &workspace, &identity, &ledger, &bases_dir, now_ms,
    )
    .await?
    else {
        let elapsed_ms = started.elapsed().as_millis() as u64;
        return emit_restore_output(
            json,
            RestoreJsonOutput {
                schema_version: SNAPSHOT_SCHEMA_VERSION,
                action: "restore",
                key_id: None,
                compat_key: identity.compat_key,
                match_kind: None,
                ancestor_distance: None,
                zccache_seed: "no_snapshot",
                files_materialized: 0,
                files_reflinked: 0,
                files_copied: 0,
                elapsed_ms,
            },
        );
    };
    let SelectedRestore {
        key_id: selected_key,
        compat_key: selected_compat,
        match_kind,
        ancestor_distance,
    } = selected;

    let base_dir =
        super::snapshot_read_through::resolve_effective_base_dir(&bases_dir, &selected_key);
    let base_zccache = base_dir.join(ZCCACHE_SUBDIR);
    verify_zccache_snapshot_dir(&base_zccache)?;
    let (zccache_seed, mat_report) = seed_embedded_store(&paths, &base_zccache, replace_store)?;
    if zccache_seed != "skipped_existing_store" {
        let _ = super::snapshot_kv::import_repo_kv_shard_from_base(&paths, &base_dir)?;
    }

    let elapsed_ms = started.elapsed().as_millis() as u64;
    emit_restore_output(
        json,
        RestoreJsonOutput {
            schema_version: SNAPSHOT_SCHEMA_VERSION,
            action: "restore",
            key_id: Some(selected_key),
            compat_key: selected_compat,
            match_kind,
            ancestor_distance,
            zccache_seed,
            files_materialized: mat_report.files_materialized,
            files_reflinked: mat_report.files_reflinked,
            files_copied: mat_report.files_copied,
            elapsed_ms,
        },
    )
}

fn seed_embedded_store(
    paths: &SoldrPaths,
    base_zccache: &Path,
    replace_store: bool,
) -> Result<(&'static str, MaterializeReport), SoldrError> {
    let target_store = crate::zccache_embedded::embedded_version_root(paths);
    let target_exists = target_store.symlink_metadata().is_ok();
    if target_exists && !replace_store {
        return Ok(("skipped_existing_store", MaterializeReport::default()));
    }
    if target_exists {
        crate::save_load::quiesce_embedded_daemon(paths, "soldr cache snapshot restore")
            .map_err(SoldrError::Other)?;
    }
    let parent = target_store.parent().ok_or_else(|| {
        SoldrError::Other(format!(
            "embedded store root has no parent: {}",
            target_store.display()
        ))
    })?;
    std::fs::create_dir_all(parent)?;
    let staged = kernal_api::fs::TemporaryDirectory::in_directory(parent, ".snapshot-restore-")?;
    let report = materialize_tree_reflink_or_copy(
        base_zccache,
        staged.path(),
        MaterializeOptions {
            skip_existing: false,
        },
    )?;
    soldr_platform::fs::permissions::restore_mode(staged.path(), Some(0o755))?;
    if target_exists {
        kernal_api::platform::fs::replacement::install_directory(staged.path(), &target_store)?;
        let _ = staged.persist();
        Ok(("replaced_store", report))
    } else {
        kernal_api::platform::fs::replacement::rename_generation(staged.path(), &target_store)?;
        let _ = staged.persist();
        Ok(("seeded", report))
    }
}

fn emit_restore_output(json: bool, output: RestoreJsonOutput) -> Result<(), SoldrError> {
    if json {
        crate::cache::print_json(&output)?;
    } else {
        let key_short = output
            .key_id
            .as_deref()
            .map(|k| &k[..12.min(k.len())])
            .unwrap_or("none");
        println!(
            "soldr cache snapshot restore: key_id={key_short} zccache_seed={} files_materialized={} (reflinked={} copied={}) elapsed_ms={}",
            output.zccache_seed,
            output.files_materialized,
            output.files_reflinked,
            output.files_copied,
            output.elapsed_ms,
        );
    }
    Ok(())
}

fn run_list(repo: Option<String>, json: bool) -> Result<(), SoldrError> {
    let started = Instant::now();
    let paths = SoldrPaths::new()?;
    let ledger = SnapshotLedger::open_for_paths(&paths)?;
    let normalized_repo = repo.as_deref().map(normalize_origin_url);
    let snapshots = ledger.list(normalized_repo.as_deref())?;
    let elapsed_ms = started.elapsed().as_millis() as u64;

    if json {
        let payload = ListJsonOutput {
            schema_version: SNAPSHOT_SCHEMA_VERSION,
            action: "list",
            count: snapshots.len(),
            snapshots,
            elapsed_ms,
        };
        crate::cache::print_json(&payload)?;
    } else if snapshots.is_empty() {
        println!("soldr cache snapshot list: 0 snapshots");
    } else {
        for rec in &snapshots {
            let m = &rec.manifest;
            println!(
                "{}  branch={}  commit={}  entries={}  bytes={}  repo={}",
                &m.key_id[..12.min(m.key_id.len())],
                if m.branch.is_empty() { "-" } else { &m.branch },
                &m.commit_sha[..12.min(m.commit_sha.len())],
                m.zccache_entries,
                rec.base_bytes,
                m.repo,
            );
        }
    }
    Ok(())
}

fn run_gc(
    max_bytes: Option<u64>,
    max_count: Option<usize>,
    dry_run: bool,
    json: bool,
) -> Result<(), SoldrError> {
    let started = Instant::now();
    let paths = SoldrPaths::new()?;
    let ledger = SnapshotLedger::open_for_paths(&paths)?;
    let bases_dir = snapshot_bases_dir(&paths);
    let report = ledger.gc(
        &bases_dir,
        SnapshotGcOptions {
            max_bytes,
            max_count,
            dry_run,
        },
    )?;
    let elapsed_ms = started.elapsed().as_millis() as u64;

    if json {
        let payload = GcJsonOutput {
            schema_version: SNAPSHOT_SCHEMA_VERSION,
            action: "gc",
            scanned: report.scanned,
            removed_count: report.removed_count,
            removed_bytes: report.removed_bytes,
            kept_count: report.kept_count,
            kept_bytes: report.kept_bytes,
            removed_keys: report.removed_keys,
            dry_run: report.dry_run,
            elapsed_ms,
        };
        crate::cache::print_json(&payload)?;
    } else {
        println!(
            "soldr cache snapshot gc: scanned={} removed={} ({} bytes) kept={} ({} bytes) dry_run={} elapsed_ms={}",
            report.scanned,
            report.removed_count,
            report.removed_bytes,
            report.kept_count,
            report.kept_bytes,
            report.dry_run,
            elapsed_ms,
        );
    }
    Ok(())
}

fn verify_zccache_snapshot_dir(zccache_dir: &Path) -> Result<BackendSnapshotJson, SoldrError> {
    let json_path = zccache_dir.join("snapshot.json");
    let raw = std::fs::read(&json_path).map_err(|err| {
        SoldrError::Other(format!(
            "missing compiler snapshot metadata {}: {err}",
            json_path.display()
        ))
    })?;
    let meta: BackendSnapshotJson = serde_json::from_slice(&raw)
        .map_err(|err| SoldrError::Other(format!("invalid snapshot.json: {err}")))?;
    let expected_compat = backend::compatibility();
    if meta.schema != 1 || meta.compatibility != expected_compat {
        return Err(SoldrError::Other(format!(
            "compiler snapshot schema/compatibility mismatch (schema={}, compat={}, expected={})",
            meta.schema, meta.compatibility, expected_compat
        )));
    }
    let index_bytes = std::fs::read(zccache_dir.join("index.bin"))
        .map_err(|err| SoldrError::Other(format!("missing compiler snapshot index.bin: {err}")))?;
    let actual_digest = kernal_api::hash::blake3_bytes(&index_bytes)
        .to_hex()
        .to_string();
    if actual_digest != meta.index_digest {
        return Err(SoldrError::Other(
            "compiler snapshot index.bin digest mismatch".into(),
        ));
    }
    Ok(meta)
}

fn write_pax_snapshot_archive(
    base_dir: &Path,
    manifest_bytes: &[u8],
    out_path: &Path,
    zstd_level: i32,
) -> Result<u64, SoldrError> {
    if let Some(parent) = out_path.parent().filter(|p| !p.as_os_str().is_empty()) {
        std::fs::create_dir_all(parent)?;
    }
    let parent = out_path
        .parent()
        .filter(|p| !p.as_os_str().is_empty())
        .unwrap_or_else(|| Path::new("."));
    let tmp = kernal_api::fs::TemporaryFileBuilder::new()
        .prefix(".snapshot-archive-")
        .suffix(".tar.zst.tmp")
        .in_directory(parent)?;
    let tmp_path = tmp.path().to_path_buf();
    let file = soldr_platform::fs::page_cache::PageCacheFile::new(tmp.reopen()?);
    let mut encoder = streaming::ZstdEncoder::new(file, zstd_level)?;
    if let Ok(n) = std::thread::available_parallelism() {
        let _ = encoder.multithread(n.get() as u32);
    }
    {
        let mut tar = streaming::TarBuilder::new(&mut encoder);
        // Entry 1: snapshot-manifest.json
        let mut header = streaming::TarHeader::new_gnu();
        header.set_entry_type(streaming::TarEntryType::Regular);
        header.set_size(manifest_bytes.len() as u64);
        header.set_mode(0o644);
        header.set_mtime(current_unix_ms() / 1000);
        header.set_cksum();
        tar.append_data(&mut header, MANIFEST_ENTRY_NAME, manifest_bytes)?;

        // Remaining entries: zccache/ tree with PAX nanosecond mtimes.
        let zccache_root = base_dir.join(ZCCACHE_SUBDIR);
        append_tree_pax(&mut tar, &zccache_root, Path::new(ZCCACHE_SUBDIR))?;
        tar.finish()?;
    }
    encoder.finish()?;

    let size_bytes = std::fs::metadata(&tmp_path)?.len();
    tmp.persist(out_path)
        .map_err(|err| SoldrError::Io(err.error))?;
    Ok(size_bytes)
}

fn append_tree_pax<W: Write>(
    tar: &mut streaming::TarBuilder<W>,
    source_root: &Path,
    archive_root: &Path,
) -> io::Result<()> {
    let mut pending = vec![(source_root.to_path_buf(), archive_root.to_path_buf())];
    while let Some((source, archived)) = pending.pop() {
        let meta = std::fs::symlink_metadata(&source)?;
        if let Ok(modified) = meta.modified() {
            if let Ok(since_epoch) = modified.duration_since(UNIX_EPOCH) {
                let value = format!(
                    "{}.{:09}",
                    since_epoch.as_secs(),
                    since_epoch.subsec_nanos()
                );
                tar.append_pax_extensions([("mtime", value.as_bytes())])?;
            }
        }
        tar.append_path_with_name(&source, &archived)?;
        if meta.is_dir() {
            let mut children = std::fs::read_dir(&source)?.collect::<Result<Vec<_>, _>>()?;
            children.sort_by_key(|entry| entry.file_name());
            for child in children.into_iter().rev() {
                pending.push((child.path(), archived.join(child.file_name())));
            }
        }
    }
    Ok(())
}

fn unpack_archive_into_base_if_needed(
    archive_path: &Path,
    bases_dir: &Path,
) -> Result<SnapshotManifest, SoldrError> {
    let file = soldr_platform::fs::page_cache::PageCacheFile::new(File::open(archive_path)?);
    let decoder = streaming::ZstdDecoder::new(file)?;
    let mut tar = streaming::TarArchive::new(decoder);
    let mut entries = tar.entries()?;

    let first = entries
        .next()
        .ok_or_else(|| SoldrError::Other("snapshot archive is empty".into()))??;
    let first_path = first.path()?.to_path_buf();
    if first_path != Path::new(MANIFEST_ENTRY_NAME) {
        return Err(SoldrError::Other(format!(
            "expected first snapshot archive entry to be {MANIFEST_ENTRY_NAME}, found {}",
            first_path.display()
        )));
    }
    let mut manifest_bytes = Vec::new();
    let mut first = first;
    first.read_to_end(&mut manifest_bytes)?;
    let manifest: SnapshotManifest = serde_json::from_slice(&manifest_bytes)
        .map_err(|err| SoldrError::Other(format!("invalid snapshot-manifest.json: {err}")))?;
    if manifest.schema_version != SNAPSHOT_SCHEMA_VERSION {
        return Err(SoldrError::Other(format!(
            "unsupported snapshot manifest schema_version={}",
            manifest.schema_version
        )));
    }

    let final_base = bases_dir.join(&manifest.key_id);
    if final_base
        .join(ZCCACHE_SUBDIR)
        .join("snapshot.json")
        .is_file()
    {
        return Ok(manifest);
    }

    publish_immutable_dir(bases_dir, &manifest.key_id, |staging| {
        std::fs::write(staging.join(MANIFEST_ENTRY_NAME), &manifest_bytes)?;
        soldr_platform::fs::permissions::restore_mode(
            &staging.join(MANIFEST_ENTRY_NAME),
            Some(0o644),
        )?;
        for entry_res in entries {
            let mut entry = entry_res?;
            let rel = entry.path()?.to_path_buf();
            if is_unsafe_tar_path(&rel) {
                continue;
            }
            let dest = staging.join(&rel);
            let entry_type = entry.header().entry_type();
            if entry_type.is_dir() {
                std::fs::create_dir_all(&dest)?;
                continue;
            }
            if !entry_type.is_file() {
                continue;
            }
            let precise_mtime = extract_pax_mtime(&mut entry);
            let mode_bits = entry.header().mode().ok();
            if let Some(parent) = dest.parent() {
                std::fs::create_dir_all(parent)?;
            }
            let mut out = File::create(&dest)?;
            io::copy(&mut entry, &mut out)?;
            drop(out);
            soldr_platform::fs::permissions::restore_mode(
                &dest,
                mode_bits.map(|bits| (bits & 0o777) | 0o200),
            )?;
            if let Some(mtime) = precise_mtime {
                zccache::core::mtime::stamp_mtime(&dest, mtime)?;
            }
        }
        Ok(())
    })?;

    Ok(manifest)
}

fn extract_pax_mtime(
    entry: &mut streaming::TarEntry<'_, impl Read>,
) -> Option<zccache::core::mtime::FileTime> {
    let extensions = entry.pax_extensions().ok()??;
    for ext in extensions.flatten() {
        if ext.key().ok()? != "mtime" {
            continue;
        }
        let raw = ext.value().ok()?;
        let (secs, frac) = raw.split_once('.').unwrap_or((raw, ""));
        let secs = secs.parse::<i64>().ok()?;
        let mut nanos = frac.as_bytes().iter().take(9).try_fold(0u32, |acc, b| {
            b.is_ascii_digit()
                .then_some(acc.saturating_mul(10).saturating_add((b - b'0') as u32))
        })?;
        for _ in frac.len().min(9)..9 {
            nanos = nanos.saturating_mul(10);
        }
        return Some(zccache::core::mtime::FileTime::from_unix_time(secs, nanos));
    }
    None
}

fn is_unsafe_tar_path(path: &Path) -> bool {
    if path.as_os_str().is_empty() || path.is_absolute() {
        return true;
    }
    path.components().any(|c| {
        matches!(
            c,
            Component::ParentDir | Component::RootDir | Component::Prefix(_)
        )
    })
}

struct WorkspaceIdentity {
    repo: String,
    branch: String,
    commit_sha: String,
    parent_shas: Vec<String>,
    tree_hash: String,
    toolchain_hash: String,
    target_triple: crate::core::TargetSpec,
    lockfile_hash: String,
    compat_key: String,
}

async fn workspace_identity(workspace: &Path) -> WorkspaceIdentity {
    let (repo_opt, branch_opt, head) = kernal_api::rt::tokio::join!(
        origin_url(workspace),
        current_branch_name(workspace),
        head_commit_and_tree(workspace),
    );
    let repo = repo_opt.unwrap_or_else(|| workspace.to_string_lossy().into_owned());
    let branch = branch_opt.unwrap_or_default();
    let (commit_sha, tree_hash, parent_shas) = match head {
        Some(info) => (info.commit_sha, info.tree_hash, info.parent_shas),
        None => (String::new(), String::new(), Vec::new()),
    };
    let target_triple = TargetTriple::detect_in_dir(workspace)
        .map(crate::core::TargetSpec::from)
        .unwrap_or_else(|_| crate::core::TargetSpec::from_stored("unknown"));
    let toolchain_hash = compute_toolchain_hash(workspace);
    let lockfile_hash = compute_lockfile_hash(workspace);
    let zccache_compat = backend::compatibility();
    let compat_key = compute_compat_key(
        &toolchain_hash,
        &target_triple,
        &zccache_compat,
        zccache::core::VERSION,
    );
    WorkspaceIdentity {
        repo,
        branch,
        commit_sha,
        parent_shas,
        tree_hash,
        toolchain_hash,
        target_triple,
        lockfile_hash,
        compat_key,
    }
}

fn resolve_workspace(workspace: Option<PathBuf>) -> Result<PathBuf, SoldrError> {
    match workspace {
        Some(path) => Ok(path),
        None => Ok(std::env::current_dir()?),
    }
}

fn compute_toolchain_hash(workspace: &Path) -> String {
    let mut hasher = Sha256Hasher::new();
    hasher.update(b"soldr-snapshot-toolchain-v1\n");
    if let Ok(manifest) = read_rust_toolchain_manifest(workspace) {
        if let Some(channel) = manifest.channel {
            hasher.update(b"channel=");
            hasher.update(channel.as_bytes());
            hasher.update(b"\n");
        }
    }
    let rustc =
        probe_toolchain_binary("rustc", Some(workspace)).unwrap_or_else(|| PathBuf::from("rustc"));
    if let Ok(out) = soldr_platform::wait::output_for(
        std::process::Command::new(rustc).arg("-V"),
        soldr_platform::wait::PROBE,
    ) {
        if out.status.success() {
            hasher.update(&out.stdout);
        }
    }
    hex_lower(hasher.finalize().as_bytes())
}

fn compute_lockfile_hash(workspace: &Path) -> String {
    let lock = workspace.join("Cargo.lock");
    match std::fs::read(&lock) {
        Ok(bytes) => {
            let mut hasher = Sha256Hasher::new();
            hasher.update(&bytes);
            hex_lower(hasher.finalize().as_bytes())
        }
        Err(_) => String::new(),
    }
}

fn compute_compat_key(
    toolchain_hash: &str,
    target_triple: &str,
    zccache_compat: &str,
    zccache_version: &str,
) -> String {
    let mut hasher = Sha256Hasher::new();
    hasher.update(b"soldr-snapshot-compat-v1\n");
    hasher.update(toolchain_hash.as_bytes());
    hasher.update(b"\n");
    hasher.update(target_triple.as_bytes());
    hasher.update(b"\n");
    hasher.update(zccache_compat.as_bytes());
    hasher.update(b"\n");
    hasher.update(zccache_version.as_bytes());
    hasher.update(b"\n");
    hex_lower(hasher.finalize().as_bytes())
}

fn compute_key_id(
    repo: &str,
    commit_sha: &str,
    tree_hash: &str,
    compat_key: &str,
    index_digest: &str,
) -> String {
    let mut hasher = Sha256Hasher::new();
    hasher.update(b"soldr-snapshot-key-v1\n");
    hasher.update(repo.as_bytes());
    hasher.update(b"\n");
    hasher.update(commit_sha.as_bytes());
    hasher.update(b"\n");
    hasher.update(tree_hash.as_bytes());
    hasher.update(b"\n");
    hasher.update(compat_key.as_bytes());
    hasher.update(b"\n");
    hasher.update(index_digest.as_bytes());
    hasher.update(b"\n");
    hex_lower(hasher.finalize().as_bytes())
}

fn current_unix_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_millis() as u64)
        .unwrap_or(0)
}
