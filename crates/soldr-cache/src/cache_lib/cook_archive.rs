//! tar + zstd packer for cross-repo `soldr cook` artifacts (issue
//! #577, meta #579).
//!
//! Layout of `~/.soldr/cache/cook/`:
//!
//! ```text
//! <sha256>.tar.zst              # content-addressed cook artifact
//! .tmp/<rand>.tar.zst           # in-progress write (rename-on-finish)
//! ```
//!
//! This module is **purely a packer**. It is unrelated to the
//! `cache_lib::save` archive transport — `save.rs` keeps its
//! `DEFAULT_ZSTD_LEVEL = 3` for the short-lived save/load round-trip,
//! and cook artifacts default to level 3. `SOLDR_ZSTD_LEVEL` overrides
//! the level. Cook uses the long window from level 10 up.
//!
//! The packer never reads or writes `cook_index_v2` itself — the
//! cargo-front-door pre-flight hydrate looks up entries via the daemon,
//! and `soldr cook` calls `CookRecord` after this packer returns the
//! resolved sha256.

use crate::cache_lib::target_registry::RegistryError;
use crate::core::hex_lower;
use kernal_api::archive::streaming;
use kernal_api::hash::Sha256Hasher;
use std::fs::File;
use std::io::{self, Read, Write};
use std::path::{Path, PathBuf};

/// Default zstd level for cross-repo cook artifacts (`SOLDR_ZSTD_LEVEL`
/// overrides it).
pub const COOK_ZSTD_LEVEL: i32 = crate::core::CookConfig::default_zstd_level();

/// `--long=27` window log enables zstd long-distance matching on the
/// 128 MiB window — large enough that a typical trimmed `target/`
/// tree compresses to a small fraction of its raw size.
pub const COOK_ZSTD_LONG_WINDOW: u32 = 27;

/// The long window (`COOK_ZSTD_LONG_WINDOW`) only pays at slow, high
/// levels; below this a fast level stays fast.
pub const COOK_LONG_WINDOW_MIN_LEVEL: i32 = 10;

/// The cook packer's level: `SOLDR_ZSTD_LEVEL` when set, else
/// [`COOK_ZSTD_LEVEL`].
pub fn cook_zstd_level_from(env: Option<i32>) -> i32 {
    crate::cache_lib::zstd_level::resolve_zstd_level(None, env, COOK_ZSTD_LEVEL)
}

/// Whether a cook archive at `level` uses the long window.
pub fn cook_uses_long_window(level: i32) -> bool {
    level >= COOK_LONG_WINDOW_MIN_LEVEL
}

/// Result of [`pack_cook_archive`]: the on-disk path and digest of
/// the new `<sha256>.tar.zst` artifact, together with the byte size
/// of the compressed file.
#[derive(Debug, Clone)]
pub struct PackedCookArchive {
    /// Absolute path to `<cook_cache_dir>/<sha256_hex>.tar.zst`.
    pub path: PathBuf,
    /// SHA-256 digest of the compressed bytes. Filename is the lower-
    /// case hex form of this; verifying the file == filename is the
    /// integrity check pre-flight hydration runs before extraction.
    pub sha256: [u8; 32],
    /// On-disk size of the compressed artifact.
    pub size_bytes: u64,
}

/// Resolve the `~/.soldr/cache/cook/` directory under the supplied
/// `paths`. Created lazily by [`pack_cook_archive`] but exposed
/// separately so pre-flight hydration can find existing artifacts without re-packing.
pub fn cook_cache_dir(paths: &crate::core::SoldrPaths) -> PathBuf {
    paths.cache.join("cook")
}

/// Construct the canonical `<sha256_hex>.tar.zst` path for an artifact
/// under `cook_cache_dir`. Useful for tests + for the daemon's
/// `Response::CookHit { path }` which mirrors this shape.
pub fn artifact_path_for_sha(cook_dir: &Path, sha256: &[u8; 32]) -> PathBuf {
    cook_dir.join(format!("{}.tar.zst", hex_lower(sha256)))
}

/// Construct the canonical unpacked sealed-base directory
/// `<cook_cache_dir>/unpacked/<sha256_hex>/` (soldr#4707).
pub fn unpacked_dir_for_sha(cook_dir: &Path, sha256: &[u8; 32]) -> PathBuf {
    cook_dir.join("unpacked").join(hex_lower(sha256))
}

