//! `soldr archive` — bundle a built `soldr` binary, its `soldr-daemon`
//! multicall alias, optional bundled tools (`crgx`, `cargo-chef`), and
//! `manifest.json` into a deployable `.tar.zst` archive (issue #858).
//!
//! ## Archive layout & resolution
//!
//! Entries are flat at the archive root (one level deep, matching
//! `setup-soldr`): `soldr[.exe]`, `soldr-daemon[.exe]`, optional
//! `crgx[.exe]` and `cargo-chef[.exe]`, and `manifest.json` (soldr version,
//! target, embedded zccache version, entry list).
//!
//! `soldr-daemon` is materialized from `soldr` in the same target dir; shims
//! are created at install time and not staged. Optional tools are read from
//! `<SoldrPaths::bin>/<crate>-<version>/<binary>` and omitted if absent
//! (never network-fetched; tests inject binaries via `ArchiveSources`).
//! Compressed with multithreaded zstd level 19 via
//! `kernal_api::archive::streaming::ZstdEncoder`.

use kernal_api::archive::streaming;
use std::fs::File;
use std::io::{BufWriter, Write};
use std::path::{Path, PathBuf};

use crate::core::{SoldrError, SoldrPaths, TargetTriple};

/// Version of the compiled-in embedded zccache library, recorded in the
/// archive manifest (soldr#1368). The externally-downloaded managed
/// zccache trio is no longer staged. zccache itself is embedded into
/// soldr/soldr-daemon, so this is informational only.
const EMBEDDED_ZCCACHE_VERSION: &str = zccache::core::VERSION;
const SOLDR_REQUIRED_ARCHIVE_BINARIES: &[&str] = &["soldr-daemon"];

/// zstd compression level for `soldr archive` output. Matches the
/// release-workflow setting documented in `.github/workflows/auto-release.yml`
/// ("Package combined archive (tar.zst level 19)").
pub const ARCHIVE_ZSTD_LEVEL: i32 = 19;

/// Schema version emitted in the archive's `manifest.json`. Bump when
/// fields are added/removed.
pub const ARCHIVE_MANIFEST_SCHEMA_VERSION: u32 = 1;

/// One staged file to include in the archive.
#[derive(Debug, Clone)]
pub struct ArchiveEntry {
    /// Name under the archive root. Must not contain path separators.
    pub archive_name: String,
    /// Source path on disk.
    pub source: PathBuf,
    /// Optional sha256 hash recorded in `manifest.json`. Filled by
    /// `build_archive`; callers leave this `None`.
    pub sha256: Option<String>,
}

/// Inputs to `build_archive` — fully resolved file paths for every
/// component soldr wants to include. The CLI front door (`run`)
/// produces this struct from a target triple + soldr paths; tests
/// build it directly with synthetic files.
#[derive(Debug, Clone)]
pub struct ArchiveSources {
    pub soldr_binary: PathBuf,
    /// Required soldr-owned binaries: missing → error.
    pub required: Vec<ArchiveEntry>,
    /// Optional bundled tools: missing → silently skipped.
    pub optional: Vec<ArchiveEntry>,
    pub target_triple: TargetTriple,
    pub soldr_version: String,
}

/// Summary returned by `build_archive`. Printed by `run` so users see
/// the archive's size + entry count without re-stating it.
#[derive(Debug, Clone)]
pub struct ArchiveReport {
    pub output: PathBuf,
    pub bytes: u64,
    pub entries: Vec<ArchiveEntry>,
}

