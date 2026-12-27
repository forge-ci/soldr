//! Sibling worktree `target/` registry and git unit seeder (forge-ci/soldr#4636).
//!
//! Harvests finished registry and git dependency units from a sibling worktree's
//! `target/` directory into a fresh worktree's `target/` directory:
//! - Only units whose `.d` dep-info sources all lie under `CARGO_HOME` or the
//!   sibling `target/` dir are eligible (NEVER first-party workspace/path units).
//! - Any unit whose artifact bytes contain the sibling checkout root is skipped.
//! - Refuses loudly when sibling and destination resolve different `CARGO_HOME`s.
//! - Preserves exact nanosecond mtimes via `zccache::core::mtime::stamp_mtime`.
//! - Rewrites recorded `OUT_DIR` / sibling target prefixes in `.d` and
//!   build-script metadata files.
//! - Uses copy-on-write reflinks falling back to regular copies — NEVER hardlinks
//!   (obeying #4382).
//! - Stages per unit and commits `.fingerprint/<unit>` last so an interrupted
//!   seed leaves a valid, buildable `target/` directory.

use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::io;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

use crate::core::SoldrError;

pub(crate) use super::cook_sibling_seed_build_dir::maybe_auto_seed_from_sibling;
#[cfg(test)]
pub(crate) use super::cook_sibling_seed_build_dir::{auto_seed_for_workspace, AutoSeedInputs};

use super::cook_sibling_seed_build_dir::{has_build_dir_new_layout, seed_build_dir_new_layout};

/// Options for seeding a destination worktree target dir from a sibling.
#[derive(Debug, Clone)]
pub struct SiblingSeedOptions {
    /// Sibling worktree root (used to detect leaked checkout paths in artifacts).
    pub sibling_workspace: PathBuf,
    /// Sibling `target/` root directory.
    pub sibling_target: PathBuf,
    /// Destination `target/` root directory.
    pub dest_target: PathBuf,
    /// Optional target triple subdirectory (e.g. `x86_64-unknown-linux-gnu`).
    pub target_triple: Option<crate::core::TargetSpec>,
    /// Cargo profile directory name (`debug`, `release`, or custom profile).
    pub profile: String,
    /// Resolved `CARGO_HOME` for the destination build.
    pub dest_cargo_home: PathBuf,
    /// Optional explicit sibling `CARGO_HOME`; when `None`, inferred from
    /// sibling `.d` dep-info paths under `registry/` or `git/`.
    pub sibling_cargo_home: Option<PathBuf>,
}

/// Summary report returned by [`seed_registry_and_git_units_from_sibling`].
#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub struct SiblingSeedReport {
    pub units_seeded: u64,
    pub units_skipped_first_party: u64,
    pub units_skipped_path_leak: u64,
    pub units_skipped_existing: u64,
    pub files_materialized: u64,
    pub files_reflinked: u64,
    pub files_copied: u64,
    pub elapsed_ms: u64,
}

#[derive(Debug, Clone)]
struct UnitCandidate {
    /// Unit directory stem matching `.fingerprint/<unit_id>` (e.g. `serde-aaa111`).
    unit_id: String,
    /// Dep-info file `<deps>/<stem>.d`.
    dep_info_path: PathBuf,
    /// All sibling artifact files under `deps/` sharing `<stem>.*`.
    dep_files: Vec<PathBuf>,
    /// Optional `.fingerprint/<unit_id>` directory.
    fingerprint_dir: Option<PathBuf>,
    /// Optional `build/<unit_id>` directory referenced by dep-info.
    build_dir: Option<PathBuf>,
}