/// Unpack `<sha256>.tar.zst` once into `<cook_dir>/unpacked/<sha256>/` via
/// atomic immutable publication (`publish_immutable_dir`), preserving exact
/// PAX nanosecond mtimes and writable `0644`/`0755` modes (soldr#4707).
#[expect(clippy::wildcard_enum_match_arm, reason = "baseline, soldr#5136")]
pub fn ensure_unpacked_cook_base(
    archive_path: &Path,
    cook_dir: &Path,
    sha256: &[u8; 32],
) -> Result<(PathBuf, crate::cache_lib::reflink_tree::PublishOutcome), RegistryError> {
    let unpacked_parent = cook_dir.join("unpacked");
    let sha_hex = hex_lower(sha256);
    crate::cache_lib::reflink_tree::publish_immutable_dir(&unpacked_parent, &sha_hex, |staging| {
        extract_skip_existing(archive_path, staging)
            .map(|_| ())
            .map_err(|err| match err {
                RegistryError::Io(io_err) => io_err,
                other => std::io::Error::other(other.to_string()),
            })
    })
    .map_err(RegistryError::Io)
}

/// Hydrate `dest_root` (`target/`) by unpacking `<sha256>.tar.zst` once into
/// `<cook_dir>/unpacked/<sha256>/` and parallel-reflinking (with regular-copy
/// fallback, never hardlinking) with `skip_existing = true` (soldr#4707).
///
/// Rewrites packed `OUT_DIR` / target prefixes in newly materialized
/// `run/{root-output,stdout,stderr,output}`, `build/*/{root-output,output}`,
/// `out/*.d`, `deps/*.d`, and `fingerprint/*.json` files without mutating the
/// sealed unpacked base or pre-existing destination files (soldr#5765).
pub fn hydrate_via_unpacked_reflink(
    archive_path: &Path,
    cook_dir: &Path,
    sha256: &[u8; 32],
    dest_root: &Path,
) -> Result<(PathBuf, ExtractReport), RegistryError> {
    let (base_dir, _outcome) = ensure_unpacked_cook_base(archive_path, cook_dir, sha256)?;
    let (packed_target_root, rewritable_rel_paths) =
        scan_unpacked_for_target_rewrite(&base_dir, dest_root);
    let report = crate::cache_lib::reflink_tree::materialize_tree_reflink_or_copy(
        &base_dir,
        dest_root,
        crate::cache_lib::reflink_tree::MaterializeOptions {
            skip_existing: true,
        },
    )?;
    if let Some(packed_prefix) = packed_target_root {
        let dest_norm =
            std::fs::canonicalize(dest_root).unwrap_or_else(|_| dest_root.to_path_buf());
        let dest_str = dest_norm.to_string_lossy();
        if packed_prefix != dest_str.as_ref() {
            for rel in rewritable_rel_paths {
                let dst_file = dest_root.join(&rel);
                if let Err(error) =
                    rewrite_hydrated_target_prefix(&dst_file, &packed_prefix, &dest_str)
                {
                    kernal_api::log::tracing::debug!(
                        path = %dst_file.display(),
                        error = %error,
                        "failed to rewrite hydrated cook target prefix"
                    );
                }
            }
        }
    }
    Ok((
        base_dir,
        ExtractReport {
            files_written: report.files_materialized,
            files_skipped: report.files_skipped,
            dirs_created: report.dirs_created,
        },
    ))
}

fn is_cook_rewritable_path(rel: &Path) -> bool {
    if rel.extension().and_then(|e| e.to_str()) == Some("d") {
        return true;
    }
    let file_name = rel.file_name().and_then(|n| n.to_str());
    if matches!(
        file_name,
        Some("root-output" | "stdout" | "stderr" | "output")
    ) {
        return true;
    }
    rel.extension()
        .and_then(|e| e.to_str())
        .is_some_and(|ext| ext.eq_ignore_ascii_case("json"))
        && rel
            .parent()
            .and_then(|p| p.file_name())
            .and_then(|n| n.to_str())
            == Some("fingerprint")
}

fn extract_target_prefix_from_root_output(rel: &Path, text: &str) -> Option<String> {
    let line = text.lines().map(str::trim).find(|l| !l.is_empty())?;
    let parent = rel.parent()?;
    let out_rel = if parent.file_name().and_then(|n| n.to_str()) == Some("run") {
        parent.parent()?.join("out")
    } else {
        parent.join("out")
    };
    let out_slash = out_rel.to_string_lossy().replace('\\', "/");
    for sep in ['/', '\\'] {
        let suffix = if sep == '/' {
            format!("/{out_slash}")
        } else {
            format!("\\{}", out_slash.replace('/', "\\"))
        };
        if let Some(prefix) = line.strip_suffix(&suffix) {
            if !prefix.is_empty() {
                return Some(prefix.to_owned());
            }
        }
    }
    None
}

fn extract_target_prefix_from_dep_info(rel: &Path, text: &str) -> Option<String> {
    let parent_rel = rel.parent()?;
    let parent_slash = parent_rel.to_string_lossy().replace('\\', "/");
    let markers = [
        format!("/{parent_slash}/"),
        format!("\\{}\\", parent_slash.replace('/', "\\")),
    ];
    for token in text.split_whitespace() {
        let trimmed = token.trim_end_matches(':');
        for marker in &markers {
            if let Some(idx) = trimmed.find(marker.as_str()) {
                if idx > 0 {
                    return Some(trimmed[..idx].to_owned());
                }
            }
        }
    }
    None
}

