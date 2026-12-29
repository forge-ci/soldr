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

use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::fs;
use std::io;
use std::path::{Component, Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::time::{Duration, Instant};

use kernal_api::log::tracing;

use crate::core::SoldrError;

pub(crate) use super::cook_sibling_seed_build_dir::maybe_auto_seed_from_sibling;
#[cfg(test)]
pub(crate) use super::cook_sibling_seed_build_dir::{
    auto_seed_for_workspace, auto_seed_targets_for_workspace, resolve_workspace_root_from_manifest,
    AutoSeedInputs,
};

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
pub async fn discover_sibling_worktrees(workspace_root: &Path) -> Result<Vec<PathBuf>, SoldrError> {
    let git = crate::core::tools::git::Git::with_deadline(
        workspace_root,
        crate::core::tools::git::ProbeDeadline::Attestation,
    );
    let listed = git
        .worktree_roots()
        .await
        .map_err(|err| SoldrError::CommandFailed {
            message: format!("git worktree list failed: {err}"),
        })?;
    let self_canon = normalize_path(workspace_root);
    let worktrees: Vec<(PathBuf, PathBuf)> = listed
        .into_iter()
        .filter(|candidate| candidate.is_dir())
        .map(|candidate| {
            let canon = normalize_path(&candidate);
            (candidate, canon)
        })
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
    before_unit_commit: F,
) -> Result<SiblingSeedReport, SoldrError>
where
    F: Fn(&str) -> Result<(), SoldrError> + Sync,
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
    // MAT-04: acquire per-profile lock BEFORE cleaning stale staging dirs so
    // concurrent seeders never delete another lock-holder's active staging dir.
    let _lock = acquire_seed_lock(&dst_profile)?;
    cleanup_stale_staging_dirs(&dst_profile);

    let dest_target_norm = normalize_path(&opts.dest_target);
    let norm_sib_str = sibling_target_norm.to_string_lossy();
    let norm_dst_str = dest_target_norm.to_string_lossy();
    let raw_sib_str = opts.sibling_target.to_string_lossy();
    let target_rewrite = TargetRewrite::new(&norm_sib_str, &norm_dst_str, &raw_sib_str);

    let reflink_supported = AtomicBool::new(true);
    let mut report = SiblingSeedReport::default();

    if !dep_files.is_empty() {
        seed_legacy_deps_units(
            dep_files,
            &src_profile,
            &dst_profile,
            &sibling_ws_norm,
            &sibling_target_norm,
            &dest_cargo_home_norm,
            &target_rewrite,
            &reflink_supported,
            &mut report,
            &before_unit_commit,
        )?;
    }

    if has_new_build_dir {
        seed_build_dir_new_layout(
            opts,
            &src_profile,
            &dst_profile,
            &sibling_ws_norm,
            &sibling_target_norm,
            &dest_cargo_home_norm,
            &target_rewrite,
            &reflink_supported,
            &mut report,
            &before_unit_commit,
        )?;
    }

    report.elapsed_ms = started.elapsed().as_millis() as u64;
    Ok(report)
}

#[expect(
    clippy::too_many_arguments,
    reason = "legacy deps seeding threads profile dirs, normalized paths, rewrite config, and hook"
)]
fn seed_legacy_deps_units<F>(
    dep_files: Vec<PathBuf>,
    src_profile: &Path,
    dst_profile: &Path,
    sibling_ws_norm: &Path,
    sibling_target_norm: &Path,
    dest_cargo_home_norm: &Path,
    target_rewrite: &TargetRewrite<'_>,
    reflink_supported: &AtomicBool,
    report: &mut SiblingSeedReport,
    before_unit_commit: &F,
) -> Result<(), SoldrError>
where
    F: Fn(&str) -> Result<(), SoldrError>,
{
    let ws_bytes = sibling_ws_norm.to_string_lossy().into_owned().into_bytes();
    let target_bytes = sibling_target_norm
        .to_string_lossy()
        .into_owned()
        .into_bytes();
    let ws_finder = SubsliceFinder::new(&ws_bytes);
    let shared_stage =
        kernal_api::fs::TemporaryDirectory::in_directory(dst_profile, ".soldr-seed-stage-")?;
    let mut dir_cache: HashMap<PathBuf, PathBuf> = HashMap::new();

    for (unit_idx, dep_info_path) in dep_files.into_iter().enumerate() {
        let unit_stage = shared_stage.path().join(format!("legacy-{unit_idx}"));
        seed_one_legacy_dep_unit(
            &dep_info_path,
            src_profile,
            dst_profile,
            &unit_stage,
            sibling_ws_norm,
            sibling_target_norm,
            dest_cargo_home_norm,
            &ws_finder,
            &target_bytes,
            target_rewrite,
            reflink_supported,
            &mut dir_cache,
            report,
            before_unit_commit,
        )?;
    }
    Ok(())
}

