//! Atomic artifact writes: tmp-then-rename and error enrichment. The
//! replace mechanics (including the Windows AV-scanner retry ladder) live
//! behind `crate::platform::fs::replace`.

use super::*;

/// Keeps a pre-existing digest sidecar intact if this publish attempt fails.
struct DigestSidecarGuard {
    previous: Option<Vec<u8>>,
    published: Option<std::fs::File>,
}
impl DigestSidecarGuard {
    fn for_blob(blob_path: &Path) -> std::io::Result<Self> {
        let path = zccache_artifact::blob_digest::sidecar_path(blob_path);
        let previous = match std::fs::read(path) {
            Ok(bytes) => Some(bytes),
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => None,
            Err(error) => return Err(error),
        };
        Ok(Self {
            previous,
            published: None,
        })
    }
    fn write_for(&mut self, hash_source: &Path, named_as: &Path) -> std::io::Result<()> {
        self.published = Some(
            super::link_registry::write_authoritative_blob_digest_for_pinned(
                hash_source,
                named_as,
            )?,
        );
        Ok(())
    }
    fn defer_rollback(&mut self, blob_path: &Path) {
        if let Some(published) = self.published.take() {
            queue_digest_rollback(blob_path, published, self.previous.take());
        }
    }
}

pub(in crate::daemon::server) fn persist_artifact_output(
    cache_path: &Path,
    payload: &[u8],
) -> std::io::Result<()> {
    if let Some(parent) = cache_path.parent() {
        std::fs::create_dir_all(parent).map_err(|e| enrich_persist_err(e, None, cache_path))?;
    }
    let (temporary, destination) =
        OutputDestination::fresh_temporary(cache_path.parent().unwrap_or_else(|| Path::new(".")))?;
    let tmp_path: &Path = temporary.as_ref();
    let mut digest = DigestSidecarGuard::for_blob(cache_path)
        .map_err(|e| enrich_persist_err(e, None, cache_path))?;
    let result = (|| {
        std::fs::write(tmp_path, payload)?;
        crate::platform::fs::permissions::set_cache_blob_sealed(tmp_path, readonly_enabled())?;
        // Write the digest sidecar for cache_path's *final* name while the
        // bytes are still private at tmp_path, so the rename that publishes
        // the blob is the last fallible step. Writing the digest *after*
        // the rename (the prior order) could leave a published, digest-less
        // blob behind if this write failed — which verify_registered_blob
        // would later evict as unverifiable even though it was never
        // tampered with (issue #1042).
        digest.write_for(tmp_path, cache_path)?;
        replace_artifact_cache_file(tmp_path, cache_path)
    })();
    if let Err(e) = result {
        let _ = crate::platform::fs::permissions::make_writable(tmp_path);
        let _ = destination.unlink();
        digest.defer_rollback(cache_path);
        return Err(enrich_persist_err(e, None, cache_path));
    }
    Ok(())
}

// Issue #728: failed cache writes used to surface as a bare io::Error with no
// path context, leaving us unable to tell whether the source file vanished
// mid-flight (TOCTOU against ninja), whether the destination dir was wrong,
// or whether Defender quarantined the file. The error returned from
// `persist_artifact_file` / `persist_artifact_output` now embeds:
//   src=, dst=, errno=, src_exists_now=, src_size_now=
// so the WARN at the call site can distinguish those cases without plumbing
// extra fields through.
//
// Pass `src = None` for payload writes (the bytes came from RAM — there is
// no source file to stat). The `src_exists_now=` / `src_size_now=` fields
// are then omitted.
pub(in crate::daemon::server) fn enrich_persist_err(
    orig: std::io::Error,
    src: Option<&Path>,
    dst: &Path,
) -> std::io::Error {
    let errno = orig.raw_os_error();
    let kind = orig.kind();
    let mut msg = String::new();
    if let Some(src) = src {
        use std::fmt::Write as _;
        let (exists_now, size_now) = match std::fs::metadata(src) {
            Ok(meta) => (true, Some(meta.len())),
            Err(_) => (false, None),
        };
        let _ = write!(msg, "src={}", src.display());
        let _ = write!(msg, " src_exists_now={exists_now}");
        match size_now {
            Some(size) => {
                let _ = write!(msg, " src_size_now={size}");
            }
            None => {
                let _ = write!(msg, " src_size_now=?");
            }
        }
        msg.push(' ');
    }
    use std::fmt::Write as _;
    let _ = write!(msg, "dst={}", dst.display());
    let _ = write!(msg, " errno={errno:?}");
    let _ = write!(msg, ": {orig}");
    std::io::Error::new(kind, msg)
}