fn scan_unpacked_for_target_rewrite(
    base_dir: &Path,
    dest_root: &Path,
) -> (Option<String>, Vec<PathBuf>) {
    let mut from_root_output: Option<String> = None;
    let mut from_dep_info: Option<String> = None;
    let mut rewritable = Vec::new();
    for entry in kernal_api::fs::DirectoryWalk::new(base_dir.to_path_buf())
        .max_depth(7)
        .parallelism(kernal_api::fs::DirectoryWalkParallelism::Sequential)
        .walk()
    {
        let entry = match entry {
            Ok(entry) => entry,
            Err(error) => {
                kernal_api::log::tracing::debug!(
                    root = %base_dir.display(),
                    error = %error,
                    "skipping unreadable entry while scanning unpacked cook base for rewrite"
                );
                continue;
            }
        };
        if !entry.is_file() {
            continue;
        }
        let path = entry.into_path();
        let Ok(rel) = path.strip_prefix(base_dir).map(Path::to_path_buf) else {
            continue;
        };
        if !is_cook_rewritable_path(&rel) {
            continue;
        }
        if !dest_root.join(&rel).exists() {
            rewritable.push(rel.clone());
        }
        if from_root_output.is_none()
            && rel.file_name().and_then(|n| n.to_str()) == Some("root-output")
        {
            if let Ok(text) = std::fs::read_to_string(&path) {
                from_root_output = extract_target_prefix_from_root_output(&rel, &text);
            }
        } else if from_root_output.is_none()
            && from_dep_info.is_none()
            && rel.extension().and_then(|e| e.to_str()) == Some("d")
        {
            if let Ok(text) = std::fs::read_to_string(&path) {
                from_dep_info = extract_target_prefix_from_dep_info(&rel, &text);
            }
        }
    }
    (from_root_output.or(from_dep_info), rewritable)
}

fn rewrite_hydrated_target_prefix(
    dst_file: &Path,
    packed_prefix: &str,
    dest_prefix: &str,
) -> io::Result<()> {
    let meta = std::fs::metadata(dst_file)?;
    let src_mode = soldr_platform::fs::permissions::mode(dst_file);
    let src_mtime = meta
        .modified()
        .ok()
        .map(zccache::core::mtime::FileTime::from_system_time);
    let Ok(text) = std::fs::read_to_string(dst_file) else {
        return Ok(());
    };
    let mut updated = text.clone();
    if updated.contains(packed_prefix) {
        updated = updated.replace(packed_prefix, dest_prefix);
    }
    let is_json = dst_file
        .extension()
        .and_then(|e| e.to_str())
        .is_some_and(|e| e.eq_ignore_ascii_case("json"));
    if is_json && packed_prefix.contains('\\') {
        let escaped_from = packed_prefix.replace('\\', "\\\\");
        if updated.contains(&escaped_from) {
            let escaped_to = dest_prefix.replace('\\', "\\\\");
            updated = updated.replace(&escaped_from, &escaped_to);
        }
    }
    if updated == text {
        return Ok(());
    }
    let mut tmp_name = dst_file.file_name().unwrap_or_default().to_os_string();
    tmp_name.push(format!(".{}.cook-rewrite", std::process::id()));
    let tmp_path = dst_file.with_file_name(tmp_name);
    if let Err(err) = std::fs::write(&tmp_path, updated.as_bytes()) {
        let _ = std::fs::remove_file(&tmp_path);
        return Err(err);
    }
    let writable_mode = src_mode.map(|bits| (bits & 0o777) | 0o200);
    let _ = crate::platform::fs::permissions::restore_mode(&tmp_path, writable_mode);
    if let Some(mtime) = src_mtime {
        let _ = zccache::core::mtime::stamp_mtime(&tmp_path, mtime);
    }
    if let Err(err) = std::fs::rename(&tmp_path, dst_file) {
        let _ = std::fs::remove_file(&tmp_path);
        return Err(err);
    }
    Ok(())
}