#[expect(
    clippy::too_many_arguments,
    reason = "single legacy unit seeding threads paths, cached finder/dirs, rewrite config, and hook"
)]
fn seed_one_legacy_dep_unit<F>(
    dep_info_path: &Path,
    src_profile: &Path,
    dst_profile: &Path,
    unit_stage: &Path,
    sibling_ws_norm: &Path,
    sibling_target_norm: &Path,
    dest_cargo_home_norm: &Path,
    ws_finder: &SubsliceFinder<'_>,
    target_bytes: &[u8],
    target_rewrite: &TargetRewrite<'_>,
    reflink_supported: &AtomicBool,
    dir_cache: &mut HashMap<PathBuf, PathBuf>,
    report: &mut SiblingSeedReport,
    before_unit_commit: &F,
) -> Result<(), SoldrError>
where
    F: Fn(&str) -> Result<(), SoldrError>,
{
    let sources = match parse_dep_info_sources(dep_info_path) {
        Ok(sources) => sources,
        Err(err) if is_not_found_err(&err) => {
            tracing::debug!(dep = %dep_info_path.display(), "skipping vanished sibling dep-info");
            return Ok(());
        }
        Err(err) => return Err(err),
    };
    if sources.is_empty()
        || !all_sources_are_registry_or_git_cached(
            &sources,
            dest_cargo_home_norm,
            sibling_target_norm,
            sibling_ws_norm,
            dir_cache,
        )
    {
        report.units_skipped_first_party += 1;
        return Ok(());
    }
    let candidate = match build_unit_candidate(src_profile, dep_info_path, &sources) {
        Ok(Some(candidate)) => candidate,
        Ok(None) => return Ok(()),
        Err(err) if is_not_found_err(&err) => return Ok(()),
        Err(err) => return Err(err),
    };
    if dst_profile
        .join(".fingerprint")
        .join(&candidate.unit_id)
        .is_dir()
    {
        report.units_skipped_existing += 1;
        return Ok(());
    }
    match unit_contains_sibling_workspace_path(&candidate, ws_finder, target_bytes) {
        Ok(true) => {
            report.units_skipped_path_leak += 1;
            return Ok(());
        }
        Ok(false) => {}
        Err(err) if is_not_found_err(&err) => return Ok(()),
        Err(err) => return Err(err),
    }

    if stage_and_commit_unit(
        &candidate,
        src_profile,
        dst_profile,
        unit_stage,
        target_rewrite,
        reflink_supported,
        report,
        before_unit_commit,
    )? {
        report.units_seeded += 1;
    }
    Ok(())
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

#[expect(
    clippy::wildcard_enum_match_arm,
    reason = "path component normalization"
)]
fn lexically_normalize_path(path: &Path) -> PathBuf {
    let mut out = PathBuf::new();
    for component in path.components() {
        match component {
            Component::CurDir => {}
            Component::ParentDir => {
                out.pop();
            }
            other => out.push(other.as_os_str()),
        }
    }
    out
}

