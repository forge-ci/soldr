//! Filesystem, Btrfs subvolume, and streaming manifest I/O for attestation
//! base snapshots (soldr#4498, soldr#5835).

use std::collections::BTreeMap;
use std::fs;
use std::io::{self, BufReader, Read as _, Write as _};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};

use kernal_api::hash::Sha256Hasher;
use serde::Serialize;

use super::types::{
    ClassifiedTreeRoot, DeltaLayerMarker, ManifestEntry, RealizedSnapshotBackend,
    RequestedSnapshotBackend, Sha256Hex, SnapshotKeyId, TreeCopyPolicy, TreeDeletedProof,
    TreeMaterializeOutcome, DELTA_LAYER_MARKER,
};

const STREAM_HASH_BUF_BYTES: usize = 64 * 1024;
static BTRFS_STAGE_SEQ: AtomicU64 = AtomicU64::new(0);

pub(super) fn write_json_atomic(path: &Path, value: &impl Serialize) -> io::Result<()> {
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

/// Stream-hash a single regular file using a 64 KiB buffered reader without
/// loading the whole artifact into memory.
pub(super) fn hash_file_streaming(path: &Path) -> io::Result<(u64, Sha256Hex)> {
    let file = fs::File::open(path)?;
    let mut reader = BufReader::with_capacity(STREAM_HASH_BUF_BYTES, file);
    let mut hasher = Sha256Hasher::new();
    let mut buf = [0u8; STREAM_HASH_BUF_BYTES];
    let mut total = 0u64;
    loop {
        let n = reader.read(&mut buf)?;
        if n == 0 {
            break;
        }
        hasher.update(&buf[..n]);
        total = total.saturating_add(n as u64);
    }
    let digest = Sha256Hex::from_bytes(*hasher.finalize().as_bytes());
    Ok((total, digest))
}

/// Build a content manifest for `root`, streaming every regular file through a
/// fixed-size buffer (never `fs::read`ing whole artifacts into RAM) and
/// omitting [`DELTA_LAYER_MARKER`].
pub(super) fn scan_tree_manifest(root: &Path) -> io::Result<BTreeMap<String, ManifestEntry>> {
    let mut manifest = BTreeMap::new();
    for entry in kernal_api::fs::DirectoryWalk::new(root.to_path_buf())
        .parallelism(kernal_api::fs::DirectoryWalkParallelism::Sequential)
        .walk()
    {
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
        let (size, sha256) = hash_file_streaming(&abs)?;
        manifest.insert(rel_str, ManifestEntry { size, sha256 });
    }
    Ok(manifest)
}

async fn btrfs_create_snapshot(
    src: &Path,
    dest: &Path,
    mode: crate::cache_lib::tools::btrfs::BtrfsSnapshotMode,
) -> Result<(), crate::cache_lib::tools::btrfs::BtrfsError> {
    use crate::cache_lib::tools::btrfs::{BtrfsOptions, BtrfsTool};
    BtrfsTool::new(BtrfsOptions::default())
        .create_snapshot(src, dest, mode)
        .await
}

async fn btrfs_delete_subvolume(
    path: &Path,
) -> Result<(), crate::cache_lib::tools::btrfs::BtrfsError> {
    use crate::cache_lib::tools::btrfs::{BtrfsOptions, BtrfsTool};
    BtrfsTool::new(BtrfsOptions::default())
        .delete_subvolume(path)
        .await
}

async fn btrfs_is_subvolume(path: &Path) -> bool {
    use crate::cache_lib::tools::btrfs::{BtrfsOptions, BtrfsTool};
    BtrfsTool::new(BtrfsOptions::default())
        .show_subvolume(path)
        .await
        .is_ok()
}

/// Probe `path` before deletion so Btrfs subvolumes are never handed to
/// `remove_dir_all_exclusive` (ADV1-07, ADV1-10).
pub(super) async fn classify_tree_root(
    path: &Path,
    stored_hint: Option<RealizedSnapshotBackend>,
) -> ClassifiedTreeRoot {
    let Ok(meta) = fs::symlink_metadata(path) else {
        return ClassifiedTreeRoot::Absent;
    };
    if !meta.is_dir() {
        return ClassifiedTreeRoot::SingleFile;
    }
    if stored_hint == Some(RealizedSnapshotBackend::Btrfs) {
        return ClassifiedTreeRoot::BtrfsSubvolume;
    }
    let marker_path = path.join(DELTA_LAYER_MARKER);
    if marker_path.is_file() {
        if let Ok(bytes) = fs::read(&marker_path) {
            if let Ok(marker) = serde_json::from_slice::<DeltaLayerMarker>(&bytes) {
                if marker.backend == RealizedSnapshotBackend::Btrfs {
                    return ClassifiedTreeRoot::BtrfsSubvolume;
                }
            }
        }
    }
    if btrfs_is_subvolume(path).await {
        return ClassifiedTreeRoot::BtrfsSubvolume;
    }
    ClassifiedTreeRoot::PlainDirectory
}

/// Delete a classified tree root.
///
/// Confirmed Btrfs subvolumes MUST be deleted via `btrfs subvolume delete` and
/// propagate the structured `BtrfsError` on failure instead of falling through
/// to destructive `remove_dir_all_exclusive` (which leaves empty orphan
/// subvolumes or surfaces misleading `EROFS`, ADV1-10).
pub(super) async fn remove_tree_classified(
    path: &Path,
    kind: ClassifiedTreeRoot,
) -> io::Result<()> {
    match kind {
        ClassifiedTreeRoot::Absent => Ok(()),
        ClassifiedTreeRoot::SingleFile => fs::remove_file(path),
        ClassifiedTreeRoot::BtrfsSubvolume => btrfs_delete_subvolume(path).await.map_err(|err| {
            io::Error::other(format!(
                "btrfs subvolume delete failed for {}: {err}",
                path.display()
            ))
        }),
        ClassifiedTreeRoot::PlainDirectory => {
            let _ = set_tree_readonly(path, false);
            soldr_cache::cache_lib::artifact_lease::remove_dir_all_exclusive(path)
        }
    }
}

/// Delete a GC victim tree and mint a [`TreeDeletedProof`] ONLY after verifying
/// that the tree no longer exists on disk (ST-08, ADV1-10).
pub(super) async fn delete_victim_tree(
    key_id: &SnapshotKeyId,
    path: &Path,
    stored_backend: RealizedSnapshotBackend,
) -> io::Result<TreeDeletedProof> {
    let kind = classify_tree_root(path, Some(stored_backend)).await;
    remove_tree_classified(path, kind).await?;
    if fs::symlink_metadata(path).is_ok() {
        return Err(io::Error::other(format!(
            "snapshot tree still exists after deletion: {}",
            path.display()
        )));
    }
    Ok(TreeDeletedProof::mint_after_verified_absence(
        key_id.clone(),
    ))
}

pub(super) fn set_tree_readonly(root: &Path, readonly: bool) -> io::Result<()> {
    let mut dirs = Vec::new();
    for entry in kernal_api::fs::DirectoryWalk::new(root.to_path_buf())
        .parallelism(kernal_api::fs::DirectoryWalkParallelism::Sequential)
        .walk()
    {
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
    // Lock directories deepest-first; unlock shallowest-first so child entries
    // remain accessible.
    if readonly {
        dirs.sort_by_key(|d| std::cmp::Reverse(d.components().count()));
    } else {
        dirs.sort_by_key(|d| d.components().count());
    }
    for dir in dirs {
        let mut perms = fs::metadata(&dir)?.permissions();
        perms.set_readonly(readonly);
        fs::set_permissions(&dir, perms)?;
    }
    Ok(())
}

pub(super) fn copy_tree_with_policy(
    src: &Path,
    dest: &Path,
    policy: TreeCopyPolicy,
    skip_delta_marker: bool,
) -> io::Result<TreeMaterializeOutcome> {
    match policy {
        TreeCopyPolicy::ReflinkOrCopy => {
            let had_marker = skip_delta_marker && src.join(DELTA_LAYER_MARKER).is_file();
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
                    fs::remove_file(&marker)?;
                }
            }
            let effective_total = if had_marker {
                report.files_materialized.saturating_sub(1)
            } else {
                report.files_materialized
            };
            if effective_total == 0 {
                return Ok(TreeMaterializeOutcome::EmptyTree);
            }
            if report.files_copied == 0 && report.files_reflinked > 0 {
                Ok(TreeMaterializeOutcome::AllReflinked {
                    files: effective_total,
                })
            } else if report.files_reflinked == 0 {
                Ok(TreeMaterializeOutcome::AllCopied {
                    files: effective_total,
                })
            } else {
                Ok(TreeMaterializeOutcome::PartialReflink {
                    reflinked: report.files_reflinked,
                    copied: report.files_copied,
                })
            }
        }
        TreeCopyPolicy::CopyOnly => {
            fs::create_dir_all(dest)?;
            let mut copied = 0u64;
            for entry in kernal_api::fs::DirectoryWalk::new(src.to_path_buf())
                .parallelism(kernal_api::fs::DirectoryWalkParallelism::Sequential)
                .walk()
            {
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
                    copied = copied.saturating_add(1);
                }
            }
            if copied == 0 {
                Ok(TreeMaterializeOutcome::EmptyTree)
            } else {
                Ok(TreeMaterializeOutcome::AllCopied { files: copied })
            }
        }
    }
}