/// Best-effort detection of the `CARGO_HOME` path recorded in dependency `.d`
/// files inside an unpacked cook base (soldr#4707).
///
/// Cargo embeds `<CARGO_HOME>/registry/src/...` paths in `.d` dep-info files;
/// hydrating an archive cooked under a different `CARGO_HOME` causes Cargo to
/// report `Dirty: the path to the source changed`.
pub fn detect_packed_cargo_home(unpacked_base: &Path) -> Option<PathBuf> {
    const MARKERS: [&str; 2] = ["/registry/src/", "\\registry\\src\\"];
    for entry in kernal_api::fs::DirectoryWalk::new(unpacked_base.to_path_buf())
        .max_depth(7)
        .parallelism(kernal_api::fs::DirectoryWalkParallelism::Sequential)
        .walk()
    {
        let entry = match entry {
            Ok(entry) => entry,
            Err(error) => {
                kernal_api::log::tracing::debug!(
                    root = %unpacked_base.display(),
                    error = %error,
                    "skipping unreadable entry while probing unpacked cook CARGO_HOME"
                );
                continue;
            }
        };
        if !entry.is_file() {
            continue;
        }
        let path = entry.into_path();
        if path.extension().and_then(|e| e.to_str()) != Some("d") {
            continue;
        }
        let Ok(text) = std::fs::read_to_string(&path) else {
            continue;
        };
        for token in text.split_whitespace() {
            let trimmed = token.trim_end_matches(':');
            for marker in MARKERS {
                if let Some(idx) = trimmed.find(marker) {
                    let prefix = &trimmed[..idx];
                    if !prefix.is_empty() {
                        return Some(PathBuf::from(prefix));
                    }
                }
            }
        }
    }
    None
}

/// Pack `source_dir` into `<cook_cache_dir>/<sha256>.tar.zst` using
/// tar + zstd at [`COOK_ZSTD_LEVEL`] with the
/// [`COOK_ZSTD_LONG_WINDOW`] window log. Writes go through
/// `<cook_cache_dir>/.tmp/<rand>.tar.zst` first so a crashed packer
/// never leaves a half-written `<sha256>.tar.zst` on disk.
///
/// `source_dir` is typically the trimmed `target/<profile>/` tree
/// (after `cargo chef cook` + `StripTargetOptions::cook()`). The
/// archive entries are recorded with paths *relative to* the
/// parent of `source_dir` — i.e. they start with the profile name
/// (`release/`, `debug/`, ...) so pre-flight hydration can extract straight into
/// `target/` without an extra rename.
///
/// Errors:
///  * I/O failures creating `.tmp/`, writing the temp file, computing
///    the sha256, or renaming into place.
///  * The source_dir not existing — returned as `RegistryError::Io`.
pub fn pack_cook_archive(
    source_dir: &Path,
    cook_dir: &Path,
) -> Result<PackedCookArchive, RegistryError> {
    let level = cook_zstd_level_from(crate::cache_lib::zstd_level::env_zstd_level());
    pack_cook_archive_at_level(source_dir, cook_dir, level)
}

/// [`pack_cook_archive`] at an explicit zstd `level`; the long window is
/// used only when [`cook_uses_long_window`].
pub fn pack_cook_archive_at_level(
    source_dir: &Path,
    cook_dir: &Path,
    level: i32,
) -> Result<PackedCookArchive, RegistryError> {
    if !source_dir.is_dir() {
        return Err(RegistryError::Io(std::io::Error::new(
            std::io::ErrorKind::NotFound,
            format!("cook archive source missing: {}", source_dir.display()),
        )));
    }

    let tmp_dir = cook_dir.join(".tmp");
    std::fs::create_dir_all(&tmp_dir)?;

    let nanos = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_nanos())
        .unwrap_or(0);
    let pid = std::process::id();
    let temp_path = tmp_dir.join(format!("cook-{pid}-{nanos}.tar.zst.tmp"));

    let output = CookArchiveWriter {
        file: soldr_platform::fs::page_cache::PageCacheFile::new(File::create(&temp_path)?),
        hasher: Sha256Hasher::new(),
        size_bytes: 0,
    };
    let mut encoder = streaming::ZstdEncoder::new(output, level).map_err(io_err)?;
    if cook_uses_long_window(level) {
        encoder.long_distance_matching(true).map_err(io_err)?;
        encoder.window_log(COOK_ZSTD_LONG_WINDOW).map_err(io_err)?;
    }
    // Multi-threaded compression — `zstdmt` feature already enabled
    // in workspace deps. Using `num_cpus` would add a dep we do not
    // want; the OS-determined thread count works well at every level.
    if let Ok(n) = std::thread::available_parallelism() {
        let _ = encoder.multithread(n.get() as u32);
    }

    {
        // tar archive: entries recorded relative to source_dir's parent
        // so the leading path component is the profile name.
        let mut tar_builder = streaming::TarBuilder::new(&mut encoder);
        let prefix_name = source_dir
            .file_name()
            .map(|n| n.to_owned())
            .unwrap_or_else(|| "cook".into());
        append_tree_with_precise_mtimes(&mut tar_builder, source_dir, Path::new(&prefix_name))?;
        tar_builder.finish().map_err(io_err)?;
    }
    // Finishing zstd writes the final compressed bytes into the digest.
    let CookArchiveWriter {
        file,
        hasher,
        size_bytes,
    } = encoder.finish().map_err(io_err)?;
    drop(file);
    let sha256 = *hasher.finalize().as_bytes();
    let final_path = artifact_path_for_sha(cook_dir, &sha256);

    // Rename into place. If a row already exists, replace it — the
    // content is identical by construction (same sha256), so a
    // re-cook of the same recipe is idempotent.
    if let Err(error) = std::fs::rename(&temp_path, &final_path) {
        let _ = std::fs::remove_file(&temp_path);
        if !final_path.is_file() {
            return Err(error.into());
        }
    }

    Ok(PackedCookArchive {
        path: final_path,
        sha256,
        size_bytes,
    })
}