pub(super) fn normalize_path(path: &Path) -> PathBuf {
    fs::canonicalize(path).unwrap_or_else(|_| lexically_normalize_path(path))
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

pub(super) fn is_not_found_err(err: &SoldrError) -> bool {
    matches!(err, SoldrError::Io(io_err) if io_err.kind() == io::ErrorKind::NotFound)
}

pub(super) fn infer_cargo_home_raw(path: &Path) -> Option<String> {
    let raw = path.to_string_lossy();
    for marker in [
        "/registry/src/",
        "\\registry\\src\\",
        "/git/checkouts/",
        "\\git\\checkouts\\",
    ] {
        if let Some(idx) = raw.find(marker) {
            if idx > 0 {
                return Some(raw[..idx].to_owned());
            }
        }
    }
    None
}

fn infer_cargo_home_from_source_cached(
    path: &Path,
    dir_cache: &mut HashMap<PathBuf, PathBuf>,
) -> Option<PathBuf> {
    let raw = infer_cargo_home_raw(path)?;
    let raw_path = PathBuf::from(raw);
    if let Some(cached) = dir_cache.get(&raw_path) {
        return Some(cached.clone());
    }
    let norm = normalize_path(&raw_path);
    dir_cache.insert(raw_path, norm.clone());
    Some(norm)
}

pub(super) fn collect_detected_cargo_homes(
    dep_files: &[PathBuf],
) -> Result<BTreeSet<PathBuf>, SoldrError> {
    let mut raw_homes = BTreeSet::new();
    for dep in dep_files {
        let sources = match parse_dep_info_sources(dep) {
            Ok(sources) => sources,
            Err(err) if is_not_found_err(&err) => continue,
            Err(err) => return Err(err),
        };
        for src in &sources {
            if let Some(raw) = infer_cargo_home_raw(src) {
                raw_homes.insert(raw);
            }
        }
    }
    Ok(raw_homes
        .into_iter()
        .map(|raw| normalize_path(Path::new(&raw)))
        .collect())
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

fn normalize_path_with_dir_cache(
    path: &Path,
    dir_cache: &mut HashMap<PathBuf, PathBuf>,
) -> PathBuf {
    if let (Some(parent), Some(file_name)) = (path.parent(), path.file_name()) {
        if !parent.as_os_str().is_empty()
            && !path.components().any(|c| matches!(c, Component::ParentDir))
        {
            if let Some(cached_parent) = dir_cache.get(parent) {
                return cached_parent.join(file_name);
            }
            let norm_parent = normalize_path(parent);
            let joined = norm_parent.join(file_name);
            dir_cache.insert(parent.to_path_buf(), norm_parent);
            return joined;
        }
    }
    normalize_path(path)
}

pub(super) fn all_sources_are_registry_or_git_cached(
    sources: &[PathBuf],
    dest_cargo_home_norm: &Path,
    sibling_target_norm: &Path,
    sibling_ws_norm: &Path,
    dir_cache: &mut HashMap<PathBuf, PathBuf>,
) -> bool {
    let mut saw_cargo_home_source = false;
    for src in sources {
        // MAT-05 lexical fast-path: skip fs::canonicalize() for normal paths
        // already matching normalized CARGO_HOME or sibling target prefixes.
        let has_parent_dir = src.components().any(|c| matches!(c, Component::ParentDir));
        if !has_parent_dir {
            if src.starts_with(dest_cargo_home_norm) {
                saw_cargo_home_source = true;
                continue;
            }
            if src.starts_with(sibling_target_norm) {
                continue;
            }
        }
        let norm = normalize_path_with_dir_cache(src, dir_cache);
        let in_cargo_home = norm.starts_with(dest_cargo_home_norm)
            || infer_cargo_home_from_source_cached(&norm, dir_cache).as_deref()
                == Some(dest_cargo_home_norm);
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

#[cfg(test)]
pub(super) fn all_sources_are_registry_or_git(
    sources: &[PathBuf],
    dest_cargo_home_norm: &Path,
    sibling_target_norm: &Path,
    sibling_ws_norm: &Path,
) -> bool {
    let mut dir_cache = HashMap::new();
    all_sources_are_registry_or_git_cached(
        sources,
        dest_cargo_home_norm,
        sibling_target_norm,
        sibling_ws_norm,
        &mut dir_cache,
    )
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

/// Precomputed Boyer-Moore-Horspool subslice matcher for fast path-leak scans
/// across multi-GiB binary artifacts without extra crate dependencies (MAT-05).
pub(super) struct SubsliceFinder<'a> {
    needle: &'a [u8],
    skip: [usize; 256],
}

impl<'a> SubsliceFinder<'a> {
    pub(super) fn new(needle: &'a [u8]) -> Self {
        let len = needle.len();
        let mut skip = [len; 256];
        if len > 1 {
            for (idx, &byte) in needle[..len - 1].iter().enumerate() {
                skip[usize::from(byte)] = len - 1 - idx;
            }
        }
        Self { needle, skip }
    }

    pub(super) fn find_from(&self, haystack: &[u8], start: usize) -> Option<usize> {
        let n = self.needle.len();
        if n == 0 {
            return None;
        }
        let limit = haystack.len().checked_sub(n)?;
        if start > limit {
            return None;
        }
        let last = self.needle[n - 1];
        let prefix = &self.needle[..n - 1];
        let mut i = start;
        while i <= limit {
            let b = haystack[i + n - 1];
            if b == last && &haystack[i..i + n - 1] == prefix {
                return Some(i);
            }
            i += self.skip[usize::from(b)];
        }
        None
    }

    pub(super) fn is_empty(&self) -> bool {
        self.needle.is_empty()
    }

    pub(super) fn contains_in(&self, haystack: &[u8]) -> bool {
        self.find_from(haystack, 0).is_some()
    }
}

/// Target path prefix rewriter that handles both canonical (`sibling_target_norm`)
/// and raw (`opts.sibling_target`) spellings when symlinks differ (MAT-06).
pub(super) struct TargetRewrite<'a> {
    norm_from: &'a str,
    norm_to: &'a str,
    raw_from: Option<&'a str>,
}

impl<'a> TargetRewrite<'a> {
    pub(super) fn new(norm_from: &'a str, norm_to: &'a str, raw_from: &'a str) -> Self {
        let raw_from = (!raw_from.is_empty() && raw_from != norm_from).then_some(raw_from);
        Self {
            norm_from,
            norm_to,
            raw_from,
        }
    }

    pub(super) fn rewrite_text(&self, text: &str, json_escaped: bool) -> Option<String> {
        let mut updated: Option<String> = None;
        let apply = |acc: &mut Option<String>, from: &str, to: &str| {
            if from.is_empty() || from == to {
                return;
            }
            let current = acc.as_deref().unwrap_or(text);
            if current.contains(from) {
                *acc = Some(current.replace(from, to));
            }
        };
        apply(&mut updated, self.norm_from, self.norm_to);
        if let Some(raw) = self.raw_from {
            apply(&mut updated, raw, self.norm_to);
        }
        if json_escaped {
            if self.norm_from.contains('\\') {
                let from_esc = self.norm_from.replace('\\', "\\\\");
                let to_esc = self.norm_to.replace('\\', "\\\\");
                apply(&mut updated, &from_esc, &to_esc);
            }
            if let Some(raw) = self.raw_from {
                if raw.contains('\\') {
                    let from_esc = raw.replace('\\', "\\\\");
                    let to_esc = self.norm_to.replace('\\', "\\\\");
                    apply(&mut updated, &from_esc, &to_esc);
                }
            }
        }
        updated
    }
}

/// Thread-safe file counters for parallel unit staging (MAT-05).
#[derive(Default)]
pub(super) struct AtomicSeedCounters {
    pub(super) files_materialized: AtomicU64,
    pub(super) files_reflinked: AtomicU64,
    pub(super) files_copied: AtomicU64,
}

fn unit_contains_sibling_workspace_path(
    candidate: &UnitCandidate,
    ws_finder: &SubsliceFinder<'_>,
    target_bytes: &[u8],
) -> Result<bool, SoldrError> {
    if ws_finder.needle.is_empty() {
        return Ok(false);
    }

    for file in &candidate.dep_files {
        let bytes = fs::read(file)?;
        if file == &candidate.dep_info_path {
            // Dep-info files may reference sibling_target/build/<unit>/out/...
            // which we rewrite; reject only if they contain a non-target sibling ws path.
            if contains_non_target_workspace_bytes_with_finder(&bytes, ws_finder, target_bytes) {
                return Ok(true);
            }
            continue;
        }
        // Binary artifacts (.rlib, .rmeta, .so, .dll, etc.) must NEVER contain
        // the sibling checkout path at all.
        if ws_finder.contains_in(&bytes) {
            return Ok(true);
        }
    }
    Ok(false)
}

#[cfg(test)]
pub(super) fn contains_subslice(haystack: &[u8], needle: &[u8]) -> bool {
    SubsliceFinder::new(needle).contains_in(haystack)
}

pub(super) fn contains_non_target_workspace_bytes_with_finder(
    haystack: &[u8],
    ws_finder: &SubsliceFinder<'_>,
    target: &[u8],
) -> bool {
    if ws_finder.needle.is_empty() || ws_finder.needle.len() > haystack.len() {
        return false;
    }
    let mut i = 0;
    while let Some(pos) = ws_finder.find_from(haystack, i) {
        let is_target = !target.is_empty()
            && pos + target.len() <= haystack.len()
            && &haystack[pos..pos + target.len()] == target;
        if !is_target {
            return true;
        }
        i = pos + target.len();
    }
    false
}

#[cfg(test)]
pub(super) fn contains_non_target_workspace_bytes(
    haystack: &[u8],
    ws: &[u8],
    target: &[u8],
) -> bool {
    let finder = SubsliceFinder::new(ws);
    contains_non_target_workspace_bytes_with_finder(haystack, &finder, target)
}

#[expect(
    clippy::too_many_arguments,
    reason = "sibling seed staging threads candidate, paths, lock, and commit callback"
)]
fn stage_and_commit_unit<F>(
    candidate: &UnitCandidate,
    src_profile: &Path,
    dst_profile: &Path,
    unit_stage: &Path,
    target_rewrite: &TargetRewrite<'_>,
    reflink_supported: &AtomicBool,
    report: &mut SiblingSeedReport,
    before_unit_commit: &F,
) -> Result<bool, SoldrError>
where
    F: Fn(&str) -> Result<(), SoldrError>,
{
    fs::create_dir_all(unit_stage)?;
    let mut staged_moves: BTreeMap<PathBuf, PathBuf> = BTreeMap::new();
    let mut staged_fp_dir: Option<(PathBuf, PathBuf)> = None;
    let counters = AtomicSeedCounters::default();

    // 1. Stage deps/ files
    for src_file in &candidate.dep_files {
        let rel = src_file
            .strip_prefix(src_profile)
            .map_err(|e| SoldrError::Other(e.to_string()))?;
        let staged_path = unit_stage.join(rel);
        let final_path = dst_profile.join(rel);
        let rewrite = src_file == &candidate.dep_info_path;
        if !stage_single_file(
            src_file,
            &staged_path,
            rewrite,
            false,
            target_rewrite,
            reflink_supported,
            &counters,
        )? {
            let _ = fs::remove_dir_all(unit_stage);
            return Ok(false);
        }
        staged_moves.insert(staged_path, final_path);
    }

    // 2. Stage build/<unit_id>/ files if present
    if let Some(src_build_dir) = &candidate.build_dir {
        if !stage_legacy_build_dir(
            src_build_dir,
            src_profile,
            dst_profile,
            unit_stage,
            target_rewrite,
            reflink_supported,
            &counters,
            &mut staged_moves,
        )? {
            let _ = fs::remove_dir_all(unit_stage);
            return Ok(false);
        }
    }

    // 3. Stage .fingerprint/<unit_id>/ directory (committed LAST for crash safety)
    if let Some(src_fp_dir) = &candidate.fingerprint_dir {
        match stage_legacy_fingerprint_dir(
            src_fp_dir,
            src_profile,
            dst_profile,
            unit_stage,
            target_rewrite,
            reflink_supported,
            &counters,
        )? {
            Some(fp_pair) => staged_fp_dir = Some(fp_pair),
            None => {
                let _ = fs::remove_dir_all(unit_stage);
                return Ok(false);
            }
        }
    }

    // Hook fires AFTER staging and BEFORE moving any file into dest_profile.
    // Dropping `shared_stage` on error leaves dest_profile completely untouched for this unit.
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
    report.files_materialized += counters.files_materialized.load(Ordering::Relaxed);
    report.files_reflinked += counters.files_reflinked.load(Ordering::Relaxed);
    report.files_copied += counters.files_copied.load(Ordering::Relaxed);
    Ok(true)
}

#[expect(
    clippy::too_many_arguments,
    reason = "legacy build-dir staging threads profile dirs, staging root, rewrite rules, and moves"
)]
fn stage_legacy_build_dir(
    src_build_dir: &Path,
    src_profile: &Path,
    dst_profile: &Path,
    unit_stage: &Path,
    target_rewrite: &TargetRewrite<'_>,
    reflink_supported: &AtomicBool,
    counters: &AtomicSeedCounters,
    staged_moves: &mut BTreeMap<PathBuf, PathBuf>,
) -> Result<bool, SoldrError> {
    let build_files = match walk_regular_files_tolerant(src_build_dir) {
        Ok(files) => files,
        Err(err) if err.kind() == io::ErrorKind::NotFound => return Ok(false),
        Err(err) => return Err(err.into()),
    };
    for src_file in build_files {
        let rel = src_file
            .strip_prefix(src_profile)
            .map_err(|e| SoldrError::Io(io::Error::other(e.to_string())))?;
        let staged_path = unit_stage.join(rel);
        let final_path = dst_profile.join(rel);
        let name = src_file.file_name().and_then(|n| n.to_str()).unwrap_or("");
        let rewrite = matches!(name, "root-output" | "output");
        if !stage_single_file(
            &src_file,
            &staged_path,
            rewrite,
            false,
            target_rewrite,
            reflink_supported,
            counters,
        )? {
            return Ok(false);
        }
        staged_moves.insert(staged_path, final_path);
    }
    Ok(true)
}