/// Discover sibling git worktrees for `workspace_root` via `git worktree list --porcelain`.
pub fn discover_sibling_worktrees(workspace_root: &Path) -> Result<Vec<PathBuf>, SoldrError> {
    let mut cmd = std::process::Command::new("git");
    cmd.current_dir(workspace_root)
        .args(["worktree", "list", "--porcelain"]);
    let output = crate::platform::wait::output_for(&mut cmd, Duration::from_secs(10))
        .map_err(|err| SoldrError::Other(format!("git worktree list failed: {err}")))?;
    if !output.status.success() {
        return Err(SoldrError::Other(format!(
            "git worktree list exited with {}: {}",
            output.status,
            String::from_utf8_lossy(&output.stderr).trim()
        )));
    }
    let self_canon = normalize_path(workspace_root);
    let stdout = String::from_utf8_lossy(&output.stdout);
    let worktrees: Vec<(PathBuf, PathBuf)> = stdout
        .lines()
        .filter_map(|line| line.strip_prefix("worktree "))
        .map(|rest| {
            let candidate = PathBuf::from(rest.trim());
            let canon = normalize_path(&candidate);
            (candidate, canon)
        })
        .filter(|(candidate, _)| candidate.is_dir())
        .collect();
    // Identify the worktree containing `workspace_root` (deepest matching prefix)
    // so a nested standalone workspace such as `dylints/soldr_dylints` never treats
    // its own parent repository root as a sibling worktree, and maps true sibling
    // worktrees to the matching nested subdirectory instead of their root.
    let containing = worktrees
        .iter()
        .filter(|(_, canon)| self_canon.starts_with(canon))
        .max_by_key(|(_, canon)| canon.components().count())
        .map(|(_, canon)| canon.clone());
    let nested_rel = containing
        .as_deref()
        .and_then(|root| self_canon.strip_prefix(root).ok())
        .filter(|rel| !rel.as_os_str().is_empty())
        .map(Path::to_path_buf);

    let mut siblings = Vec::new();
    for (candidate, canon) in worktrees {
        if containing.as_deref() == Some(canon.as_path()) || canon == self_canon {
            continue;
        }
        let mapped = match &nested_rel {
            Some(rel) => candidate.join(rel),
            None => candidate,
        };
        if mapped.is_dir() && normalize_path(&mapped) != self_canon {
            siblings.push(mapped);
        }
    }
    Ok(siblings)
}

/// Seed eligible registry and git units from a sibling target dir into `dest_target`.
pub fn seed_registry_and_git_units_from_sibling(
    opts: &SiblingSeedOptions,
) -> Result<SiblingSeedReport, SoldrError> {
    seed_with_unit_hook(opts, |_unit_id| Ok(()))
}

/// Internal testable entrypoint allowing deterministic fault injection before a
/// unit commits so interrupted-seed safety is verified without signals/sleeps.
fn seed_with_unit_hook<F>(
    opts: &SiblingSeedOptions,
    mut before_unit_commit: F,
) -> Result<SiblingSeedReport, SoldrError>
where
    F: FnMut(&str) -> Result<(), SoldrError>,
{
    let started = Instant::now();
    let target_triple_str = opts
        .target_triple
        .as_ref()
        .map(crate::core::TargetSpec::triple);
    let src_profile = resolve_profile_dir(
        &opts.sibling_target,
        target_triple_str.as_deref(),
        &opts.profile,
    );
    let dst_profile = resolve_profile_dir(
        &opts.dest_target,
        target_triple_str.as_deref(),
        &opts.profile,
    );
    let src_deps = src_profile.join("deps");
    let has_legacy_deps = src_deps.is_dir();
    let has_new_build_dir = has_build_dir_new_layout(&src_profile);
    if !has_legacy_deps && !has_new_build_dir {
        return Ok(SiblingSeedReport {
            elapsed_ms: started.elapsed().as_millis() as u64,
            ..SiblingSeedReport::default()
        });
    }

    let sibling_ws_norm = normalize_path(&opts.sibling_workspace);
    let sibling_target_norm = normalize_path(&opts.sibling_target);
    let dest_cargo_home_norm = normalize_path(&opts.dest_cargo_home);

    let dep_files = if has_legacy_deps {
        let files = collect_dep_info_files(&src_deps)?;
        let detected_cargo_homes = collect_detected_cargo_homes(&files)?;
        verify_cargo_home_identity(
            opts.sibling_cargo_home.as_deref(),
            &detected_cargo_homes,
            &dest_cargo_home_norm,
        )?;
        files
    } else {
        Vec::new()
    };

    fs::create_dir_all(&dst_profile)?;
    cleanup_stale_staging_dirs(&dst_profile);
    let _lock = acquire_seed_lock(&opts.dest_target)?;

    let reflink_supported = AtomicBool::new(true);
    let mut report = SiblingSeedReport::default();

    for dep_info_path in dep_files {
        let sources = parse_dep_info_sources(&dep_info_path)?;
        if sources.is_empty()
            || !all_sources_are_registry_or_git(
                &sources,
                &dest_cargo_home_norm,
                &sibling_target_norm,
                &sibling_ws_norm,
            )
        {
            report.units_skipped_first_party += 1;
            continue;
        }
        let Some(candidate) = build_unit_candidate(&src_profile, &dep_info_path, &sources)? else {
            continue;
        };
        if dst_profile
            .join(".fingerprint")
            .join(&candidate.unit_id)
            .is_dir()
        {
            report.units_skipped_existing += 1;
            continue;
        }
        if unit_contains_sibling_workspace_path(&candidate, &sibling_ws_norm, &sibling_target_norm)?
        {
            report.units_skipped_path_leak += 1;
            continue;
        }

        stage_and_commit_unit(
            &candidate,
            &src_profile,
            &dst_profile,
            &opts.sibling_target,
            &opts.dest_target,
            &reflink_supported,
            &mut report,
            &mut before_unit_commit,
        )?;
        report.units_seeded += 1;
    }

    if has_new_build_dir {
        seed_build_dir_new_layout(
            opts,
            &src_profile,
            &dst_profile,
            &sibling_ws_norm,
            &sibling_target_norm,
            &dest_cargo_home_norm,
            &reflink_supported,
            &mut report,
            &mut before_unit_commit,
        )?;
    }

    report.elapsed_ms = started.elapsed().as_millis() as u64;
    Ok(report)
}