struct CookArchiveWriter {
    file: soldr_platform::fs::page_cache::PageCacheFile,
    hasher: Sha256Hasher,
    size_bytes: u64,
}

impl Write for CookArchiveWriter {
    fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
        let written = self.file.write(bytes)?;
        self.hasher.update(&bytes[..written]);
        self.size_bytes += written as u64;
        Ok(written)
    }

    fn flush(&mut self) -> io::Result<()> {
        self.file.flush()
    }
}

/// Append a tree with a POSIX pax `mtime` record before every entry.
///
/// A traditional tar header stores mtimes as whole seconds. Cargo fingerprints
/// compare dependency outputs at nanosecond precision, so rounding a cooked
/// target tree can reverse files that were produced a few milliseconds apart
/// and turn a hydrate into a broad rebuild. Pax fractional mtimes retain that
/// ordering while keeping the artifact a normal tar stream.
fn append_tree_with_precise_mtimes<W: std::io::Write>(
    builder: &mut streaming::TarBuilder<W>,
    source_root: &Path,
    archive_root: &Path,
) -> Result<(), RegistryError> {
    let mut pending = vec![(source_root.to_path_buf(), archive_root.to_path_buf())];
    while let Some((source, archived)) = pending.pop() {
        let metadata = std::fs::symlink_metadata(&source)?;
        if let Ok(modified) = metadata.modified() {
            if let Ok(since_epoch) = modified.duration_since(std::time::UNIX_EPOCH) {
                let value = format!(
                    "{}.{:09}",
                    since_epoch.as_secs(),
                    since_epoch.subsec_nanos()
                );
                builder
                    .append_pax_extensions([("mtime", value.as_bytes())])
                    .map_err(io_err)?;
            }
        }
        builder
            .append_path_with_name(&source, &archived)
            .map_err(io_err)?;

        if metadata.is_dir() {
            let mut children = std::fs::read_dir(&source)?.collect::<Result<Vec<_>, _>>()?;
            children.sort_by_key(|entry| entry.file_name());
            for child in children.into_iter().rev() {
                pending.push((child.path(), archived.join(child.file_name())));
            }
        }
    }
    Ok(())
}

fn pax_mtime(
    entry: &mut streaming::TarEntry<'_, impl Read>,
) -> Option<zccache::core::mtime::FileTime> {
    let extensions = entry.pax_extensions().ok()??;
    for extension in extensions.flatten() {
        if extension.key().ok()? != "mtime" {
            continue;
        }
        let raw = extension.value().ok()?;
        let (seconds, fraction) = raw.split_once('.').unwrap_or((raw, ""));
        let seconds = seconds.parse::<i64>().ok()?;
        let mut nanos = fraction
            .as_bytes()
            .iter()
            .take(9)
            .try_fold(0u32, |acc, byte| {
                byte.is_ascii_digit()
                    .then_some(acc.saturating_mul(10).saturating_add((byte - b'0') as u32))
            })?;
        for _ in fraction.len().min(9)..9 {
            nanos = nanos.saturating_mul(10);
        }
        return Some(zccache::core::mtime::FileTime::from_unix_time(
            seconds, nanos,
        ));
    }
    None
}

fn hash_file(path: &Path) -> Result<([u8; 32], u64), RegistryError> {
    let mut file = soldr_platform::fs::page_cache::PageCacheFile::new(File::open(path)?);
    let mut hasher = Sha256Hasher::new();
    let mut buf = [0u8; 64 * 1024];
    let mut total: u64 = 0;
    loop {
        let read = file.read(&mut buf)?;
        if read == 0 {
            break;
        }
        hasher.update(&buf[..read]);
        total = total.saturating_add(read as u64);
    }
    let digest = hasher.finalize();
    let mut out = [0u8; 32];
    out.copy_from_slice(digest.as_bytes());
    Ok((out, total))
}

fn io_err(e: std::io::Error) -> RegistryError {
    RegistryError::Io(e)
}

/// Pretty-print an abbreviated SHA-256 (12 hex chars) for human-
/// readable status / warning output. Matches the spec in #577 / #579
/// (`sha256=<abbrev12>`).
pub fn sha_abbrev(sha256: &[u8; 32]) -> String {
    hex_lower(sha256).chars().take(12).collect()
}