fn stage_legacy_fingerprint_dir(
    src_fp_dir: &Path,
    src_profile: &Path,
    dst_profile: &Path,
    unit_stage: &Path,
    target_rewrite: &TargetRewrite<'_>,
    reflink_supported: &AtomicBool,
    counters: &AtomicSeedCounters,
) -> Result<Option<(PathBuf, PathBuf)>, SoldrError> {
    let rel_dir = src_fp_dir
        .strip_prefix(src_profile)
        .map_err(|e| SoldrError::Io(io::Error::other(e.to_string())))?;
    let staged_dir = unit_stage.join(rel_dir);
    fs::create_dir_all(&staged_dir)?;
    let fp_files = match walk_regular_files_tolerant(src_fp_dir) {
        Ok(files) => files,
        Err(err) if err.kind() == io::ErrorKind::NotFound => return Ok(None),
        Err(err) => return Err(err.into()),
    };
    for src_file in fp_files {
        let rel = src_file
            .strip_prefix(src_profile)
            .map_err(|e| SoldrError::Io(io::Error::other(e.to_string())))?;
        let staged_path = unit_stage.join(rel);
        let is_json = src_file
            .extension()
            .and_then(|e| e.to_str())
            .is_some_and(|e| e.eq_ignore_ascii_case("json"));
        if !stage_single_file(
            &src_file,
            &staged_path,
            is_json,
            is_json,
            target_rewrite,
            reflink_supported,
            counters,
        )? {
            return Ok(None);
        }
    }
    Ok(Some((staged_dir, dst_profile.join(rel_dir))))
}