/// CLI entrypoint for `soldr cook --from <sibling>`.
pub(crate) fn run_cook_from_sibling(
    manifest_dir: &Path,
    from_sibling: &Path,
    target_triple: Option<&str>,
    profile: &str,
) -> Result<SiblingSeedReport, SoldrError> {
    let (sibling_workspace, sibling_target) = resolve_sibling_paths(from_sibling)?;
    let dest_target = crate::core::EnvKey::CargoTargetDir
        .get_os()
        .filter(|v| !v.is_empty())
        .map(PathBuf::from)
        .unwrap_or_else(|| manifest_dir.join("target"));
    let dest_cargo_home = resolve_active_cargo_home()?;
    let parsed_target = target_triple
        .map(crate::core::TargetSpec::parse)
        .transpose()
        .map_err(|err| SoldrError::Other(format!("invalid sibling-seed target: {err}")))?;
    seed_registry_and_git_units_from_sibling(&SiblingSeedOptions {
        sibling_workspace,
        sibling_target,
        dest_target,
        target_triple: parsed_target,
        profile: profile.to_owned(),
        dest_cargo_home,
        sibling_cargo_home: None,
    })
}

fn resolve_sibling_paths(from_sibling: &Path) -> Result<(PathBuf, PathBuf), SoldrError> {
    if !from_sibling.is_dir() {
        return Err(SoldrError::Other(format!(
            "soldr cook --from: sibling path does not exist or is not a directory: {}",
            from_sibling.display()
        )));
    }
    if from_sibling.join("Cargo.toml").is_file() {
        Ok((from_sibling.to_path_buf(), from_sibling.join("target")))
    } else if from_sibling.join("debug").is_dir() || from_sibling.join("release").is_dir() {
        let ws = from_sibling.parent().unwrap_or(from_sibling).to_path_buf();
        Ok((ws, from_sibling.to_path_buf()))
    } else {
        Ok((from_sibling.to_path_buf(), from_sibling.join("target")))
    }
}

pub(super) fn resolve_active_cargo_home() -> Result<PathBuf, SoldrError> {
    if let Some(raw) = crate::core::toolchain_homes::ToolchainEnv::from_process()
        .cargo_home
        .filter(|v| !v.is_empty())
    {
        return Ok(PathBuf::from(raw));
    }
    crate::core::EnvKey::Home
        .get_os()
        .or_else(|| crate::core::EnvKey::Userprofile.get_os())
        .filter(|v| !v.is_empty())
        .map(|h| PathBuf::from(h).join(".cargo"))
        .ok_or_else(|| SoldrError::Other("cannot resolve CARGO_HOME (HOME unset)".into()))
}

