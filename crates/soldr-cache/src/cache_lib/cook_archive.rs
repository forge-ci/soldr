//! tar + zstd packer and lease-protected hydrator for cross-repo `soldr cook`
//! artifacts (issues #577, #579, #4707, #5830).
//!
//! Layout of `~/.soldr/cache/cook/`:
//!
//! ```text
//! <sha256>.tar.zst              # content-addressed cook artifact
//! unpacked/<sha256>/            # sealed unpacked base (leased via artifact_lease)
//! .tmp/<rand>.tar.zst           # in-progress write (RAII cleanup, rename-on-finish)
//! ```

#[path = "cook_archive_hydrate.rs"]
mod hydrate;

pub use hydrate::{
    hydrate_from_verified_base, CookArchivePath, CookCacheDir, VerifiedUnpackedBase,
    VerifiedUnpackedOutcome, WritableTargetDir,
};

use crate::cache_lib::target_registry::RegistryError;
use crate::core::hex_lower;
use hydrate::{
    ensure_real_dir_or_create, ensure_safe_dest_ancestors, is_dangling_symlink,
    is_safe_relative_symlink, place_temp_no_clobber, split_dep_info_escaped_tokens,
    unique_sibling_temp, PlaceOutcome, TempFileGuard,
};
use kernal_api::archive::streaming;
use kernal_api::hash::Sha256Hasher;
use std::fs::{self, File, OpenOptions};
use std::io::{self, Read, Write};
use std::path::{Component, Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};

/// Default zstd level for cross-repo cook artifacts (`SOLDR_ZSTD_LEVEL`
/// overrides it).
pub const COOK_ZSTD_LEVEL: i32 = crate::core::CookConfig::default_zstd_level();

/// `--long=27` window log enables zstd long-distance matching on the
/// 128 MiB window.
pub const COOK_ZSTD_LONG_WINDOW: u32 = 27;

/// The long window (`COOK_ZSTD_LONG_WINDOW`) only pays at slow, high
/// levels; below this a fast level stays fast.
pub const COOK_LONG_WINDOW_MIN_LEVEL: i32 = 10;

static COOK_TMP_SEQ: AtomicU64 = AtomicU64::new(0);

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
    pub path: PathBuf,
    pub sha256: [u8; 32],
    pub size_bytes: u64,
}

/// Resolve the `~/.soldr/cache/cook/` directory under the supplied `paths`.
pub fn cook_cache_dir(paths: &crate::core::SoldrPaths) -> PathBuf {
    paths.cache.join("cook")
}

/// Construct the canonical `<sha256_hex>.tar.zst` path for an artifact.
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

/// Hydrate `dest_root` (`target/`) by acquiring a shared `ArtifactUse` lease
/// on `<cook_dir>/unpacked/<sha256>/`, unpacking once if absent, and
/// materializing fingerprint-last with target-prefix rewriting (`soldr#4707`,
/// `#5765`, `#5830`).
pub fn hydrate_via_unpacked_reflink(
    archive_path: &Path,
    cook_dir: &Path,
    sha256: &[u8; 32],
    dest_root: &Path,
) -> Result<(PathBuf, ExtractReport), RegistryError> {
    let archive = CookArchivePath::new(archive_path);
    let cache = CookCacheDir::new(cook_dir);
    let dest = WritableTargetDir::new(dest_root);
    let base = match VerifiedUnpackedBase::acquire_and_prepare(&archive, &cache, sha256, false)? {
        VerifiedUnpackedOutcome::Ready(base) => base,
        VerifiedUnpackedOutcome::ShaMismatch => {
            return Err(RegistryError::Io(io::Error::new(
                io::ErrorKind::InvalidData,
                "cook archive sha256 mismatch",
            )));
        }
    };
    let report = hydrate_from_verified_base(&base, &dest)?;
    Ok((base.dir().to_path_buf(), report))
}