fn stage_single_file(
    src: &Path,
    dst: &Path,
    rewrite_target_prefix: bool,
    json_escaped: bool,
    target_rewrite: &TargetRewrite<'_>,
    reflink_supported: &AtomicBool,
    counters: &AtomicSeedCounters,
) -> Result<bool, SoldrError> {
    let bytes = if rewrite_target_prefix || !reflink_supported.load(Ordering::Relaxed) {
        match fs::read(src) {
            Ok(bytes) => Some(bytes),
            Err(err) if err.kind() == io::ErrorKind::NotFound => return Ok(false),
            Err(err) => return Err(err.into()),
        }
    } else {
        None
    };
    stage_single_file_from_bytes(
        src,
        dst,
        bytes.as_deref(),
        rewrite_target_prefix,
        json_escaped,
        target_rewrite,
        reflink_supported,
        counters,
    )
}

/// Stage `src` into `dst`, reusing already-read `preloaded_bytes` to avoid a
/// second disk read on filesystems without reflink (ext4/tmpfs, MAT-05).
/// Returns `Ok(false)` if `src` vanished concurrently (`io::ErrorKind::NotFound`).
#[expect(
    clippy::too_many_arguments,
    reason = "staging helper threads source, optional preloaded bytes, rewrite rules, and counters"
)]
pub(super) fn stage_single_file_from_bytes(
    src: &Path,
    dst: &Path,
    preloaded_bytes: Option<&[u8]>,
    rewrite_target_prefix: bool,
    json_escaped: bool,
    target_rewrite: &TargetRewrite<'_>,
    reflink_supported: &AtomicBool,
    counters: &AtomicSeedCounters,
) -> Result<bool, SoldrError> {
    if let Some(parent) = dst.parent() {
        fs::create_dir_all(parent)?;
    }
    let meta = match fs::metadata(src) {
        Ok(meta) => meta,
        Err(err) if err.kind() == io::ErrorKind::NotFound => return Ok(false),
        Err(err) => return Err(err.into()),
    };
    let src_mode = soldr_platform::fs::permissions::mode(src);
    let src_mtime = meta
        .modified()
        .ok()
        .map(zccache::core::mtime::FileTime::from_system_time);

    let mut copied_via_rewrite = false;
    if rewrite_target_prefix {
        let maybe_text = match preloaded_bytes {
            Some(bytes) => std::str::from_utf8(bytes).ok().map(str::to_owned),
            None => match fs::read_to_string(src) {
                Ok(text) => Some(text),
                Err(err) if err.kind() == io::ErrorKind::NotFound => return Ok(false),
                Err(_) => None,
            },
        };
        if let Some(text) = maybe_text {
            if let Some(rewritten) = target_rewrite.rewrite_text(&text, json_escaped) {
                fs::write(dst, rewritten.as_bytes())?;
                counters.files_copied.fetch_add(1, Ordering::Relaxed);
                copied_via_rewrite = true;
            }
        }
    }

    if !copied_via_rewrite {
        let did_reflink = if reflink_supported.load(Ordering::Relaxed) {
            match soldr_platform::fs::reflink::reflink_file(src, dst) {
                Ok(()) => {
                    counters.files_reflinked.fetch_add(1, Ordering::Relaxed);
                    true
                }
                Err(err) if err.kind() == io::ErrorKind::NotFound => return Ok(false),
                Err(_) => {
                    reflink_supported.store(false, Ordering::Relaxed);
                    false
                }
            }
        } else {
            false
        };
        if !did_reflink {
            if let Some(bytes) = preloaded_bytes {
                fs::write(dst, bytes)?;
            } else if let Err(err) = fs::copy(src, dst) {
                if err.kind() == io::ErrorKind::NotFound {
                    return Ok(false);
                }
                return Err(err.into());
            }
            counters.files_copied.fetch_add(1, Ordering::Relaxed);
        }
    }

    let writable_mode = src_mode.map(|bits| (bits & 0o777) | 0o200);
    soldr_platform::fs::permissions::restore_mode(dst, writable_mode)?;
    if let Some(mtime) = src_mtime {
        zccache::core::mtime::stamp_mtime(dst, mtime)?;
    }
    counters.files_materialized.fetch_add(1, Ordering::Relaxed);
    Ok(true)
}