/// Top-level CLI dispatch. Wired from `Commands::Archive` in `main.rs`.
pub fn run(
    target: Option<String>,
    output: Option<PathBuf>,
    stage_dir: Option<PathBuf>,
    input: Option<PathBuf>,
    extract_dir: Option<PathBuf>,
    zstd_level: Option<i32>,
) -> Result<(), SoldrError> {
    match (input, extract_dir) {
        (Some(input), Some(extract_dir)) => {
            let count = extract_archive(&input, &extract_dir)?;
            println!(
                "soldr archive: extracted {} into {} ({} entries)",
                input.display(),
                extract_dir.display(),
                count,
            );
            return Ok(());
        }
        (Some(_), None) | (None, Some(_)) => {
            return Err(SoldrError::Other(
                "`soldr archive --input` requires `--extract-dir`".into(),
            ));
        }
        (None, None) => {}
    }

    let output = output.ok_or_else(|| {
        SoldrError::Other("`soldr archive` requires `--output` when not extracting".into())
    })?;
    let level = zstd_level.unwrap_or(ARCHIVE_ZSTD_LEVEL);

    if let Some(stage_dir) = stage_dir {
        let report = build_stage_dir_archive_with_level(&stage_dir, &output, level)?;
        println!(
            "soldr archive: wrote {} from {} ({} bytes, {} entries, zstd level {})",
            report.output.display(),
            stage_dir.display(),
            report.bytes,
            report.entries.len(),
            level,
        );
        return Ok(());
    }

    let paths = SoldrPaths::new()?;
    let target = match target {
        Some(t) => TargetTriple::from_triple(&t)?,
        None => TargetTriple::detect()?,
    };
    let sources = resolve_sources(&paths, &target)?;
    let report = build_archive_with_level(&sources, &output, level)?;
    println!(
        "soldr archive: wrote {} ({} bytes, {} entries, zstd level {})",
        report.output.display(),
        report.bytes,
        report.entries.len(),
        level,
    );
    Ok(())
}

/// Resolve every input path for the host's archive-staging step against
/// `paths` (the live `~/.soldr/` layout) and a target triple.
pub fn resolve_sources(
    paths: &SoldrPaths,
    target: &TargetTriple,
) -> Result<ArchiveSources, SoldrError> {
    resolve_sources_with_host(paths, *target, TargetTriple::host().ok())
}

fn resolve_sources_with_host(
    paths: &SoldrPaths,
    target: TargetTriple,
    host: Option<TargetTriple>,
) -> Result<ArchiveSources, SoldrError> {
    let triple = target.as_str();
    let exe_suffix = target.binary_ext();
    let soldr_name = format!("soldr{exe_suffix}");

    let cwd = std::env::current_dir().map_err(SoldrError::Io)?;
    let soldr_binary = cwd
        .join("target")
        .join(triple)
        .join("release")
        .join(&soldr_name);
    if !soldr_binary.is_file() {
        return Err(SoldrError::Other(format!(
            "soldr binary not found at {} — run `soldr cargo build --release --target {}` first",
            soldr_binary.display(),
            triple,
        )));
    }

    let release_dir = cwd.join("target").join(triple).join("release");
    let mut required = Vec::new();
    for stem in SOLDR_REQUIRED_ARCHIVE_BINARIES {
        let binary_name = format!("{stem}{exe_suffix}");
        let source = release_dir.join(&binary_name);
        crate::shim_materialize::install_standalone_binary(&soldr_binary, &source)?;
        required.push(ArchiveEntry {
            archive_name: binary_name,
            source,
            sha256: None,
        });
    }

    // Optional bundled tools: crgx + cargo-chef are looked up under the
    // target-scoped source-build layout (`<bin>/<crate>-from-source/<ver>/<triple>/<bin>`)
    // and (when packaging for the host or under target-qualified dirs) the
    // managed-cache layout (`<bin>/<crate>-<ver>[<-triple>]/<bin>`).
    // Missing → just omit, matches the "optional" contract.
    let mut optional = Vec::new();
    for stem in ["crgx", "cargo-chef"] {
        let binary_name = format!("{stem}{exe_suffix}");
        if let Some(source) = find_latest_cached_tool(&paths.bin, stem, &binary_name, target, host)
        {
            optional.push(ArchiveEntry {
                archive_name: binary_name,
                source,
                sha256: None,
            });
        }
    }

    Ok(ArchiveSources {
        soldr_binary,
        required,
        optional,
        target_triple: target,
        soldr_version: env!("CARGO_PKG_VERSION").to_string(),
    })
}

fn parse_semver_version(raw: &str) -> Option<semver::Version> {
    let trimmed = raw.strip_prefix('v').unwrap_or(raw);
    semver::Version::parse(trimmed).ok()
}