/// Persist artifact payloads when the daemon already has them on disk — typical
/// for the rustc multi-compile miss path where the compiler just wrote outputs
/// to `target/.../<name>` and the daemon would otherwise `std::fs::read` them
/// into RAM before writing them back to the cache.
///
/// Each cache file is created via `persist_artifact_file` — `std::fs::hard_link`
/// with a same-volume requirement and a copy fallback for cross-volume cases.
/// Net effect on the cold-write path: one disk write per output instead of two,
/// halving the per-file overhead Defender real-time scanning pays on Windows.
///
/// Pack mode (`ZCCACHE_PACK_ARTIFACTS=1`) still needs the bytes contiguous, so
/// it materialises each path via `std::fs::read` and falls through to the
/// existing `persist_artifact_output`. The hardlink win only applies when pack
/// mode is off (the default).
pub(in crate::daemon::server) fn persist_artifact_paths(
    artifact_dir: &Path,
    key_hex: &str,
    sources: &[NormalizedPath],
    mode: MaterializationMode,
) -> std::io::Result<()> {
    persist_artifact_paths_with_stats(artifact_dir, key_hex, sources, mode).map(|_| ())
}

/// Same as `persist_artifact_paths`, plus aggregate hardlink/copy/copy-bytes
/// stats summed across every source. Lets the rustc miss path use the same
/// serial-vs-rayon threshold without re-implementing the loop. Pack mode
/// returns default stats — its single packed write doesn't yield per-source
/// hardlink/copy attribution.
pub(in crate::daemon::server) fn persist_artifact_paths_with_stats(
    artifact_dir: &Path,
    key_hex: &str,
    sources: &[NormalizedPath],
    mode: MaterializationMode,
) -> std::io::Result<PersistArtifactFileStats> {
    if staged_artifacts_enabled() && staged_key_supported(key_hex) && !pack_mode_enabled() {
        let stats = persist_staged_artifact_paths_with_mode(artifact_dir, key_hex, sources, mode)?;
        return Ok(PersistArtifactFileStats {
            reflink_count: stats.reflink_count,
            hardlink_count: 0,
            copy_count: stats.copy_count,
            copy_bytes: stats.copy_bytes,
            staged: true,
            staged_hash_ns: stats.staged_hash_ns,
            staged_publication_ns: stats.staged_publication_ns,
        });
    }
    if pack_mode_enabled() {
        let bytes: Vec<Arc<Vec<u8>>> = sources
            .iter()
            .map(|p| std::fs::read(p.as_path()).map(Arc::new))
            .collect::<std::io::Result<_>>()?;
        let pack = build_pack(&bytes);
        persist_artifact_output(&pack_path_for(artifact_dir, key_hex), &pack)?;
        return Ok(PersistArtifactFileStats::default());
    }
    if sources.len() < PAR_WRITE_THRESHOLD {
        let mut stats = PersistArtifactFileStats::default();
        for (i, source) in sources.iter().enumerate() {
            let cache_path = legacy_artifact_path(
                artifact_dir,
                key_hex,
                i,
                LegacyPathPurpose::LegacyWrite,
                "artifact_io::persist_artifact_paths_with_stats:inline",
            );
            let one = persist_artifact_file(&cache_path, source.as_path(), mode)?;
            stats.hardlink_count += one.hardlink_count;
            stats.copy_count += one.copy_count;
            stats.copy_bytes += one.copy_bytes;
        }
        return Ok(stats);
    }
    use rayon::prelude::*;
    sources
        .par_iter()
        .enumerate()
        .map(|(i, source)| {
            let cache_path = legacy_artifact_path(
                artifact_dir,
                key_hex,
                i,
                LegacyPathPurpose::LegacyWrite,
                "artifact_io::persist_artifact_paths_with_stats:parallel",
            );
            persist_artifact_file(&cache_path, source.as_path(), mode)
        })
        .reduce(
            || Ok(PersistArtifactFileStats::default()),
            |a, b| match (a, b) {
                (Ok(x), Ok(y)) => Ok(PersistArtifactFileStats {
                    reflink_count: x.reflink_count + y.reflink_count,
                    hardlink_count: x.hardlink_count + y.hardlink_count,
                    copy_count: x.copy_count + y.copy_count,
                    copy_bytes: x.copy_bytes + y.copy_bytes,
                    staged: x.staged || y.staged,
                    staged_hash_ns: x.staged_hash_ns + y.staged_hash_ns,
                    staged_publication_ns: x.staged_publication_ns + y.staged_publication_ns,
                }),
                (Err(e), _) | (_, Err(e)) => Err(e),
            },
        )
}