/// Best-effort detection of the `CARGO_HOME` path recorded in dependency `.d`
/// files inside an unpacked cook base (soldr#4707, #5830).
pub fn detect_packed_cargo_home(unpacked_base: &Path) -> Option<PathBuf> {
    const MARKERS: [&str; 2] = ["/registry/src/", "\\registry\\src\\"];
    for entry in kernal_api::fs::DirectoryWalk::new(unpacked_base.to_path_buf())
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
        let Ok(text) = fs::read_to_string(&path) else {
            continue;
        };
        for token in split_dep_info_escaped_tokens(&text) {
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

/// Pack `source_dir` into `<cook_cache_dir>/<sha256>.tar.zst`.
pub fn pack_cook_archive(
    source_dir: &Path,
    cook_dir: &Path,
) -> Result<PackedCookArchive, RegistryError> {
    let level = cook_zstd_level_from(crate::cache_lib::zstd_level::env_zstd_level());
    pack_cook_archive_at_level(source_dir, cook_dir, level)
}

/// [`pack_cook_archive`] at an explicit zstd `level`; uses RAII temp-file
/// cleanup and `create_new(true)` so pack errors never leak `.tmp/*.tar.zst.tmp`
/// (`ADV3-14`).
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
    fs::create_dir_all(&tmp_dir)?;

    let nanos = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_nanos())
        .unwrap_or(0);
    let pid = std::process::id();
    let seq = COOK_TMP_SEQ.fetch_add(1, Ordering::Relaxed);
    let mut temp_guard =
        TempFileGuard::new(tmp_dir.join(format!("cook-{pid}-{seq}-{nanos}.tar.zst.tmp")));
    let temp_file = OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(temp_guard.path())?;

    let output = CookArchiveWriter {
        file: soldr_platform::fs::page_cache::PageCacheFile::new(temp_file),
        hasher: Sha256Hasher::new(),
        size_bytes: 0,
    };
    let mut encoder = streaming::ZstdEncoder::new(output, level).map_err(io_err)?;
    if cook_uses_long_window(level) {
        encoder.long_distance_matching(true).map_err(io_err)?;
        encoder.window_log(COOK_ZSTD_LONG_WINDOW).map_err(io_err)?;
    }
    if let Ok(n) = std::thread::available_parallelism() {
        let _ = encoder.multithread(n.get() as u32);
    }

    {
        let mut tar_builder = streaming::TarBuilder::new(&mut encoder);
        let prefix_name = source_dir
            .file_name()
            .map(|n| n.to_owned())
            .unwrap_or_else(|| "cook".into());
        append_tree_with_precise_mtimes(&mut tar_builder, source_dir, Path::new(&prefix_name))?;
        tar_builder.finish().map_err(io_err)?;
    }
    let CookArchiveWriter {
        file,
        hasher,
        size_bytes,
    } = encoder.finish().map_err(io_err)?;
    drop(file);
    let sha256 = *hasher.finalize().as_bytes();
    let final_path = artifact_path_for_sha(cook_dir, &sha256);

    match fs::rename(temp_guard.path(), &final_path) {
        Ok(()) => {
            temp_guard.disarm();
        }
        Err(error) => {
            if !final_path.is_file() {
                return Err(error.into());
            }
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

fn append_tree_with_precise_mtimes<W: std::io::Write>(
    builder: &mut streaming::TarBuilder<W>,
    source_root: &Path,
    archive_root: &Path,
) -> Result<(), RegistryError> {
    let mut pending = vec![(source_root.to_path_buf(), archive_root.to_path_buf())];
    while let Some((source, archived)) = pending.pop() {
        let metadata = fs::symlink_metadata(&source)?;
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

        if metadata.file_type().is_dir() && !metadata.file_type().is_symlink() {
            let mut children = fs::read_dir(&source)?.collect::<Result<Vec<_>, _>>()?;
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

/// Extract exact PAX fractional mtime, falling back to tar header whole-second
/// mtime when PAX mtime is absent (`ADV3-14`).
fn archive_entry_mtime(
    entry: &mut streaming::TarEntry<'_, impl Read>,
) -> Option<zccache::core::mtime::FileTime> {
    if let Some(pax) = pax_mtime(entry) {
        return Some(pax);
    }
    let header_secs = entry.header().mtime().ok()?;
    (header_secs > 0).then(|| zccache::core::mtime::FileTime::from_unix_time(header_secs as i64, 0))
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

/// Pretty-print an abbreviated SHA-256 (12 hex chars).
pub fn sha_abbrev(sha256: &[u8; 32]) -> String {
    hex_lower(sha256).chars().take(12).collect()
}

/// Stable "recipe hash" used as the authoritative key tuple component for
/// cross-repo `soldr cook` indexing (issue #578).
pub fn compute_recipe_hash_proxy(manifest_dir: &Path) -> Option<[u8; 32]> {
    let lockfile = manifest_dir.join("Cargo.lock");
    let lock_bytes = fs::read(&lockfile).ok()?;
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
    let channel = fs::read_to_string(manifest_dir.join("rust-toolchain.toml"))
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
        let Ok(raw) = fs::read_to_string(&manifest_path) else {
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
            Component::CurDir => {}
            Component::ParentDir => {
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
    for entry in fs::read_dir(dir)? {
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
            let bytes = fs::read(&path)?;
            let mut h = Sha256Hasher::new();
            h.update(&bytes);
            out.push((rel, hex_lower_short(h.finalize().as_bytes())));
        }
    }
    Ok(())
}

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

/// Re-hash the file at `path` and compare against `expected`.
pub fn verify_sha256(path: &Path, expected: &[u8; 32]) -> Result<bool, RegistryError> {
    let (actual, _size) = hash_file(path)?;
    Ok(&actual == expected)
}

/// Counts returned by [`extract_skip_existing`].
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub struct ExtractReport {
    pub files_written: u64,
    pub files_skipped: u64,
    pub dirs_created: u64,
}

/// Stream-extract `<sha256>.tar.zst` into `dest_root`, atomically skipping any
/// existing file without `O_TRUNC` races, defending against dangling symlinks
/// and symlinked ancestors (`ADV3-10`, `ADV3-14`), preserving safe relative
/// in-tree symlinks, and falling back to tar header `mtime` when PAX mtime is
/// absent.
pub fn extract_skip_existing(
    archive_path: &Path,
    dest_root: &Path,
) -> Result<ExtractReport, RegistryError> {
    ensure_real_dir_or_create(dest_root)?;
    let dest_lex = lexical_normalize(dest_root);
    let file = soldr_platform::fs::page_cache::PageCacheFile::new(File::open(archive_path)?);
    let decoder = streaming::ZstdDecoder::new(file).map_err(io_err)?;
    let mut archive = streaming::TarArchive::new(decoder);
    let mut report = ExtractReport::default();

    for entry in archive.entries().map_err(io_err)? {
        let mut entry = entry.map_err(io_err)?;
        let path_in_tar = entry.path().map_err(io_err)?.to_path_buf();
        if is_unsafe_tar_path(&path_in_tar) {
            continue;
        }
        let dest = dest_root.join(&path_in_tar);
        let entry_type = entry.header().entry_type();
        if entry_type.is_dir() {
            ensure_safe_dest_ancestors(dest_root, &dest)?;
            if fs::symlink_metadata(&dest).is_err() {
                fs::create_dir_all(&dest)?;
                report.dirs_created = report.dirs_created.saturating_add(1);
            }
            continue;
        }
        if entry_type.is_symlink() {
            extract_symlink_entry(&entry, dest_root, &dest, &dest_lex, &mut report)?;
            continue;
        }
        if !entry_type.is_file() {
            continue;
        }
        extract_regular_file_entry(&mut entry, dest_root, &dest, &mut report)?;
    }
    Ok(report)
}

fn extract_symlink_entry(
    entry: &streaming::TarEntry<'_, impl Read>,
    dest_root: &Path,
    dest: &Path,
    dest_lex: &Path,
    report: &mut ExtractReport,
) -> Result<(), RegistryError> {
    let Ok(Some(link_target)) = entry.link_name() else {
        return Ok(());
    };
    if !is_safe_relative_symlink(dest, &link_target, dest_lex) {
        return Ok(());
    }
    if let Some(parent) = dest.parent() {
        ensure_safe_dest_ancestors(dest_root, parent)?;
        if fs::symlink_metadata(parent).is_err() {
            fs::create_dir_all(parent)?;
        }
    }
    match fs::symlink_metadata(dest) {
        Ok(m) if m.file_type().is_symlink() && is_dangling_symlink(dest) => {
            fs::remove_file(dest)?;
        }
        Ok(_) => {
            report.files_skipped = report.files_skipped.saturating_add(1);
            return Ok(());
        }
        Err(err) if err.kind() == io::ErrorKind::NotFound => {}
        Err(err) => return Err(err.into()),
    }
    #[cfg(unix)]
    {
        std::os::unix::fs::symlink(&link_target, dest)?;
        report.files_written = report.files_written.saturating_add(1);
    }
    Ok(())
}

fn extract_regular_file_entry(
    entry: &mut streaming::TarEntry<'_, impl Read>,
    dest_root: &Path,
    dest: &Path,
    report: &mut ExtractReport,
) -> Result<(), RegistryError> {
    if let Some(parent) = dest.parent() {
        ensure_safe_dest_ancestors(dest_root, parent)?;
        if fs::symlink_metadata(parent).is_err() {
            fs::create_dir_all(parent)?;
        }
    }
    match fs::symlink_metadata(dest) {
        Ok(meta) if meta.file_type().is_symlink() => {
            if is_dangling_symlink(dest) {
                fs::remove_file(dest)?;
            } else {
                report.files_skipped = report.files_skipped.saturating_add(1);
                return Ok(());
            }
        }
        Ok(_) => {
            report.files_skipped = report.files_skipped.saturating_add(1);
            return Ok(());
        }
        Err(err) if err.kind() == io::ErrorKind::NotFound => {}
        Err(err) => return Err(err.into()),
    }

    let precise_mtime = archive_entry_mtime(entry);
    let mode_bits = entry.header().mode().ok();
    let mut tmp = unique_sibling_temp(dest, "cook-extract");
    {
        let mut out = OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(tmp.path())?;
        io::copy(entry, &mut out)?;
    }
    crate::platform::fs::permissions::restore_mode(
        tmp.path(),
        mode_bits.map(|bits| (bits & 0o777) | 0o200),
    )?;
    if let Some(mtime) = precise_mtime {
        zccache::core::mtime::stamp_mtime(tmp.path(), mtime)?;
    }
    match place_temp_no_clobber(tmp.path(), dest)? {
        PlaceOutcome::Placed => {
            tmp.disarm();
            report.files_written = report.files_written.saturating_add(1);
        }
        PlaceOutcome::AlreadyExisted => {
            report.files_skipped = report.files_skipped.saturating_add(1);
        }
    }
    Ok(())
}

/// Move the corrupted artifact to `<sha>.tar.zst.quarantine`.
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
    fs::rename(path, &quarantine)?;
    Ok(quarantine)
}

#[expect(clippy::wildcard_enum_match_arm, reason = "baseline, soldr#5136")]
fn is_unsafe_tar_path(path: &Path) -> bool {
    if path.as_os_str().is_empty() || path.is_absolute() {
        return true;
    }
    for component in path.components() {
        match component {
            Component::ParentDir | Component::RootDir | Component::Prefix(_) => return true,
            _ => {}
        }
    }
    false
}

#[cfg(test)]
#[path = "cook_archive_tests.rs"]
mod tests;