/// Split `<version>` or `<version>-<target-triple>` suffix after `<stem>-`.
fn split_version_and_target(suffix: &str) -> Option<(semver::Version, Option<TargetTriple>)> {
    for &known in crate::core::CANONICAL_TARGET_TRIPLES
        .iter()
        .chain(std::iter::once(&TargetTriple::AARCH64_PC_WINDOWS_GNU))
    {
        if let Some(ver_part) = suffix
            .strip_suffix(known.as_str())
            .and_then(|prefix| prefix.strip_suffix('-'))
        {
            return parse_semver_version(ver_part).map(|ver| (ver, Some(known)));
        }
    }
    parse_semver_version(suffix).map(|ver| (ver, None))
}

/// Walk `<bin>/<stem>-from-source/<ver>/<target>/<bin>` and `<bin>/<stem>-<ver>[<-target>]/<bin>`,
/// returning the matching binary for `target` with the highest semver version.
/// Host-unqualified `<bin>/<stem>-<ver>/<bin>` entries are only eligible when
/// `host == Some(target)`, preventing cross-target archives from packing host binaries.
fn find_latest_cached_tool(
    bin_root: &Path,
    stem: &str,
    binary_name: &str,
    target: TargetTriple,
    host: Option<TargetTriple>,
) -> Option<PathBuf> {
    // (semver version, explicit_target_match, path)
    let mut candidates: Vec<(semver::Version, bool, PathBuf)> = Vec::new();

    // 1) Target-scoped source builds: `<bin>/<stem>-from-source/<ver>/<triple>/<binary>`.
    let from_source_root = bin_root.join(format!(
        "{stem}{}",
        crate::build_from_source_cmd::FROM_SOURCE_SUBDIR_SUFFIX
    ));
    if let Ok(read) = std::fs::read_dir(&from_source_root) {
        for entry in read.flatten() {
            let name = entry.file_name().to_string_lossy().into_owned();
            let Some(version) = parse_semver_version(&name) else {
                continue;
            };
            let candidate = entry.path().join(target.as_str()).join(binary_name);
            if candidate.is_file() {
                candidates.push((version, true, candidate));
            }
        }
    }

    // 2) Flat cache dirs: `<bin>/<stem>-<ver>/<binary>` (host-only) or
    //    `<bin>/<stem>-<ver>-<triple>/<binary>` (target-matched).
    let prefix = format!("{stem}-");
    if let Ok(read) = std::fs::read_dir(bin_root) {
        for entry in read.flatten() {
            let name = entry.file_name().to_string_lossy().into_owned();
            let Some(suffix) = name.strip_prefix(&prefix) else {
                continue;
            };
            let Some((version, dir_target)) = split_version_and_target(suffix) else {
                continue;
            };
            let eligible = match dir_target {
                Some(explicit) => explicit == target,
                None => host == Some(target),
            };
            if !eligible {
                continue;
            }
            let candidate = entry.path().join(binary_name);
            if candidate.is_file() {
                candidates.push((version, dir_target.is_some(), candidate));
            }
        }
    }

    candidates.sort();
    candidates.pop().map(|(_, _, path)| path)
}

/// Hash + copy every input into a `tar.zst` at `output`. The tar
/// payload is intentionally flat (every entry at archive root) so
/// consumers can `tar -xf` into a release dir without nested
/// stripping. Compression: `ARCHIVE_ZSTD_LEVEL` with built-in
/// multithreading.
pub fn build_archive(sources: &ArchiveSources, output: &Path) -> Result<ArchiveReport, SoldrError> {
    build_archive_with_level(sources, output, ARCHIVE_ZSTD_LEVEL)
}