pub(super) fn resolve_profile_dir(
    target_root: &Path,
    triple: Option<&str>,
    profile: &str,
) -> PathBuf {
    match triple {
        Some(t) if !t.is_empty() => target_root.join(t).join(profile),
        _ => target_root.join(profile),
    }
}

pub(super) fn normalize_path(path: &Path) -> PathBuf {
    fs::canonicalize(path).unwrap_or_else(|_| path.to_path_buf())
}

fn collect_dep_info_files(deps_dir: &Path) -> Result<Vec<PathBuf>, SoldrError> {
    let mut files = Vec::new();
    for entry in fs::read_dir(deps_dir)? {
        let entry = entry?;
        let path = entry.path();
        if path.extension().and_then(|e| e.to_str()) == Some("d") && path.is_file() {
            files.push(path);
        }
    }
    files.sort();
    Ok(files)
}

pub(super) fn parse_dep_info_sources(dep_info_path: &Path) -> Result<Vec<PathBuf>, SoldrError> {
    let content = fs::read_to_string(dep_info_path)?;
    let mut sources = Vec::new();
    for line in content.lines() {
        let line = line.trim();
        if line.is_empty() || line.starts_with('#') {
            continue;
        }
        let Some((_lhs, rhs)) = split_dep_info_rule(line) else {
            continue;
        };
        for token in split_escaped_paths(rhs) {
            if !token.is_empty() {
                sources.push(PathBuf::from(token));
            }
        }
    }
    Ok(sources)
}

fn split_dep_info_rule(line: &str) -> Option<(&str, &str)> {
    let bytes = line.as_bytes();
    for i in 0..bytes.len() {
        if bytes[i] == b':' {
            let after = bytes.get(i + 1).copied();
            if matches!(after, None | Some(b' ') | Some(b'\t')) {
                return Some((&line[..i], &line[i + 1..]));
            }
        }
    }
    None
}

fn split_escaped_paths(rhs: &str) -> Vec<String> {
    let mut out = Vec::new();
    let mut cur = String::new();
    let mut chars = rhs.chars().peekable();
    while let Some(ch) = chars.next() {
        if ch == '\\' {
            if let Some(&next) = chars.peek() {
                if next == ' ' {
                    cur.push(chars.next().unwrap());
                    continue;
                }
            }
            cur.push(ch);
        } else if ch.is_whitespace() {
            if !cur.is_empty() {
                out.push(std::mem::take(&mut cur));
            }
        } else {
            cur.push(ch);
        }
    }
    if !cur.is_empty() {
        out.push(cur);
    }
    out
}

fn infer_cargo_home_from_source(path: &Path) -> Option<PathBuf> {
    let raw = path.to_string_lossy();
    for marker in [
        "/registry/src/",
        "\\registry\\src\\",
        "/git/checkouts/",
        "\\git\\checkouts\\",
    ] {
        if let Some(idx) = raw.find(marker) {
            if idx > 0 {
                return Some(normalize_path(Path::new(&raw[..idx])));
            }
        }
    }
    None
}

pub(super) fn collect_detected_cargo_homes(
    dep_files: &[PathBuf],
) -> Result<BTreeSet<PathBuf>, SoldrError> {
    let mut homes = BTreeSet::new();
    for dep in dep_files {
        for src in parse_dep_info_sources(dep)? {
            if let Some(home) = infer_cargo_home_from_source(&src) {
                homes.insert(home);
            }
        }
    }
    Ok(homes)
}

pub(super) fn verify_cargo_home_identity(
    explicit_sibling_home: Option<&Path>,
    detected_homes: &BTreeSet<PathBuf>,
    dest_cargo_home_norm: &Path,
) -> Result<(), SoldrError> {
    if let Some(explicit) = explicit_sibling_home {
        let sib_norm = normalize_path(explicit);
        if sib_norm != dest_cargo_home_norm {
            return Err(SoldrError::Other(format!(
                "refusing sibling target seed: CARGO_HOME mismatch (sibling={}, dest={})",
                sib_norm.display(),
                dest_cargo_home_norm.display()
            )));
        }
    }
    for detected in detected_homes {
        if detected != dest_cargo_home_norm {
            return Err(SoldrError::Other(format!(
                "refusing sibling target seed: CARGO_HOME mismatch (sibling dep-info uses {}, dest CARGO_HOME is {})",
                detected.display(),
                dest_cargo_home_norm.display()
            )));
        }
    }
    Ok(())
}