fn next_btrfs_staging_path(bases_dir: &Path, label: &str) -> PathBuf {
    let seq = BTRFS_STAGE_SEQ.fetch_add(1, Ordering::Relaxed);
    bases_dir.join(format!(
        ".staging-btrfs-{label}-{}-{seq}",
        std::process::id()
    ))
}

/// Snapshot `src` into a clean read-only Btrfs base at `bases_dir/<key_id>`.
///
/// - Never snapshots directly into an existing `dest` (which causes `btrfs`
///   to silently create a nested subvolume `dest/<basename(src)>`, ADV1-08).
/// - Cleanly freezes `delta-layer-1` target directories by taking a temporary
///   read-write snapshot, stripping `.soldr-delta-layer.json`, snapshotting
///   read-only from that clean tree, deleting the temporary RW snapshot, and
///   atomically renaming the RO snapshot into place.
async fn try_publish_btrfs_base(
    src: &Path,
    bases_dir: &Path,
    dest: &Path,
) -> Result<PathBuf, io::Error> {
    use crate::cache_lib::tools::btrfs::BtrfsSnapshotMode;

    fs::create_dir_all(bases_dir)?;
    if dest.is_dir() {
        return Ok(dest.to_path_buf());
    }

    let ro_stage = next_btrfs_staging_path(bases_dir, "ro");
    if src.join(DELTA_LAYER_MARKER).exists() {
        let rw_stage = next_btrfs_staging_path(bases_dir, "rw");
        btrfs_create_snapshot(src, &rw_stage, BtrfsSnapshotMode::ReadWrite)
            .await
            .map_err(|err| io::Error::other(format!("btrfs rw snapshot failed: {err}")))?;
        let strip_res = fs::remove_file(rw_stage.join(DELTA_LAYER_MARKER));
        if let Err(err) = strip_res {
            let _ = btrfs_delete_subvolume(&rw_stage).await;
            return Err(err);
        }
        let ro_res = btrfs_create_snapshot(&rw_stage, &ro_stage, BtrfsSnapshotMode::ReadOnly)
            .await
            .map_err(|err| io::Error::other(format!("btrfs ro snapshot failed: {err}")));
        let _ = btrfs_delete_subvolume(&rw_stage).await;
        ro_res?;
    } else {
        btrfs_create_snapshot(src, &ro_stage, BtrfsSnapshotMode::ReadOnly)
            .await
            .map_err(|err| io::Error::other(format!("btrfs ro snapshot failed: {err}")))?;
    }

    match kernal_api::platform::fs::replacement::rename_generation(&ro_stage, dest) {
        Ok(()) => Ok(dest.to_path_buf()),
        Err(_) if dest.is_dir() => {
            let _ = btrfs_delete_subvolume(&ro_stage).await;
            Ok(dest.to_path_buf())
        }
        Err(err) => {
            let _ = btrfs_delete_subvolume(&ro_stage).await;
            Err(err)
        }
    }
}