/// Same as [`build_archive`] with an explicit zstd compression level.
pub fn build_archive_with_level(
    sources: &ArchiveSources,
    output: &Path,
    zstd_level: i32,
) -> Result<ArchiveReport, SoldrError> {
    if let Some(parent) = output.parent() {
        if !parent.as_os_str().is_empty() {
            std::fs::create_dir_all(parent).map_err(SoldrError::Io)?;
        }
    }

    // Build the entry list. soldr binary always goes first so consumers
    // streaming the archive see the marquee bit immediately.
    let exe_suffix = sources.target_triple.exe_suffix();
    let soldr_entry_name = format!("soldr{exe_suffix}");
    let mut entries: Vec<ArchiveEntry> = Vec::new();
    entries.push(ArchiveEntry {
        archive_name: soldr_entry_name,
        source: sources.soldr_binary.clone(),
        sha256: None,
    });
    entries.extend(sources.required.iter().cloned());
    entries.extend(sources.optional.iter().cloned());

    // Hash everything before opening the tar writer so the manifest
    // (which lands inside the tar) can carry the per-entry sha256.
    for entry in &mut entries {
        let hash = sha256_of_file(&entry.source)?;
        entry.sha256 = Some(hash);
    }

    let manifest = render_manifest(sources, &entries);

    let out_file = File::create(output)
        .map_err(|e| SoldrError::Other(format!("create {}: {e}", output.display())))?;
    let out_buf = BufWriter::with_capacity(4 * 1024 * 1024, out_file);
    let mut encoder = streaming::ZstdEncoder::new(out_buf, zstd_level)
        .map_err(|e| SoldrError::Other(format!("zstd init: {e}")))?;
    // Use all cores; this is a release-packaging command, not a
    // wrapper-fast-path operation.
    let workers = std::thread::available_parallelism()
        .map(|n| n.get() as u32)
        .unwrap_or(1);
    encoder
        .multithread(workers)
        .map_err(|e| SoldrError::Other(format!("zstd multithread: {e}")))?;

    {
        let mut builder = streaming::TarBuilder::new(&mut encoder);
        builder.mode(streaming::TarHeaderMode::Deterministic);

        // 1) every binary entry.
        for entry in &entries {
            append_file(&mut builder, &entry.source, &entry.archive_name)?;
        }

        // 2) manifest.json.
        let manifest_bytes = manifest.as_bytes();
        let mut header = streaming::TarHeader::new_gnu();
        header.set_size(manifest_bytes.len() as u64);
        header.set_mode(0o644);
        header.set_mtime(0);
        header.set_cksum();
        builder
            .append_data(&mut header, "manifest.json", manifest_bytes)
            .map_err(|e| SoldrError::Other(format!("append manifest.json: {e}")))?;

        builder
            .finish()
            .map_err(|e| SoldrError::Other(format!("tar finish: {e}")))?;
    }

    let writer = encoder
        .finish()
        .map_err(|e| SoldrError::Other(format!("zstd finish: {e}")))?;
    writer
        .into_inner()
        .map_err(|e| SoldrError::Other(format!("flush archive: {}", e.into_error())))?;

    let bytes = std::fs::metadata(output).map(|m| m.len()).unwrap_or(0);
    Ok(ArchiveReport {
        output: output.to_path_buf(),
        bytes,
        entries,
    })
}

/// Compress an already-staged release directory into a deterministic
/// `.tar.zst` archive using soldr's in-process zstd encoder.
pub fn build_stage_dir_archive(
    stage_dir: &Path,
    output: &Path,
) -> Result<ArchiveReport, SoldrError> {
    build_stage_dir_archive_with_level(stage_dir, output, ARCHIVE_ZSTD_LEVEL)
}