/// Stable "recipe hash" used as the authoritative key tuple component
/// for cross-repo `soldr cook` indexing (issue #578). Computed from
/// the workspace's content-defining files:
/// * `Cargo.lock`
/// * Every `Cargo.toml` under the workspace root (sorted by relative
///   path, `target/` and `.git/` excluded).
/// * `rust-toolchain.toml` `[toolchain] channel` if declared.
///
/// **Important:** `soldr cook` records this hash via `CookRecord`,
/// and the cargo-front-door pre-flight queries by it. Both sides MUST
/// go through this single function so the recorded key matches the
/// lookup key.
///
/// Returns `None` when `Cargo.lock` is missing — pre-flight callers
/// short-circuit silently in that case.
pub fn compute_recipe_hash_proxy(manifest_dir: &Path) -> Option<[u8; 32]> {
    let lockfile = manifest_dir.join("Cargo.lock");
    let lock_bytes = std::fs::read(&lockfile).ok()?;
    let manifest_pairs = collect_manifest_hashes(manifest_dir).ok()?;

    let mut hasher = Sha256Hasher::new();
    hasher.update(b"soldr-cook-recipe-hash-v1\n");
    hasher.update(b"Cargo.lock\n");
    hasher.update((lock_bytes.len() as u64).to_le_bytes());
    hasher.update(&lock_bytes);
    for (rel, hex) in &manifest_pairs {
        hasher.update(rel.as_bytes());
        hasher.update(b"\n");
        hasher.update(hex.as_bytes());
        hasher.update(b"\n");
    }
    let channel = std::fs::read_to_string(manifest_dir.join("rust-toolchain.toml"))
        .ok()
        .and_then(|s| parse_toolchain_channel(&s));
    if let Some(channel) = channel {
        hasher.update(b"channel=");
        hasher.update(channel.as_bytes());
        hasher.update(b"\n");
    }
    let digest = hasher.finalize();
    let mut out = [0u8; 32];
    out.copy_from_slice(digest.as_bytes());
    Some(out)
}

/// Walk `dir`, returning `(relative_path, sha256_hex)` for every
/// `Cargo.toml` outside of `target/`, `.git/`, `.soldr/`,
/// `node_modules/`. Sorted by relative path for determinism.
/// Repo-local toolchains, registries, agent worktrees, virtual environments,
/// and generated caches are operational state rather than recipe inputs and
/// are excluded as well.
fn collect_manifest_hashes(dir: &Path) -> std::io::Result<Vec<(String, String)>> {
    let mut protected_roots = std::collections::BTreeSet::new();
    loop {
        let mut out = Vec::new();
        walk_for_manifests(dir, dir, &protected_roots, &mut out)?;
        out.sort_by(|a, b| a.0.cmp(&b.0));

        let discovered = discover_referenced_state_roots(dir, &out);
        let prior_len = protected_roots.len();
        protected_roots.extend(discovered);
        if protected_roots.len() == prior_len {
            return Ok(out);
        }
    }
}

fn is_recipe_state_dir(name: &std::ffi::OsStr) -> bool {
    let name = name.to_string_lossy();
    matches!(
        name.as_ref(),
        ".cache"
            | ".claude"
            | ".clud"
            | ".codex"
            | ".extern-repos"
            | ".git"
            | ".loop"
            | ".perf-local"
            | ".pytest_cache"
            | ".rustup"
            | ".soldr"
            | ".venv"
            | "node_modules"
            | "target"
    ) || name == concat!(".car", "go")
}

fn discover_referenced_state_roots(
    root: &Path,
    manifests: &[(String, String)],
) -> std::collections::BTreeSet<String> {
    let mut protected = std::collections::BTreeSet::new();
    for (relative, _) in manifests {
        let manifest_path = root.join(relative);
        let Ok(raw) = std::fs::read_to_string(&manifest_path) else {
            continue;
        };
        let Ok(value) = toml::from_str::<toml::Value>(&raw) else {
            continue;
        };
        let base = manifest_path.parent().unwrap_or(root);
        collect_referenced_state_roots(&value, None, root, base, &mut protected);
    }
    protected
}

#[expect(clippy::wildcard_enum_match_arm, reason = "baseline, soldr#5136")]
fn collect_referenced_state_roots(
    value: &toml::Value,
    key: Option<&str>,
    root: &Path,
    base: &Path,
    protected: &mut std::collections::BTreeSet<String>,
) {
    match value {
        toml::Value::String(path) if key == Some("path") => {
            protect_referenced_state_root(root, base, path, protected);
        }
        toml::Value::Array(values) if key == Some("members") => {
            for value in values {
                if let Some(path) = value.as_str() {
                    protect_referenced_state_root(root, base, path, protected);
                }
            }
        }
        toml::Value::Array(values) => {
            for value in values {
                collect_referenced_state_roots(value, None, root, base, protected);
            }
        }
        toml::Value::Table(table) => {
            for (child_key, value) in table {
                collect_referenced_state_roots(value, Some(child_key), root, base, protected);
            }
        }
        _ => {}
    }
}