/// Walk regular files under `root`, tolerating transient `NotFound` entries
/// from a concurrently building live sibling worktree (MAT-04).
pub(super) fn walk_regular_files_tolerant(root: &Path) -> io::Result<Vec<PathBuf>> {
    let mut files = Vec::new();
    let mut dirs = vec![root.to_path_buf()];
    while let Some(dir) = dirs.pop() {
        let entries = match fs::read_dir(&dir) {
            Ok(entries) => entries,
            Err(err) if err.kind() == io::ErrorKind::NotFound => {
                if dir == root {
                    return Err(err);
                }
                continue;
            }
            Err(err) => return Err(err),
        };
        for entry in entries {
            let entry = match entry {
                Ok(entry) => entry,
                Err(err) if err.kind() == io::ErrorKind::NotFound => continue,
                Err(err) => return Err(err),
            };
            let ft = match entry.file_type() {
                Ok(ft) => ft,
                Err(err) if err.kind() == io::ErrorKind::NotFound => continue,
                Err(err) => return Err(err),
            };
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
            let _ = crate::cache_lib::artifact_lease::remove_dir_all_exclusive(&entry.path());
        }
    }
}

fn acquire_seed_lock(dst_profile: &Path) -> Result<fs::File, SoldrError> {
    fs::create_dir_all(dst_profile)?;
    let lock_path = dst_profile.join(".soldr-sibling-seed.lock");
    let file = fs::OpenOptions::new()
        .create(true)
        .read(true)
        .write(true)
        .truncate(false)
        .open(&lock_path)?;
    crate::platform::wait::lock_exclusive_for(&file, Duration::from_secs(120))
        .map_err(|err| SoldrError::Other(format!("lock {}: {err}", lock_path.display())))?;
    Ok(file)
}

#[cfg(test)]
#[path = "cook_sibling_seed_tests.rs"]
mod tests;