/// Same as [`build_stage_dir_archive`] with an explicit zstd compression level.
pub fn build_stage_dir_archive_with_level(
    stage_dir: &Path,
    output: &Path,
    zstd_level: i32,
) -> Result<ArchiveReport, SoldrError> {
    if !stage_dir.is_dir() {
        return Err(SoldrError::Other(format!(
            "stage directory not found: {}",
            stage_dir.display(),
        )));
    }
    if let Some(parent) = output.parent() {
        if !parent.as_os_str().is_empty() {
            std::fs::create_dir_all(parent).map_err(SoldrError::Io)?;
        }
    }

    let staged = collect_stage_files(stage_dir)?;
    if staged.is_empty() {
        return Err(SoldrError::Other(format!(
            "stage directory is empty: {}",
            stage_dir.display(),
        )));
    }

    let out_file = File::create(output)
        .map_err(|e| SoldrError::Other(format!("create {}: {e}", output.display())))?;
    let out_buf = BufWriter::with_capacity(4 * 1024 * 1024, out_file);
    let mut encoder = streaming::ZstdEncoder::new(out_buf, zstd_level)
        .map_err(|e| SoldrError::Other(format!("zstd init: {e}")))?;
    let workers = std::thread::available_parallelism()
        .map(|n| n.get() as u32)
        .unwrap_or(1);
    encoder
        .multithread(workers)
        .map_err(|e| SoldrError::Other(format!("zstd multithread: {e}")))?;

    let mut entries = Vec::with_capacity(staged.len());
    {
        let mut builder = streaming::TarBuilder::new(&mut encoder);
        builder.mode(streaming::TarHeaderMode::Deterministic);
        for (archive_name, source) in &staged {
            append_stage_file(&mut builder, source, archive_name)?;
            entries.push(ArchiveEntry {
                archive_name: archive_name.clone(),
                source: source.clone(),
                sha256: None,
            });
        }
        builder
            .finish()
            .map_err(|e| SoldrError::Other(format!("tar finish: {e}")))?;
    }

    let writer = encoder
        .finish()
        .map_err(|e| SoldrError::Other(format!("zstd finish: {e}")))?;
    writer
        .into_inner()
        .map_err(|e| SoldrError::Other(format!("flush archive: {}", e.into_error())))?;

    let bytes = std::fs::metadata(output).map(|m| m.len()).unwrap_or(0);
    Ok(ArchiveReport {
        output: output.to_path_buf(),
        bytes,
        entries,
    })
}

pub fn extract_archive(input: &Path, extract_dir: &Path) -> Result<usize, SoldrError> {
    std::fs::create_dir_all(extract_dir)
        .map_err(|e| SoldrError::Other(format!("create {}: {e}", extract_dir.display())))?;
    let file = File::open(input)
        .map_err(|e| SoldrError::Other(format!("open {}: {e}", input.display())))?;
    let decoder = streaming::ZstdDecoder::new(file)
        .map_err(|e| SoldrError::Other(format!("zstd decode {}: {e}", input.display())))?;
    let mut archive = streaming::TarArchive::new(decoder);
    let mut count = 0usize;
    for entry in archive
        .entries()
        .map_err(|e| SoldrError::Other(format!("read tar {}: {e}", input.display())))?
    {
        let mut entry = entry.map_err(|e| SoldrError::Other(format!("read tar entry: {e}")))?;
        entry.unpack_in(extract_dir).map_err(|e| {
            SoldrError::Other(format!("extract into {}: {e}", extract_dir.display()))
        })?;
        count += 1;
    }
    Ok(count)
}

fn collect_stage_files(stage_dir: &Path) -> Result<Vec<(String, PathBuf)>, SoldrError> {
    let mut out = Vec::new();
    collect_stage_files_inner(stage_dir, stage_dir, &mut out)?;
    out.sort_by(|a, b| a.0.cmp(&b.0));
    Ok(out)
}

fn collect_stage_files_inner(
    root: &Path,
    dir: &Path,
    out: &mut Vec<(String, PathBuf)>,
) -> Result<(), SoldrError> {
    let read = std::fs::read_dir(dir)
        .map_err(|e| SoldrError::Other(format!("read dir {}: {e}", dir.display())))?;
    for entry in read {
        let entry =
            entry.map_err(|e| SoldrError::Other(format!("read dir {}: {e}", dir.display())))?;
        let path = entry.path();
        let file_type = entry
            .file_type()
            .map_err(|e| SoldrError::Other(format!("stat {}: {e}", path.display())))?;
        if file_type.is_dir() {
            collect_stage_files_inner(root, &path, out)?;
        } else if file_type.is_file() {
            let rel = path
                .strip_prefix(root)
                .map_err(|e| SoldrError::Other(format!("stage path escape: {e}")))?;
            let archive_name = rel
                .to_string_lossy()
                .replace(std::path::MAIN_SEPARATOR, "/");
            out.push((archive_name, path));
        }
    }
    Ok(())
}