pub(super) fn all_sources_are_registry_or_git(
    sources: &[PathBuf],
    dest_cargo_home_norm: &Path,
    sibling_target_norm: &Path,
    sibling_ws_norm: &Path,
) -> bool {
    let mut saw_cargo_home_source = false;
    for src in sources {
        let norm = normalize_path(src);
        let in_cargo_home = norm.starts_with(dest_cargo_home_norm)
            || infer_cargo_home_from_source(&norm).as_deref() == Some(dest_cargo_home_norm);
        if in_cargo_home {
            saw_cargo_home_source = true;
            continue;
        }
        if norm.starts_with(sibling_target_norm) {
            continue;
        }
        if norm.starts_with(sibling_ws_norm) {
            return false;
        }
        return false;
    }
    saw_cargo_home_source
}

fn unit_id_from_dep_stem(stem: &str) -> String {
    stem.strip_prefix("lib").unwrap_or(stem).to_owned()
}

fn build_unit_candidate(
    src_profile: &Path,
    dep_info_path: &Path,
    sources: &[PathBuf],
) -> Result<Option<UnitCandidate>, SoldrError> {
    let Some(stem) = dep_info_path.file_stem().and_then(|s| s.to_str()) else {
        return Ok(None);
    };
    let deps_dir = src_profile.join("deps");
    let prefix = format!("{stem}.");
    let mut dep_files = Vec::new();
    for entry in fs::read_dir(&deps_dir)? {
        let entry = entry?;
        let path = entry.path();
        if !path.is_file() {
            continue;
        }
        if let Some(name) = path.file_name().and_then(|n| n.to_str()) {
            if name.starts_with(&prefix) {
                dep_files.push(path);
            }
        }
    }
    dep_files.sort();
    if dep_files.is_empty() {
        return Ok(None);
    }

    let unit_id = unit_id_from_dep_stem(stem);
    let fp_candidate = src_profile.join(".fingerprint").join(&unit_id);
    let fingerprint_dir = fp_candidate.is_dir().then_some(fp_candidate);

    let build_root = src_profile.join("build");
    let build_candidate = build_root.join(&unit_id);
    let build_dir = if build_candidate.is_dir()
        && sources
            .iter()
            .any(|s| normalize_path(s).starts_with(normalize_path(&build_candidate)))
    {
        Some(build_candidate)
    } else {
        None
    };

    Ok(Some(UnitCandidate {
        unit_id,
        dep_info_path: dep_info_path.to_path_buf(),
        dep_files,
        fingerprint_dir,
        build_dir,
    }))
}

fn unit_contains_sibling_workspace_path(
    candidate: &UnitCandidate,
    sibling_ws_norm: &Path,
    sibling_target_norm: &Path,
) -> Result<bool, SoldrError> {
    let ws_bytes = sibling_ws_norm.to_string_lossy().into_owned().into_bytes();
    let target_bytes = sibling_target_norm
        .to_string_lossy()
        .into_owned()
        .into_bytes();
    if ws_bytes.is_empty() {
        return Ok(false);
    }

    for file in &candidate.dep_files {
        if file == &candidate.dep_info_path {
            // Dep-info files may reference sibling_target/build/<unit>/out/...
            // which we rewrite; reject only if they contain a non-target sibling ws path.
            let bytes = fs::read(file)?;
            if contains_non_target_workspace_bytes(&bytes, &ws_bytes, &target_bytes) {
                return Ok(true);
            }
            continue;
        }
        // Binary artifacts (.rlib, .rmeta, .so, .dll, etc.) must NEVER contain
        // the sibling checkout path at all.
        let bytes = fs::read(file)?;
        if contains_subslice(&bytes, &ws_bytes) {
            return Ok(true);
        }
    }
    Ok(false)
}