fn protect_referenced_state_root(
    root: &Path,
    base: &Path,
    path: &str,
    protected: &mut std::collections::BTreeSet<String>,
) {
    let candidate = lexical_normalize(&base.join(path));
    let root = lexical_normalize(root);
    let Ok(relative) = candidate.strip_prefix(root) else {
        return;
    };
    let Some(first) = relative.components().next() else {
        return;
    };
    let first = first.as_os_str();
    if is_recipe_state_dir(first) {
        protected.insert(first.to_string_lossy().into_owned());
    }
}

#[expect(clippy::wildcard_enum_match_arm, reason = "baseline, soldr#5136")]
fn lexical_normalize(path: &Path) -> PathBuf {
    let mut normalized = PathBuf::new();
    for component in path.components() {
        match component {
            std::path::Component::CurDir => {}
            std::path::Component::ParentDir => {
                normalized.pop();
            }
            other => normalized.push(other.as_os_str()),
        }
    }
    normalized
}

fn walk_for_manifests(
    root: &Path,
    dir: &Path,
    protected_roots: &std::collections::BTreeSet<String>,
    out: &mut Vec<(String, String)>,
) -> std::io::Result<()> {
    for entry in std::fs::read_dir(dir)? {
        let entry = entry?;
        let path = entry.path();
        let file_type = entry.file_type()?;
        if file_type.is_dir() {
            let name = entry.file_name();
            let protected_at_root =
                dir == root && protected_roots.contains(name.to_string_lossy().as_ref());
            if is_recipe_state_dir(&name) && !protected_at_root {
                continue;
            }
            walk_for_manifests(root, &path, protected_roots, out)?;
        } else if file_type.is_file() && entry.file_name() == std::ffi::OsStr::new("Cargo.toml") {
            let rel = path
                .strip_prefix(root)
                .unwrap_or(&path)
                .to_string_lossy()
                .replace('\\', "/");
            let bytes = std::fs::read(&path)?;
            let mut h = Sha256Hasher::new();
            h.update(&bytes);
            out.push((rel, hex_lower_short(h.finalize().as_bytes())));
        }
    }
    Ok(())
}

/// Best-effort parse of `[toolchain] channel = "..."` from
/// `rust-toolchain.toml`. Avoids depending on `toml::from_str` so
/// the hash function stays infallible even when downstream parses
/// would fail (the daemon's view of the workspace is bytewise).
fn parse_toolchain_channel(text: &str) -> Option<String> {
    let mut in_toolchain = false;
    for line in text.lines() {
        let trimmed = line.trim();
        if trimmed.is_empty() || trimmed.starts_with('#') {
            continue;
        }
        if trimmed.starts_with('[') && trimmed.ends_with(']') {
            in_toolchain = trimmed == "[toolchain]";
            continue;
        }
        if !in_toolchain {
            continue;
        }
        if let Some(rest) = trimmed.strip_prefix("channel") {
            let rest = rest.trim_start();
            let rest = rest.strip_prefix('=')?;
            let rest = rest.trim();
            let trimmed_value = rest.trim_matches(|c: char| c == '"' || c == '\'');
            if !trimmed_value.is_empty() {
                return Some(trimmed_value.to_string());
            }
        }
    }
    None
}

fn hex_lower_short(bytes: &[u8; 32]) -> String {
    hex_lower(bytes)
}

/// Re-hash the file at `path` and compare against `expected`. Used by
/// pre-flight hydration to integrity-check the artifact before
/// extracting (issue #578). On mismatch the caller is expected to move
/// the file to `<sha>.tar.zst.quarantine` and fall through to a normal
/// cargo build.
pub fn verify_sha256(path: &Path, expected: &[u8; 32]) -> Result<bool, RegistryError> {
    let (actual, _size) = hash_file(path)?;
    Ok(&actual == expected)
}

/// Counts returned by [`extract_skip_existing`] so the caller can
/// surface a deterministic summary.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub struct ExtractReport {
    /// Files written by this hydrate (path did not already exist).
    pub files_written: u64,
    /// Files left alone because the path already existed in `target/`.
    /// Hydration is additive — the user's build state is never
    /// overwritten.
    pub files_skipped: u64,
    /// Directory entries materialized when their parent ancestors
    /// were missing.
    pub dirs_created: u64,
}