#[derive(Clone, Copy, Debug, Default)]
pub(in crate::daemon::server) struct PersistArtifactFileStats {
    pub(in crate::daemon::server) reflink_count: u64,
    pub(in crate::daemon::server) hardlink_count: u64,
    pub(in crate::daemon::server) copy_count: u64,
    pub(in crate::daemon::server) copy_bytes: u64,
    pub(in crate::daemon::server) staged: bool,
    pub(in crate::daemon::server) staged_hash_ns: u64,
    pub(in crate::daemon::server) staged_publication_ns: u64,
}

/// Tracks whether `tmp_path` in `persist_artifact_file` is an independent
/// inode or shares `source_path`'s inode via `hard_link` (`Adv-2-13`).
/// Error cleanup must never call `make_writable(tmp_path)` when `SharedHardlink`
/// because that mutates the live `source_path`'s permissions.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum TempBlobOwnership {
    Independent,
    SharedHardlink,
}

pub(in crate::daemon::server) fn persist_artifact_file(
    cache_path: &Path,
    source_path: &Path,
    mode: MaterializationMode,
) -> std::io::Result<PersistArtifactFileStats> {
    if let Some(parent) = cache_path.parent() {
        std::fs::create_dir_all(parent)
            .map_err(|e| enrich_persist_err(e, Some(source_path), cache_path))?;
    }

    let (temporary, destination) =
        OutputDestination::fresh_temporary(cache_path.parent().unwrap_or_else(|| Path::new(".")))?;
    let tmp_path: &Path = temporary.as_ref();
    let mut digest = DigestSidecarGuard::for_blob(cache_path)
        .map_err(|e| enrich_persist_err(e, Some(source_path), cache_path))?;
    // soldr#4382 / Adv-2-07: never hardlink a source living inside a Cargo
    // `target/` tree (including build-script `build/*/out/*.o`), even on the
    // legacy store fallback path.
    let effective_mode = for_non_rustc_output_path(mode, source_path);
    let store_plan = plan_store_tiers(effective_mode);
    // Adv-2-01: consult mount-cached fs_caps before trying FICLONE so ext4
    // performs zero doomed per-file reflink syscalls. COPY skips probing.
    let can_try_reflink = store_plan.reflink && fs_caps_raw(source_path, tmp_path).reflink;
    // Reflink and hardlink both require an absent destination. The unique
    // TempPath continues to own this name throughout all attempts.
    destination.unlink()?;
    let mut temp_ownership = TempBlobOwnership::Independent;
    let result = (|| {
        if can_try_reflink {
            match kernal_api::platform::fs::reflink_file(source_path, tmp_path) {
                Ok(()) => {
                    crate::platform::fs::permissions::set_cache_blob_sealed(
                        tmp_path,
                        readonly_enabled(),
                    )?;
                    digest.write_for(tmp_path, cache_path)?;
                    replace_artifact_cache_file(tmp_path, cache_path)?;
                    return Ok(PersistArtifactFileStats {
                        reflink_count: 1,
                        ..PersistArtifactFileStats::default()
                    });
                }
                Err(error) => {
                    if crate::core::config::classify_reflink_error(&error)
                        == crate::core::config::ReflinkErrorClass::FileIneligibleOrTransient
                        && (error.kind() == std::io::ErrorKind::InvalidInput
                            || error.raw_os_error() == Some(22))
                    {
                        record_dir_reflink_ineligible(tmp_path.parent());
                    }
                }
            }
        }
        // A failed reflink attempt may have left a partial tmp file behind
        // (platform-dependent); clear it defensively before the next tier,
        // since std::fs::hard_link fails if the destination already exists.
        let _ = destination.unlink();
        if store_plan.hardlink && std::fs::hard_link(source_path, tmp_path).is_ok() {
            // The hardlink shares the compiler output's inode. Changing its
            // permissions through `tmp_path` (including on error cleanup!)
            // would mutate the still-live `source_path` inode (`Adv-2-13`).
            temp_ownership = TempBlobOwnership::SharedHardlink;
            digest.write_for(tmp_path, cache_path)?;
            replace_artifact_cache_file(tmp_path, cache_path)?;
            return Ok(PersistArtifactFileStats {
                hardlink_count: 1,
                ..PersistArtifactFileStats::default()
            });
        }
        // The byte-copy tier creates its destination exclusively; clear any
        // leftover temporary (e.g. from a crashed store) first.
        let _ = destination.unlink();
        // Adv-2-03: pass explicit CopyExtentPolicy so COPY uses kernel
        // copy_file_range on ext4/non-CoW mounts instead of 256 KiB byte_copy.
        let copy_policy = if effective_mode == MaterializationMode::Copy {
            copy_extent_policy_without_probing(source_path, tmp_path)
        } else {
            crate::core::config::CopyExtentPolicy::KernelCopyFileRange
        };
        let copy_bytes =
            effective_mode.copy_file_with_policy(source_path, tmp_path, copy_policy)?;
        crate::platform::fs::permissions::set_cache_blob_sealed(tmp_path, readonly_enabled())?;
        digest.write_for(tmp_path, cache_path)?;
        replace_artifact_cache_file(tmp_path, cache_path)?;
        Ok(PersistArtifactFileStats {
            copy_count: 1,
            copy_bytes,
            ..PersistArtifactFileStats::default()
        })
    })();
    match result {
        Ok(stats) => Ok(stats),
        Err(e) => {
            if temp_ownership == TempBlobOwnership::Independent {
                let _ = crate::platform::fs::permissions::make_writable(tmp_path);
            }
            let _ = destination.unlink();
            digest.defer_rollback(cache_path);
            Err(enrich_persist_err(e, Some(source_path), cache_path))
        }
    }
}