fn append_stage_file<W: Write>(
    builder: &mut streaming::TarBuilder<W>,
    source: &Path,
    archive_name: &str,
) -> Result<(), SoldrError> {
    let meta = std::fs::metadata(source)
        .map_err(|e| SoldrError::Other(format!("stat {}: {e}", source.display())))?;
    let mut file = File::open(source)
        .map_err(|e| SoldrError::Other(format!("open {}: {e}", source.display())))?;
    let mut header = streaming::TarHeader::new_gnu();
    header.set_size(meta.len());
    header.set_mode(stage_file_mode(archive_name));
    header.set_mtime(0);
    header.set_cksum();
    builder
        .append_data(&mut header, archive_name, &mut file)
        .map_err(|e| SoldrError::Other(format!("append {archive_name}: {e}")))?;
    Ok(())
}

fn stage_file_mode(archive_name: &str) -> u32 {
    let lower = archive_name.to_ascii_lowercase();
    if lower == "manifest.json" || lower.ends_with(".pdb") {
        0o644
    } else {
        0o755
    }
}

fn append_file<W: Write>(
    builder: &mut streaming::TarBuilder<W>,
    source: &Path,
    archive_name: &str,
) -> Result<(), SoldrError> {
    let meta = std::fs::metadata(source)
        .map_err(|e| SoldrError::Other(format!("stat {}: {e}", source.display())))?;
    let mut file = File::open(source)
        .map_err(|e| SoldrError::Other(format!("open {}: {e}", source.display())))?;
    let mut header = streaming::TarHeader::new_gnu();
    header.set_size(meta.len());
    // Mark every binary executable: even on Windows the mode is
    // ignored at extract time, but POSIX consumers (the Linux/macOS
    // tar fallbacks in setup-soldr) need 0o755 to run them straight
    // out of the archive.
    header.set_mode(0o755);
    header.set_mtime(0);
    header.set_cksum();
    builder
        .append_data(&mut header, archive_name, &mut file)
        .map_err(|e| SoldrError::Other(format!("append {archive_name}: {e}")))?;
    Ok(())
}

fn render_manifest(sources: &ArchiveSources, entries: &[ArchiveEntry]) -> String {
    let mut json = String::new();
    json.push_str("{\n");
    json.push_str(&format!(
        "  \"schema_version\": {ARCHIVE_MANIFEST_SCHEMA_VERSION},\n",
    ));
    json.push_str(&format!(
        "  \"soldr_version\": \"{}\",\n",
        json_escape(&sources.soldr_version),
    ));
    json.push_str(&format!(
        "  \"target\": \"{}\",\n",
        json_escape(sources.target_triple.as_str()),
    ));
    json.push_str(&format!(
        "  \"zccache_version\": \"{}\",\n",
        json_escape(EMBEDDED_ZCCACHE_VERSION),
    ));
    json.push_str("  \"entries\": [\n");
    for (i, entry) in entries.iter().enumerate() {
        let comma = if i + 1 == entries.len() { "" } else { "," };
        let sha = entry.sha256.as_deref().unwrap_or("");
        json.push_str(&format!(
            "    {{ \"name\": \"{}\", \"sha256\": \"{}\" }}{comma}\n",
            json_escape(&entry.archive_name),
            json_escape(sha),
        ));
    }
    json.push_str("  ]\n");
    json.push_str("}\n");
    json
}

fn json_escape(value: &str) -> String {
    let mut out = String::with_capacity(value.len());
    for ch in value.chars() {
        match ch {
            '"' => out.push_str("\\\""),
            '\\' => out.push_str("\\\\"),
            '\n' => out.push_str("\\n"),
            '\r' => out.push_str("\\r"),
            '\t' => out.push_str("\\t"),
            c if (c as u32) < 0x20 => out.push_str(&format!("\\u{:04x}", c as u32)),
            c => out.push(c),
        }
    }
    out
}

fn sha256_of_file(path: &Path) -> Result<String, SoldrError> {
    use kernal_api::hash::sha256_reader;
    let file =
        File::open(path).map_err(|e| SoldrError::Other(format!("open {}: {e}", path.display())))?;
    sha256_reader(file, u64::MAX)
        .map(|digest| digest.to_hex())
        .map_err(|e| SoldrError::Other(format!("hash {}: {e}", path.display())))
}

#[cfg(test)]
#[path = "archive_cmd_tests.rs"]
mod tests;