fn volume_supports_reflink(src: &Path, dst: &Path) -> bool {
    crate::platform::fs::delivery_probe::probe_delivery_capability(src, dst)
        == crate::platform::fs::delivery_probe::DeliveryCapability::Reflink
}

pub(super) async fn materialize_immutable_base(
    src: &Path,
    bases_dir: &Path,
    key_id: &SnapshotKeyId,
    requested: RequestedSnapshotBackend,
) -> io::Result<(
    PathBuf,
    RealizedSnapshotBackend,
    BTreeMap<String, ManifestEntry>,
    u64,
)> {
    let manifest = scan_tree_manifest(src)?;
    let total_bytes: u64 = manifest.values().map(|e| e.size).sum();
    let dest = bases_dir.join(key_id.as_str());

    if matches!(
        requested,
        RequestedSnapshotBackend::Auto | RequestedSnapshotBackend::Btrfs
    ) {
        match try_publish_btrfs_base(src, bases_dir, &dest).await {
            Ok(published) => {
                return Ok((
                    published,
                    RealizedSnapshotBackend::Btrfs,
                    manifest,
                    total_bytes,
                ));
            }
            Err(err) if requested == RequestedSnapshotBackend::Btrfs => {
                return Err(io::Error::other(format!(
                    "btrfs backend explicitly requested, but btrfs subvolume snapshot failed: {err}"
                )));
            }
            Err(_) => {}
        }
    }

    let policy = match requested {
        RequestedSnapshotBackend::Auto | RequestedSnapshotBackend::Reflink => {
            TreeCopyPolicy::ReflinkOrCopy
        }
        RequestedSnapshotBackend::Copy | RequestedSnapshotBackend::Btrfs => {
            TreeCopyPolicy::CopyOnly
        }
    };

    let mut outcome = TreeMaterializeOutcome::EmptyTree;
    let mut empty_reflink_ok = false;
    let (published_dir, _publish_outcome) = crate::cache_lib::reflink_tree::publish_immutable_dir(
        bases_dir,
        key_id.as_str(),
        |staging| {
            let materialized = copy_tree_with_policy(src, staging, policy, true)?;
            if requested == RequestedSnapshotBackend::Reflink {
                match materialized {
                    TreeMaterializeOutcome::AllReflinked { .. } => {}
                    TreeMaterializeOutcome::EmptyTree => {
                        if volume_supports_reflink(src, staging) {
                            empty_reflink_ok = true;
                        } else {
                            return Err(io::Error::other(
                                "reflink backend explicitly requested, but volume does not support reflinks",
                            ));
                        }
                    }
                    TreeMaterializeOutcome::PartialReflink { .. }
                    | TreeMaterializeOutcome::AllCopied { .. } => {
                        return Err(io::Error::other(
                            "reflink backend explicitly requested, but volume does not support reflinks for all files",
                        ));
                    }
                }
            }
            outcome = materialized;
            Ok(())
        },
    )?;

    // Sealed base files stay writable 0644/0755 (never 0444) so copy-fallback
    // checkouts never inherit read-only bits while relying on immutable atomic
    // directory publication (#4707/#4708).
    let realized = match (requested, outcome) {
        (RequestedSnapshotBackend::Reflink, TreeMaterializeOutcome::AllReflinked { .. }) => {
            RealizedSnapshotBackend::Reflink
        }
        (RequestedSnapshotBackend::Reflink, TreeMaterializeOutcome::EmptyTree)
            if empty_reflink_ok =>
        {
            RealizedSnapshotBackend::Reflink
        }
        (RequestedSnapshotBackend::Auto, TreeMaterializeOutcome::AllReflinked { .. }) => {
            RealizedSnapshotBackend::Reflink
        }
        _ => RealizedSnapshotBackend::Copy,
    };
    Ok((published_dir, realized, manifest, total_bytes))
}