/// Stream-extract `<sha256>.tar.zst` into `dest_root`, **skipping** any
/// file path that already exists. Hydration is additive: pre-flight
/// hydration runs this BEFORE cargo invokes rustc, and we must
/// never overwrite a fresher artifact the user already produced.
///
/// `dest_root` is expected to be the project's `target/` directory.
/// The archive entries (written by [`pack_cook_archive`]) start with
/// the profile name (`release/`, `debug/`, ...), so extracting at the
/// `target/` root puts files at the right paths.
pub fn extract_skip_existing(
    archive_path: &Path,
    dest_root: &Path,
) -> Result<ExtractReport, RegistryError> {
    let file = soldr_platform::fs::page_cache::PageCacheFile::new(File::open(archive_path)?);
    let decoder = streaming::ZstdDecoder::new(file).map_err(io_err)?;
    let mut archive = streaming::TarArchive::new(decoder);
    let mut report = ExtractReport::default();

    for entry in archive.entries().map_err(io_err)? {
        let mut entry = entry.map_err(io_err)?;
        let path_in_tar = entry.path().map_err(io_err)?.to_path_buf();
        if is_unsafe_tar_path(&path_in_tar) {
            // Defensive: refuse to extract above the destination root
            // even though our own packer never produces these.
            continue;
        }
        let dest = dest_root.join(&path_in_tar);
        let entry_type = entry.header().entry_type();
        if entry_type.is_dir() {
            if !dest.is_dir() {
                std::fs::create_dir_all(&dest)?;
                report.dirs_created = report.dirs_created.saturating_add(1);
            }
            continue;
        }
        if !entry_type.is_file() {
            // Skip symlinks, hardlinks, fifos, devices. Cook artifacts
            // only carry regular files + directories.
            continue;
        }
        if dest.exists() {
            report.files_skipped = report.files_skipped.saturating_add(1);
            continue;
        }
        let precise_mtime = pax_mtime(&mut entry);
        if let Some(parent) = dest.parent() {
            if !parent.is_dir() {
                std::fs::create_dir_all(parent)?;
            }
        }
        // Capture the mode before consuming the entry body: after the
        // copy, `entry` is drained and the header borrow is awkward.
        let mode_bits = entry.header().mode().ok();
        // tar's `unpack_in` would overwrite; we manually copy bytes
        // so the skip-existing invariant cannot be violated.
        let mut out = File::create(&dest)?;
        std::io::copy(&mut entry, &mut out)?;
        // #1880: hand-copying the body means nothing ever applies the
        // tar header's Unix mode, so every restored file lands at the
        // process umask default (0o644). Cargo's `build-script-build`
        // binaries then fail execve with EACCES and the build dies on
        // an arbitrary crate -- whichever build script cargo reaches
        // first. This is the same defect #587 fixed for the save/load
        // path (`save.rs` extract_one); the cook extractor predates
        // that fix and never inherited it.
        //
        // The platform crate owns the mode application: Unix restores
        // the archived bits, Windows ignores them (NTFS uses ACLs and
        // the tar header's Unix mode carries no meaning there).
        // Drop the handle first so the chmod applies to a settled
        // file rather than racing our own open descriptor.
        drop(out);
        crate::platform::fs::permissions::restore_mode(
            &dest,
            mode_bits.map(|bits| (bits & 0o777) | 0o200),
        )?;
        if let Some(mtime) = precise_mtime {
            zccache::core::mtime::stamp_mtime(&dest, mtime)?;
        }
        report.files_written = report.files_written.saturating_add(1);
    }
    Ok(report)
}

/// Move the corrupted artifact to `<sha>.tar.zst.quarantine` so a
/// subsequent CookLookup-driven re-cook can re-populate the slot
/// without confusing the operator. Best-effort: a rename failure is
/// surfaced but never blocks the cook flow — the on-disk garbage will
/// be GC'd by the auto-gc cook pass.
pub fn quarantine_artifact(path: &Path) -> Result<PathBuf, RegistryError> {
    let mut name = path
        .file_name()
        .map(|n| n.to_owned())
        .unwrap_or_else(|| std::ffi::OsString::from("artifact"));
    name.push(".quarantine");
    let quarantine = path
        .parent()
        .map(|p| p.join(&name))
        .unwrap_or_else(|| PathBuf::from(&name));
    std::fs::rename(path, &quarantine)?;
    Ok(quarantine)
}

/// Reject tar entries whose normalized path either has an absolute
/// root, walks above the destination via `..`, or is empty.
#[expect(clippy::wildcard_enum_match_arm, reason = "baseline, soldr#5136")]
fn is_unsafe_tar_path(path: &Path) -> bool {
    if path.as_os_str().is_empty() {
        return true;
    }
    if path.is_absolute() {
        return true;
    }
    for component in path.components() {
        match component {
            std::path::Component::ParentDir => return true,
            std::path::Component::RootDir | std::path::Component::Prefix(_) => return true,
            _ => {}
        }
    }
    false
}

#[cfg(test)]
#[path = "cook_archive_tests.rs"]
mod tests;