pub(super) fn contains_subslice(haystack: &[u8], needle: &[u8]) -> bool {
    if needle.is_empty() || needle.len() > haystack.len() {
        return false;
    }
    haystack.windows(needle.len()).any(|w| w == needle)
}

pub(super) fn contains_non_target_workspace_bytes(
    haystack: &[u8],
    ws: &[u8],
    target: &[u8],
) -> bool {
    if ws.is_empty() || ws.len() > haystack.len() {
        return false;
    }
    let mut i = 0;
    while i + ws.len() <= haystack.len() {
        if &haystack[i..i + ws.len()] == ws {
            let is_target = !target.is_empty()
                && i + target.len() <= haystack.len()
                && &haystack[i..i + target.len()] == target;
            if !is_target {
                return true;
            }
            i += target.len();
        } else {
            i += 1;
        }
    }
    false
}

#[expect(
    clippy::too_many_arguments,
    reason = "sibling seed staging threads candidate, paths, lock, and commit callback"
)]
fn stage_and_commit_unit<F>(
    candidate: &UnitCandidate,
    src_profile: &Path,
    dst_profile: &Path,
    sibling_target: &Path,
    dest_target: &Path,
    reflink_supported: &AtomicBool,
    report: &mut SiblingSeedReport,
    before_unit_commit: &mut F,
) -> Result<(), SoldrError>
where
    F: FnMut(&str) -> Result<(), SoldrError>,
{
    let stage =
        kernal_api::fs::TemporaryDirectory::in_directory(dst_profile, ".soldr-seed-stage-")?;
    let mut staged_moves: BTreeMap<PathBuf, PathBuf> = BTreeMap::new();
    let mut staged_fp_dir: Option<(PathBuf, PathBuf)> = None;

    let sib_target_str = sibling_target.to_string_lossy();
    let dst_target_str = dest_target.to_string_lossy();

    // 1. Stage deps/ files
    for src_file in &candidate.dep_files {
        let rel = src_file
            .strip_prefix(src_profile)
            .map_err(|e| SoldrError::Other(e.to_string()))?;
        let staged_path = stage.path().join(rel);
        let final_path = dst_profile.join(rel);
        let rewrite = src_file == &candidate.dep_info_path;
        stage_single_file(
            src_file,
            &staged_path,
            rewrite,
            &sib_target_str,
            &dst_target_str,
            reflink_supported,
            report,
        )?;
        staged_moves.insert(staged_path, final_path);
    }

    // 2. Stage build/<unit_id>/ files if present
    if let Some(src_build_dir) = &candidate.build_dir {
        for src_file in walk_regular_files(src_build_dir)? {
            let rel = src_file
                .strip_prefix(src_profile)
                .map_err(|e| SoldrError::Other(e.to_string()))?;
            let staged_path = stage.path().join(rel);
            let final_path = dst_profile.join(rel);
            let name = src_file.file_name().and_then(|n| n.to_str()).unwrap_or("");
            let rewrite = matches!(name, "root-output" | "output");
            stage_single_file(
                &src_file,
                &staged_path,
                rewrite,
                &sib_target_str,
                &dst_target_str,
                reflink_supported,
                report,
            )?;
            staged_moves.insert(staged_path, final_path);
        }
    }

    // 3. Stage .fingerprint/<unit_id>/ directory (committed LAST for crash safety)
    if let Some(src_fp_dir) = &candidate.fingerprint_dir {
        let rel_dir = src_fp_dir
            .strip_prefix(src_profile)
            .map_err(|e| SoldrError::Other(e.to_string()))?;
        let staged_dir = stage.path().join(rel_dir);
        fs::create_dir_all(&staged_dir)?;
        for src_file in walk_regular_files(src_fp_dir)? {
            let rel = src_file
                .strip_prefix(src_profile)
                .map_err(|e| SoldrError::Other(e.to_string()))?;
            let staged_path = stage.path().join(rel);
            stage_single_file(
                &src_file,
                &staged_path,
                false,
                &sib_target_str,
                &dst_target_str,
                reflink_supported,
                report,
            )?;
        }
        staged_fp_dir = Some((staged_dir, dst_profile.join(rel_dir)));
    }

    // Hook fires AFTER staging and BEFORE moving any file into dest_profile.
    // Dropping `stage` on error leaves dest_profile completely untouched for this unit.
    before_unit_commit(&candidate.unit_id)?;

    for (src, dst) in staged_moves {
        if let Some(parent) = dst.parent() {
            fs::create_dir_all(parent)?;
        }
        fs::rename(&src, &dst)?;
    }
    if let Some((src_dir, dst_dir)) = staged_fp_dir {
        if let Some(parent) = dst_dir.parent() {
            fs::create_dir_all(parent)?;
        }
        fs::rename(&src_dir, &dst_dir)?;
    }
    Ok(())
}