/// Replaces the cached blob with `tmp_path`'s bytes, keeping the hardlink
/// registry consistent: if the destination was a registered blob, its
/// registration is dropped only after the replacement succeeded. The
/// platform owns the swap semantics (`replace_with_delete_fallback` — the
/// Windows AV-scan retry ladder with delete-then-rename fallback).
pub(in crate::daemon::server) fn replace_artifact_cache_file(
    tmp_path: &Path,
    cache_path: &Path,
) -> std::io::Result<()> {
    let replaced = registered_blob_id(cache_path);
    let result = crate::platform::fs::replace::replace_with_delete_fallback(tmp_path, cache_path);
    if result.is_ok() {
        if let Some(id) = replaced {
            unregister_blob_id(id);
        }
    }
    result
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Adv-2-07 / #4382: legacy store path must never hardlink a Cargo
    /// build-script C/C++ object living inside `target/.../build/*/out/`.
    #[test]
    fn persist_artifact_file_never_hardlinks_cargo_build_script_target_outputs() {
        let dir = tempfile::tempdir().unwrap();
        let src = dir
            .path()
            .join("target/debug/build/ring-deadbeef/out/aes.o");
        std::fs::create_dir_all(src.parent().unwrap()).unwrap();
        std::fs::write(&src, b"compiled c object bytes").unwrap();

        for mode in [
            for_non_rustc_outputs(MaterializationMode::Auto),
            MaterializationMode::Link,
            MaterializationMode::ReflinkOrLinkOrCopy,
        ] {
            let cache = dir.path().join(format!("cache/blob_{mode:?}"));
            let stats = persist_artifact_file(&cache, &src, mode).unwrap();
            assert_eq!(
                stats.hardlink_count, 0,
                "Adv-2-07: persist_artifact_file must not hardlink Cargo target output under {mode}"
            );
            assert!(
                !crate::platform::fs::identity::same_file(&src, &cache).unwrap(),
                "Cargo target output must never share the cache blob inode"
            );
        }
    }

    /// Adv-2-13: if `persist_artifact_file` hardlinks `source_path` -> `tmp_path`
    /// and a later step (e.g. `replace_artifact_cache_file` into a directory
    /// destination) fails, error cleanup must NOT call `make_writable(tmp_path)`
    /// and mutate the live `source_path`'s permissions.
    #[cfg(unix)]
    #[test]
    fn persist_artifact_file_error_cleanup_preserves_hardlinked_source_permissions() {
        use std::os::unix::fs::PermissionsExt;

        let dir = tempfile::tempdir().unwrap();
        let src = dir.path().join("standalone.o");
        std::fs::write(&src, b"standalone object").unwrap();
        // Mark source read-only (0o444) so any stray `make_writable(tmp_path)`
        // through the shared hardlink inode is immediately observable.
        std::fs::set_permissions(&src, std::fs::Permissions::from_mode(0o444)).unwrap();

        // Make `cache_path` an existing non-empty directory so `replace_artifact_cache_file`
        // fails AFTER `std::fs::hard_link(src, tmp_path)` succeeds.
        let cache = dir.path().join("cache_dir_collision");
        std::fs::create_dir_all(cache.join("nested")).unwrap();

        let result = persist_artifact_file(&cache, &src, MaterializationMode::Link);
        assert!(result.is_err());

        let mode_after = std::fs::metadata(&src).unwrap().permissions().mode() & 0o777;
        assert_eq!(
            mode_after, 0o444,
            "Adv-2-13: failed hardlink store must not mutate source_path permissions (got {mode_after:o})"
        );
        std::fs::set_permissions(&src, std::fs::Permissions::from_mode(0o644)).unwrap();
    }
}