/// Materialize a writable `delta-layer-1` checkout at `dest_dir`.
///
/// - Creates `dest_dir.parent()` before Btrfs snapshotting (ADV1-09).
/// - Fails if `dest_dir` already exists, preventing silent nested subvolume
///   creation (`dest_dir/<basename(base_dir)>`).
/// - Forbids silent downgrade when `requested` is explicitly `Btrfs` or
///   `Reflink` (ST-08, ADV1-09).
pub(super) async fn materialize_writable_delta(
    base_dir: &Path,
    dest_dir: &Path,
    base_backend: RealizedSnapshotBackend,
    requested: RequestedSnapshotBackend,
) -> io::Result<RealizedSnapshotBackend> {
    use crate::cache_lib::tools::btrfs::BtrfsSnapshotMode;

    if fs::symlink_metadata(dest_dir).is_ok() {
        return Err(io::Error::new(
            io::ErrorKind::AlreadyExists,
            format!(
                "refusing to materialize delta into already-existing destination (would nest subvolumes): {}",
                dest_dir.display()
            ),
        ));
    }
    if let Some(parent) = dest_dir.parent().filter(|p| !p.as_os_str().is_empty()) {
        fs::create_dir_all(parent)?;
    }

    match requested {
        RequestedSnapshotBackend::Btrfs => {
            if base_backend != RealizedSnapshotBackend::Btrfs {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidInput,
                    format!(
                        "btrfs backend explicitly requested, but base snapshot uses `{base_backend}` backend"
                    ),
                ));
            }
            btrfs_create_snapshot(base_dir, dest_dir, BtrfsSnapshotMode::ReadWrite)
                .await
                .map_err(|err| {
                    io::Error::other(format!(
                        "btrfs backend explicitly requested, but writable snapshot failed: {err}"
                    ))
                })?;
            Ok(RealizedSnapshotBackend::Btrfs)
        }
        RequestedSnapshotBackend::Reflink => {
            let outcome =
                copy_tree_with_policy(base_dir, dest_dir, TreeCopyPolicy::ReflinkOrCopy, true)?;
            match outcome {
                TreeMaterializeOutcome::AllReflinked { .. } => Ok(RealizedSnapshotBackend::Reflink),
                TreeMaterializeOutcome::EmptyTree => {
                    if volume_supports_reflink(base_dir, dest_dir) {
                        Ok(RealizedSnapshotBackend::Reflink)
                    } else {
                        let _ =
                            remove_tree_classified(dest_dir, ClassifiedTreeRoot::PlainDirectory)
                                .await;
                        Err(io::Error::other(
                            "reflink backend explicitly requested, but volume does not support reflinks",
                        ))
                    }
                }
                TreeMaterializeOutcome::PartialReflink { .. }
                | TreeMaterializeOutcome::AllCopied { .. } => {
                    let _ =
                        remove_tree_classified(dest_dir, ClassifiedTreeRoot::PlainDirectory).await;
                    Err(io::Error::other(
                        "reflink backend explicitly requested, but volume does not support reflinks for all files",
                    ))
                }
            }
        }
        RequestedSnapshotBackend::Auto => {
            if base_backend == RealizedSnapshotBackend::Btrfs
                && btrfs_create_snapshot(base_dir, dest_dir, BtrfsSnapshotMode::ReadWrite)
                    .await
                    .is_ok()
            {
                return Ok(RealizedSnapshotBackend::Btrfs);
            }
            let outcome =
                copy_tree_with_policy(base_dir, dest_dir, TreeCopyPolicy::ReflinkOrCopy, true)?;
            Ok(match outcome {
                TreeMaterializeOutcome::AllReflinked { .. } => RealizedSnapshotBackend::Reflink,
                TreeMaterializeOutcome::PartialReflink { .. }
                | TreeMaterializeOutcome::AllCopied { .. }
                | TreeMaterializeOutcome::EmptyTree => RealizedSnapshotBackend::Copy,
            })
        }
        RequestedSnapshotBackend::Copy => {
            let _ = copy_tree_with_policy(base_dir, dest_dir, TreeCopyPolicy::CopyOnly, true)?;
            Ok(RealizedSnapshotBackend::Copy)
        }
    }
}