pub(super) fn stage_single_file(
    src: &Path,
    dst: &Path,
    rewrite_target_prefix: bool,
    sib_target: &str,
    dst_target: &str,
    reflink_supported: &AtomicBool,
    report: &mut SiblingSeedReport,
) -> Result<(), SoldrError> {
    if let Some(parent) = dst.parent() {
        fs::create_dir_all(parent)?;
    }
    let meta = fs::metadata(src)?;
    let src_mode = soldr_platform::fs::permissions::mode(src);
    let src_mtime = meta
        .modified()
        .ok()
        .map(zccache::core::mtime::FileTime::from_system_time);

    let mut copied_via_rewrite = false;
    if rewrite_target_prefix {
        if let Ok(text) = fs::read_to_string(src) {
            if text.contains(sib_target) {
                let rewritten = text.replace(sib_target, dst_target);
                fs::write(dst, rewritten.as_bytes())?;
                report.files_copied += 1;
                copied_via_rewrite = true;
            }
        }
    }

    if !copied_via_rewrite {
        let did_reflink = if reflink_supported.load(Ordering::Relaxed) {
            match soldr_platform::fs::reflink::reflink_file(src, dst) {
                Ok(()) => {
                    report.files_reflinked += 1;
                    true
                }
                Err(_) => {
                    reflink_supported.store(false, Ordering::Relaxed);
                    false
                }
            }
        } else {
            false
        };
        if !did_reflink {
            fs::copy(src, dst)?;
            report.files_copied += 1;
        }
    }

    let writable_mode = src_mode.map(|bits| (bits & 0o777) | 0o200);
    soldr_platform::fs::permissions::restore_mode(dst, writable_mode)?;
    if let Some(mtime) = src_mtime {
        zccache::core::mtime::stamp_mtime(dst, mtime)?;
    }
    report.files_materialized += 1;
    Ok(())
}

pub(super) fn walk_regular_files(root: &Path) -> io::Result<Vec<PathBuf>> {
    let mut files = Vec::new();
    let mut dirs = vec![root.to_path_buf()];
    while let Some(dir) = dirs.pop() {
        for entry in fs::read_dir(&dir)? {
            let entry = entry?;
            let ft = entry.file_type()?;
            if ft.is_dir() {
                dirs.push(entry.path());
            } else if ft.is_file() {
                files.push(entry.path());
            }
        }
    }
    files.sort();
    Ok(files)
}

fn cleanup_stale_staging_dirs(dst_profile: &Path) {
    let Ok(entries) = fs::read_dir(dst_profile) else {
        return;
    };
    for entry in entries.flatten() {
        let name = entry.file_name();
        if name.to_string_lossy().starts_with(".soldr-seed-stage-") && entry.path().is_dir() {
            let _ = fs::remove_dir_all(entry.path());
        }
    }
}

fn acquire_seed_lock(dest_target: &Path) -> Result<fs::File, SoldrError> {
    fs::create_dir_all(dest_target)?;
    let lock_path = dest_target.join(".soldr-sibling-seed.lock");
    let file = fs::OpenOptions::new()
        .create(true)
        .read(true)
        .write(true)
        .truncate(false)
        .open(&lock_path)?;
    crate::platform::wait::lock_exclusive_for(&file, crate::platform::wait::SHORT_LOCK)
        .map_err(|err| SoldrError::Other(format!("lock {}: {err}", lock_path.display())))?;
    Ok(file)
}

#[cfg(test)]
#[path = "cook_sibling_seed_tests.rs"]
mod tests;
