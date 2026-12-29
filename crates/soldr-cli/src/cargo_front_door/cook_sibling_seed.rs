//! Sibling worktree `target/` registry and git unit seeder (forge-ci/soldr#4636, #5830).
//!
//! Harvests finished registry and git dependency units from a sibling worktree's
//! `target/` directory into a fresh worktree's `target/` directory:
//! - Only units whose `.d` dep-info sources all lie under `CARGO_HOME` or the
//!   sibling `target/` dir are eligible (NEVER first-party workspace/path units).
//! - Any unit whose artifact bytes contain the sibling checkout root (canonical
//!   or raw) or external sibling target dir is skipped.
//! - Refuses loudly when sibling and destination resolve different `CARGO_HOME`s.
//! - Preserves exact nanosecond mtimes via `zccache::core::mtime::stamp_mtime`.
//! - Rewrites recorded `OUT_DIR` / sibling target prefixes with boundary & JSON
//!   safety without double-rewriting nested target dirs.
//! - Uses copy-on-write reflinks falling back to kernel `fs::copy` (`copy_file_range`)
//!   with constant-memory streaming scans — NEVER hardlinks (#4382) and NEVER
//!   buffers large binaries in heap RAM (`Adv-2-04`, `ADV3-11`).
//! - Stages `out/`/`deps/`/`build/` BEFORE `.fingerprint/` and commits
//!   `.fingerprint/<unit>` last under `&SeedProfileLockGuard`.

#[path = "cook_sibling_seed_io.rs"]
pub(super) mod io_ops;
#[path = "cook_sibling_seed_types.rs"]
pub(super) mod types;

use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::fs;
use std::io;
use std::path::{Component, Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::Instant;

use kernal_api::log::tracing;

use crate::core::SoldrError;

pub use types::{
    CargoHomeDir, DestTargetDir, ProfileDirName, SeedProfileLockGuard, SiblingTargetDir,
    WorktreeRoot,
};

pub(crate) use super::cook_sibling_seed_build_dir::maybe_auto_seed_from_sibling;
#[cfg(test)]
pub(crate) use super::cook_sibling_seed_build_dir::{
    auto_seed_for_workspace, auto_seed_targets_for_workspace, resolve_workspace_root_from_manifest,
    AutoSeedInputs,
};

use super::cook_sibling_seed_build_dir::{has_build_dir_new_layout, seed_build_dir_new_layout};
use io_ops::{
    all_dep_info_targets_exist, is_completed_fingerprint_dir, parse_dep_info_full,
    referenced_legacy_build_dirs, scan_and_stage_file, stage_relative_symlink,
    walk_tree_entries_tolerant, FileTransferPolicy, StageFileOutcome, WalkedEntry,
};
use types::{
    normalize_path, LeakScanPolicy, PathLeakMatcher, RewriteSyntax, TargetRewrite,
    UnitCommitResult, VolumeReflinkLatch,
};

/// Strong-typed options for seeding a destination worktree target dir from a
/// sibling (`ST-11`, `ADV3-17`).
///
/// Distinct role newtypes make swapping donor/destination targets, passing a
/// workspace root as a target dir, or passing Cargo profile name `"dev"`
/// instead of target directory name `"debug"` a **compile error**.
#[derive(Debug, Clone)]
pub struct SiblingSeedOptions {
    /// Sibling worktree root (used to detect leaked checkout paths in artifacts).
    pub sibling_workspace: WorktreeRoot,
    /// Sibling `target/` root directory.
    pub sibling_target: SiblingTargetDir,
    /// Destination `target/` root directory.
    pub dest_target: DestTargetDir,
    /// Optional target triple subdirectory (e.g. `x86_64-unknown-linux-gnu`).
    pub target_triple: Option<crate::core::TargetSpec>,
    /// Cargo target profile directory name (`debug`, `release`, or custom).
    pub profile: ProfileDirName,
    /// Resolved `CARGO_HOME` for the destination build.
    pub dest_cargo_home: CargoHomeDir,
    /// Optional explicit sibling `CARGO_HOME`; when `None`, inferred from
    /// sibling `.d` dep-info paths under `registry/` or `git/`.
    pub sibling_cargo_home: Option<CargoHomeDir>,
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

/// Thread-safe file counters for parallel unit staging (MAT-05).
#[derive(Default)]
pub(super) struct AtomicSeedCounters {
    pub(super) files_materialized: AtomicU64,
    pub(super) files_reflinked: AtomicU64,
    pub(super) files_copied: AtomicU64,
}

#[derive(Debug, Clone)]
struct UnitCandidate {
    /// Unit directory stem matching `.fingerprint/<unit_id>` (e.g. `serde-aaa111`).
    unit_id: String,
    /// Dep-info file `<deps>/<stem>.d`.
    dep_info_path: PathBuf,
    /// All sibling artifact files under `deps/` sharing `<stem>.*`.
    dep_files: Vec<PathBuf>,
    /// Verified completed `.fingerprint/<unit_id>` directory (mandatory, `ADV3-01`).
    fingerprint_dir: PathBuf,
    /// `build/<unit_dir>` directories actually referenced by `.d` sources (`ADV3-07`).
    build_dirs: Vec<PathBuf>,
}

/// Discover sibling git worktrees for `workspace_root` via `git worktree list`.
///
/// Requires `workspace_root` to lie inside a listed worktree (never returning
/// unrelated roots when `containing` is `None`) and deduplicates by canonical
/// path (`ADV3-18`).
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
    let Some(containing) = worktrees
        .iter()
        .filter(|(_, canon)| self_canon.starts_with(canon))
        .max_by_key(|(_, canon)| canon.components().count())
        .map(|(_, canon)| canon.clone())
    else {
        return Ok(Vec::new());
    };
    let nested_rel = self_canon
        .strip_prefix(&containing)
        .ok()
        .filter(|rel| !rel.as_os_str().is_empty())
        .map(Path::to_path_buf);

    let mut siblings = Vec::new();
    let mut seen_canon = BTreeSet::new();
    seen_canon.insert(self_canon.clone());
    seen_canon.insert(containing.clone());
    for (candidate, canon) in worktrees {
        if canon == containing || canon == self_canon {
            continue;
        }
        let mapped = match &nested_rel {
            Some(rel) => candidate.join(rel),
            None => candidate,
        };
        if !mapped.is_dir() {
            continue;
        }
        let mapped_canon = normalize_path(&mapped);
        if seen_canon.insert(mapped_canon) {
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
        opts.sibling_target.as_path(),
        target_triple_str.as_deref(),
        &opts.profile,
    );
    let dst_profile = resolve_profile_dir(
        opts.dest_target.as_path(),
        target_triple_str.as_deref(),
        &opts.profile,
    );
    let has_legacy_deps = is_real_dir(&src_profile.join("deps"));
    let has_new_build_dir = has_build_dir_new_layout(&src_profile);
    if !has_legacy_deps && !has_new_build_dir {
        return Ok(SiblingSeedReport {
            elapsed_ms: started.elapsed().as_millis() as u64,
            ..SiblingSeedReport::default()
        });
    }

    let lock = SeedProfileLockGuard::acquire(&dst_profile)?;
    seed_under_lock(&lock, opts, started, &before_unit_commit)
}

/// Execute seeding while already holding [`SeedProfileLockGuard`] (`ST-12`).
pub(super) fn seed_under_lock<F>(
    lock: &SeedProfileLockGuard,
    opts: &SiblingSeedOptions,
    started: Instant,
    before_unit_commit: &F,
) -> Result<SiblingSeedReport, SoldrError>
where
    F: Fn(&str) -> Result<(), SoldrError> + Sync,
{
    let target_triple_str = opts
        .target_triple
        .as_ref()
        .map(crate::core::TargetSpec::triple);
    let src_profile = resolve_profile_dir(
        opts.sibling_target.as_path(),
        target_triple_str.as_deref(),
        &opts.profile,
    );
    let src_deps = src_profile.join("deps");
    let has_legacy_deps = is_real_dir(&src_deps);
    let has_new_build_dir = has_build_dir_new_layout(&src_profile);
    if !has_legacy_deps && !has_new_build_dir {
        return Ok(SiblingSeedReport {
            elapsed_ms: started.elapsed().as_millis() as u64,
            ..SiblingSeedReport::default()
        });
    }

    let ws_aliases = opts.sibling_workspace.aliases();
    let target_aliases = opts.sibling_target.aliases();
    let dest_cargo_home_norm = opts.dest_cargo_home.normalized();

    let dep_files = if has_legacy_deps {
        let files = collect_dep_info_files(&src_deps)?;
        let detected_cargo_homes = collect_detected_cargo_homes(&files)?;
        verify_cargo_home_identity(
            opts.sibling_cargo_home.as_ref(),
            &detected_cargo_homes,
            &dest_cargo_home_norm,
        )?;
        files
    } else {
        Vec::new()
    };

    // MAT-04 / ST-12: clean stale staging dirs ONLY via `&SeedProfileLockGuard`.
    lock.cleanup_stale_staging_dirs();

    let dest_target_norm = opts.dest_target.normalized();
    let norm_sib_str = target_aliases.canonical.to_string_lossy();
    let norm_dst_str = dest_target_norm.to_string_lossy();
    let raw_sib_str = target_aliases.raw.to_string_lossy();
    let target_rewrite = TargetRewrite::new(&norm_sib_str, &norm_dst_str, &raw_sib_str);
    let leak_matcher = PathLeakMatcher::new(&ws_aliases, &target_aliases);
    let reflink_latch = VolumeReflinkLatch::new();
    let mut report = SiblingSeedReport::default();

    if !dep_files.is_empty() {
        seed_legacy_deps_units(
            lock,
            dep_files,
            &src_profile,
            &ws_aliases.canonical,
            &target_aliases.canonical,
            &dest_cargo_home_norm,
            &leak_matcher,
            &target_rewrite,
            &reflink_latch,
            &mut report,
            before_unit_commit,
        )?;
    }

    if has_new_build_dir {
        seed_build_dir_new_layout(
            lock,
            opts,
            &src_profile,
            &ws_aliases.canonical,
            &target_aliases.canonical,
            &dest_cargo_home_norm,
            &leak_matcher,
            &target_rewrite,
            &reflink_latch,
            &mut report,
            before_unit_commit,
        )?;
    }

    report.elapsed_ms = started.elapsed().as_millis() as u64;
    Ok(report)
}

#[expect(
    clippy::too_many_arguments,
    reason = "legacy deps seeding threads lock guard, profile dirs, matchers, latch, and hook"
)]
fn seed_legacy_deps_units<F>(
    lock: &SeedProfileLockGuard,
    dep_files: Vec<PathBuf>,
    src_profile: &Path,
    sibling_ws_norm: &Path,
    sibling_target_norm: &Path,
    dest_cargo_home_norm: &Path,
    leak_matcher: &PathLeakMatcher,
    target_rewrite: &TargetRewrite,
    reflink_latch: &VolumeReflinkLatch,
    report: &mut SiblingSeedReport,
    before_unit_commit: &F,
) -> Result<(), SoldrError>
where
    F: Fn(&str) -> Result<(), SoldrError>,
{
    let shared_stage = lock.create_staging_root()?;
    reflink_latch.probe_once(dep_files.first().map(PathBuf::as_path), shared_stage.path());
    let mut dir_cache: HashMap<PathBuf, PathBuf> = HashMap::new();

    for (unit_idx, dep_info_path) in dep_files.into_iter().enumerate() {
        let unit_stage = shared_stage.path().join(format!("legacy-{unit_idx}"));
        seed_one_legacy_dep_unit(
            lock,
            &dep_info_path,
            src_profile,
            &unit_stage,
            sibling_ws_norm,
            sibling_target_norm,
            dest_cargo_home_norm,
            leak_matcher,
            target_rewrite,
            reflink_latch,
            &mut dir_cache,
            report,
            before_unit_commit,
        )?;
    }
    Ok(())
}

#[expect(
    clippy::too_many_arguments,
    reason = "single legacy unit seeding threads lock guard, paths, matchers, latch, and hook"
)]
fn seed_one_legacy_dep_unit<F>(
    lock: &SeedProfileLockGuard,
    dep_info_path: &Path,
    src_profile: &Path,
    unit_stage: &Path,
    sibling_ws_norm: &Path,
    sibling_target_norm: &Path,
    dest_cargo_home_norm: &Path,
    leak_matcher: &PathLeakMatcher,
    target_rewrite: &TargetRewrite,
    reflink_latch: &VolumeReflinkLatch,
    dir_cache: &mut HashMap<PathBuf, PathBuf>,
    report: &mut SiblingSeedReport,
    before_unit_commit: &F,
) -> Result<(), SoldrError>
where
    F: Fn(&str) -> Result<(), SoldrError>,
{
    let parsed = match parse_dep_info_full(dep_info_path) {
        Ok(parsed) => parsed,
        Err(err) if is_not_found_err(&err) => {
            tracing::debug!(dep = %dep_info_path.display(), "skipping vanished sibling dep-info");
            return Ok(());
        }
        Err(err) => return Err(err),
    };
    if parsed.sources.is_empty()
        || !all_sources_are_registry_or_git_cached(
            &parsed.sources,
            dest_cargo_home_norm,
            sibling_target_norm,
            sibling_ws_norm,
            dir_cache,
        )
    {
        report.units_skipped_first_party += 1;
        return Ok(());
    }
    // ADV3-01: reject pipelined/in-progress units whose LHS outputs do not yet exist.
    if !all_dep_info_targets_exist(&parsed.targets) {
        tracing::debug!(
            dep = %dep_info_path.display(),
            "skipping in-progress sibling unit with missing dep-info output target"
        );
        return Ok(());
    }
    let candidate = match build_unit_candidate(src_profile, dep_info_path, &parsed.sources) {
        Ok(Some(candidate)) => candidate,
        Ok(None) => return Ok(()),
        Err(err) if is_not_found_err(&err) => return Ok(()),
        Err(err) => return Err(err),
    };
    let dst_profile = lock.dst_profile();
    if is_real_dir(&dst_profile.join(".fingerprint").join(&candidate.unit_id)) {
        report.units_skipped_existing += 1;
        return Ok(());
    }

    match stage_and_commit_unit(
        lock,
        &candidate,
        src_profile,
        unit_stage,
        leak_matcher,
        target_rewrite,
        reflink_latch,
        report,
        before_unit_commit,
    )? {
        LegacyUnitOutcome::Seeded => report.units_seeded += 1,
        LegacyUnitOutcome::PathLeak => report.units_skipped_path_leak += 1,
        LegacyUnitOutcome::AlreadyExists => report.units_skipped_existing += 1,
        LegacyUnitOutcome::Vanished => {}
    }
    Ok(())
}

enum LegacyUnitOutcome {
    Seeded,
    PathLeak,
    AlreadyExists,
    Vanished,
}

/// CLI entrypoint for `soldr cook --from <sibling>` (`ADV3-17`).
///
/// Requires a [`ProfileDirName`] so passing a Cargo profile name such as `"dev"`
/// instead of `"debug"` is a **compile error**.
pub(crate) fn run_cook_from_sibling(
    manifest_dir: &Path,
    from_sibling: &Path,
    target_triple: Option<&str>,
    profile: ProfileDirName,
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
        sibling_workspace: WorktreeRoot::new(sibling_workspace),
        sibling_target: SiblingTargetDir::new(sibling_target),
        dest_target: DestTargetDir::new(dest_target),
        target_triple: parsed_target,
        profile,
        dest_cargo_home: CargoHomeDir::new(dest_cargo_home),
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
    profile: &ProfileDirName,
) -> PathBuf {
    match triple {
        Some(t) if !t.is_empty() => target_root.join(t).join(profile.as_str()),
        _ => target_root.join(profile.as_str()),
    }
}

pub(super) fn is_real_dir(path: &Path) -> bool {
    fs::symlink_metadata(path).is_ok_and(|m| m.file_type().is_dir() && !m.file_type().is_symlink())
}

fn collect_dep_info_files(deps_dir: &Path) -> Result<Vec<PathBuf>, SoldrError> {
    let entries = match fs::read_dir(deps_dir) {
        Ok(entries) => entries,
        Err(err) if err.kind() == io::ErrorKind::NotFound => return Ok(Vec::new()),
        Err(err) => return Err(err.into()),
    };
    let mut files = Vec::new();
    for entry in entries {
        let entry = match entry {
            Ok(entry) => entry,
            Err(err) if err.kind() == io::ErrorKind::NotFound => continue,
            Err(err) => return Err(err.into()),
        };
        let path = entry.path();
        if path.extension().and_then(|e| e.to_str()) != Some("d") {
            continue;
        }
        if fs::symlink_metadata(&path).is_ok_and(|m| m.file_type().is_file()) {
            files.push(path);
        }
    }
    files.sort();
    Ok(files)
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
        let parsed = match parse_dep_info_full(dep) {
            Ok(parsed) => parsed,
            Err(err) if is_not_found_err(&err) => continue,
            Err(err) => return Err(err),
        };
        for src in &parsed.sources {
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
    explicit_sibling_home: Option<&CargoHomeDir>,
    detected_homes: &BTreeSet<PathBuf>,
    dest_cargo_home_norm: &Path,
) -> Result<(), SoldrError> {
    if let Some(explicit) = explicit_sibling_home {
        let sib_norm = explicit.normalized();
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

/// Normalize `path`, resolving leaf symlinks AND parent directory symlinks so a
/// symlink placed inside `CARGO_HOME` or `sibling_target` pointing into
/// `sibling_workspace` can NEVER escape detection (`ADV3-08(5)`).
fn normalize_source_path_with_dir_cache(
    path: &Path,
    dir_cache: &mut HashMap<PathBuf, PathBuf>,
) -> PathBuf {
    let leaf_is_symlink = fs::symlink_metadata(path).is_ok_and(|m| m.file_type().is_symlink());
    if leaf_is_symlink {
        return normalize_path(path);
    }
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
        // ADV3-08(5): always resolve symlinks when the path exists on disk so a
        // symlink inside CARGO_HOME or target/ pointing into sibling_workspace
        // cannot slip past a lexical prefix check.
        let norm = normalize_source_path_with_dir_cache(src, dir_cache);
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
    let entries = match fs::read_dir(&deps_dir) {
        Ok(entries) => entries,
        Err(err) if err.kind() == io::ErrorKind::NotFound => return Ok(None),
        Err(err) => return Err(err.into()),
    };
    let prefix = format!("{stem}.");
    let mut dep_files = Vec::new();
    for entry in entries {
        let entry = match entry {
            Ok(entry) => entry,
            Err(err) if err.kind() == io::ErrorKind::NotFound => continue,
            Err(err) => return Err(err.into()),
        };
        let path = entry.path();
        if !fs::symlink_metadata(&path).is_ok_and(|m| m.file_type().is_file()) {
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
    // ADV3-01: never seed a legacy unit whose `.fingerprint/<unit>` is missing or incomplete.
    if !is_completed_fingerprint_dir(&fp_candidate) {
        return Ok(None);
    }

    // ADV3-07: derive referenced `build/<pkg>-<script_run_hash>` dirs directly
    // from `.d` RHS sources instead of guessing `build/<pkg>-<lib_hash>`.
    let build_dirs = referenced_legacy_build_dirs(src_profile, sources);

    Ok(Some(UnitCandidate {
        unit_id,
        dep_info_path: dep_info_path.to_path_buf(),
        dep_files,
        fingerprint_dir: fp_candidate,
        build_dirs,
    }))
}

#[expect(
    clippy::too_many_arguments,
    reason = "legacy unit staging threads lock guard, candidate, paths, matchers, latch, and commit hook"
)]
fn stage_and_commit_unit<F>(
    lock: &SeedProfileLockGuard,
    candidate: &UnitCandidate,
    src_profile: &Path,
    unit_stage: &Path,
    leak_matcher: &PathLeakMatcher,
    target_rewrite: &TargetRewrite,
    reflink_latch: &VolumeReflinkLatch,
    report: &mut SiblingSeedReport,
    before_unit_commit: &F,
) -> Result<LegacyUnitOutcome, SoldrError>
where
    F: Fn(&str) -> Result<(), SoldrError>,
{
    fs::create_dir_all(unit_stage)?;
    let dst_profile = lock.dst_profile();
    let mut staged_moves: BTreeMap<PathBuf, PathBuf> = BTreeMap::new();
    let counters = AtomicSeedCounters::default();

    // 1. Stage + scan deps/ files FIRST (so output mtimes <= fingerprint mtime, ADV3-01).
    for src_file in &candidate.dep_files {
        let rel = src_file
            .strip_prefix(src_profile)
            .map_err(|e| SoldrError::Other(e.to_string()))?;
        let staged_path = unit_stage.join(rel);
        let final_path = dst_profile.join(rel);
        let policy = if src_file == &candidate.dep_info_path {
            FileTransferPolicy::RewriteText {
                leak_policy: LeakScanPolicy::AllowTargetPrefixPlain,
                syntax: RewriteSyntax::DepInfo,
            }
        } else {
            FileTransferPolicy::DirectKernelTransfer {
                leak_policy: LeakScanPolicy::ForbidAll,
            }
        };
        match scan_and_stage_file(
            src_file,
            &staged_path,
            policy,
            leak_matcher,
            target_rewrite,
            reflink_latch,
            &counters,
        )? {
            StageFileOutcome::Staged => {
                staged_moves.insert(staged_path, final_path);
            }
            StageFileOutcome::PathLeak => {
                let _ = fs::remove_dir_all(unit_stage);
                return Ok(LegacyUnitOutcome::PathLeak);
            }
            StageFileOutcome::Vanished => {
                let _ = fs::remove_dir_all(unit_stage);
                return Ok(LegacyUnitOutcome::Vanished);
            }
        }
    }

    // 2. Stage + scan referenced build/<dir>/ directories (ADV3-07, ADV3-10).
    for src_build_dir in &candidate.build_dirs {
        match stage_legacy_build_dir(
            src_build_dir,
            src_profile,
            dst_profile,
            unit_stage,
            leak_matcher,
            target_rewrite,
            reflink_latch,
            &counters,
            &mut staged_moves,
        )? {
            StageFileOutcome::Staged => {}
            StageFileOutcome::PathLeak => {
                let _ = fs::remove_dir_all(unit_stage);
                return Ok(LegacyUnitOutcome::PathLeak);
            }
            StageFileOutcome::Vanished => {
                let _ = fs::remove_dir_all(unit_stage);
                return Ok(LegacyUnitOutcome::Vanished);
            }
        }
    }

    // 3. Stage + scan .fingerprint/<unit_id>/ LAST (ADV3-01, ADV3-07).
    let (staged_fp_dir, final_fp_dir) = match stage_legacy_fingerprint_dir(
        &candidate.fingerprint_dir,
        src_profile,
        dst_profile,
        unit_stage,
        leak_matcher,
        target_rewrite,
        reflink_latch,
        &counters,
    )? {
        LegacyFpStage::Staged(pair) => pair,
        LegacyFpStage::PathLeak => {
            let _ = fs::remove_dir_all(unit_stage);
            return Ok(LegacyUnitOutcome::PathLeak);
        }
        LegacyFpStage::Vanished => {
            let _ = fs::remove_dir_all(unit_stage);
            return Ok(LegacyUnitOutcome::Vanished);
        }
    };

    // Hook fires AFTER staging and BEFORE moving any file into dest_profile.
    before_unit_commit(&candidate.unit_id)?;

    match lock.commit_unit_moves(&staged_moves, Some((&staged_fp_dir, &final_fp_dir)))? {
        UnitCommitResult::Committed => {
            report.files_materialized += counters.files_materialized.load(Ordering::Relaxed);
            report.files_reflinked += counters.files_reflinked.load(Ordering::Relaxed);
            report.files_copied += counters.files_copied.load(Ordering::Relaxed);
            Ok(LegacyUnitOutcome::Seeded)
        }
        UnitCommitResult::AlreadyExists => {
            let _ = fs::remove_dir_all(unit_stage);
            Ok(LegacyUnitOutcome::AlreadyExists)
        }
    }
}

#[expect(
    clippy::too_many_arguments,
    reason = "legacy build-dir staging threads dirs, matchers, latch, and staged moves"
)]
fn stage_legacy_build_dir(
    src_build_dir: &Path,
    src_profile: &Path,
    dst_profile: &Path,
    unit_stage: &Path,
    leak_matcher: &PathLeakMatcher,
    target_rewrite: &TargetRewrite,
    reflink_latch: &VolumeReflinkLatch,
    counters: &AtomicSeedCounters,
    staged_moves: &mut BTreeMap<PathBuf, PathBuf>,
) -> Result<StageFileOutcome, SoldrError> {
    let out_dir = src_build_dir.join("out");
    let entries = match walk_tree_entries_tolerant(src_build_dir, Some(&out_dir)) {
        Ok(entries) => entries,
        Err(err) if err.kind() == io::ErrorKind::NotFound => return Ok(StageFileOutcome::Vanished),
        Err(err) => return Err(err.into()),
    };
    for entry in entries {
        match entry {
            WalkedEntry::UnsafeSymlink(_) => return Ok(StageFileOutcome::PathLeak),
            WalkedEntry::SafeRelSymlink { path, target } => {
                let rel = path
                    .strip_prefix(src_profile)
                    .map_err(|e| SoldrError::Io(io::Error::other(e.to_string())))?;
                let staged_path = unit_stage.join(rel);
                if stage_relative_symlink(&target, &staged_path, counters)? {
                    staged_moves.insert(staged_path, dst_profile.join(rel));
                }
            }
            WalkedEntry::RegularFile(src_file) => {
                let rel = src_file
                    .strip_prefix(src_profile)
                    .map_err(|e| SoldrError::Io(io::Error::other(e.to_string())))?;
                let staged_path = unit_stage.join(rel);
                let final_path = dst_profile.join(rel);
                let name = src_file.file_name().and_then(|n| n.to_str()).unwrap_or("");
                let policy = if matches!(name, "root-output" | "output" | "stdout" | "stderr") {
                    FileTransferPolicy::RewriteText {
                        leak_policy: LeakScanPolicy::AllowTargetPrefixPlain,
                        syntax: RewriteSyntax::PlainText,
                    }
                } else {
                    FileTransferPolicy::DirectKernelTransfer {
                        leak_policy: LeakScanPolicy::ForbidAll,
                    }
                };
                let outcome = scan_and_stage_file(
                    &src_file,
                    &staged_path,
                    policy,
                    leak_matcher,
                    target_rewrite,
                    reflink_latch,
                    counters,
                )?;
                if outcome != StageFileOutcome::Staged {
                    return Ok(outcome);
                }
                staged_moves.insert(staged_path, final_path);
            }
        }
    }
    Ok(StageFileOutcome::Staged)
}

enum LegacyFpStage {
    Staged((PathBuf, PathBuf)),
    PathLeak,
    Vanished,
}

#[expect(
    clippy::too_many_arguments,
    reason = "legacy fingerprint staging threads profile dirs, matchers, and latch"
)]
fn stage_legacy_fingerprint_dir(
    src_fp_dir: &Path,
    src_profile: &Path,
    dst_profile: &Path,
    unit_stage: &Path,
    leak_matcher: &PathLeakMatcher,
    target_rewrite: &TargetRewrite,
    reflink_latch: &VolumeReflinkLatch,
    counters: &AtomicSeedCounters,
) -> Result<LegacyFpStage, SoldrError> {
    let rel_dir = src_fp_dir
        .strip_prefix(src_profile)
        .map_err(|e| SoldrError::Io(io::Error::other(e.to_string())))?;
    let staged_dir = unit_stage.join(rel_dir);
    fs::create_dir_all(&staged_dir)?;
    let entries = match walk_tree_entries_tolerant(src_fp_dir, None) {
        Ok(entries) => entries,
        Err(err) if err.kind() == io::ErrorKind::NotFound => return Ok(LegacyFpStage::Vanished),
        Err(err) => return Err(err.into()),
    };
    for entry in entries {
        let src_file = match entry {
            WalkedEntry::RegularFile(path) => path,
            WalkedEntry::SafeRelSymlink { .. } | WalkedEntry::UnsafeSymlink(_) => {
                return Ok(LegacyFpStage::PathLeak);
            }
        };
        let rel = src_file
            .strip_prefix(src_profile)
            .map_err(|e| SoldrError::Io(io::Error::other(e.to_string())))?;
        let staged_path = unit_stage.join(rel);
        let is_json = src_file
            .extension()
            .and_then(|e| e.to_str())
            .is_some_and(|e| e.eq_ignore_ascii_case("json"));
        let policy = if is_json {
            FileTransferPolicy::RewriteText {
                leak_policy: LeakScanPolicy::AllowTargetPrefixJson,
                syntax: RewriteSyntax::JsonString,
            }
        } else {
            FileTransferPolicy::DirectKernelTransfer {
                leak_policy: LeakScanPolicy::ForbidAll,
            }
        };
        match scan_and_stage_file(
            &src_file,
            &staged_path,
            policy,
            leak_matcher,
            target_rewrite,
            reflink_latch,
            counters,
        )? {
            StageFileOutcome::Staged => {}
            StageFileOutcome::PathLeak => return Ok(LegacyFpStage::PathLeak),
            StageFileOutcome::Vanished => return Ok(LegacyFpStage::Vanished),
        }
    }
    Ok(LegacyFpStage::Staged((
        staged_dir,
        dst_profile.join(rel_dir),
    )))
}

#[cfg(test)]
pub(super) fn contains_subslice(haystack: &[u8], needle: &[u8]) -> bool {
    types::OwnedSubsliceFinder::new(needle.to_vec()).contains_in(haystack)
}

#[cfg(test)]
pub(super) fn contains_non_target_workspace_bytes(
    haystack: &[u8],
    ws: &[u8],
    target: &[u8],
) -> bool {
    let ws_aliases = types::PathAliases {
        raw: PathBuf::from(String::from_utf8_lossy(ws).into_owned()),
        canonical: PathBuf::from(String::from_utf8_lossy(ws).into_owned()),
    };
    let target_aliases = types::PathAliases {
        raw: PathBuf::from(String::from_utf8_lossy(target).into_owned()),
        canonical: PathBuf::from(String::from_utf8_lossy(target).into_owned()),
    };
    PathLeakMatcher::new(&ws_aliases, &target_aliases)
        .contains_leak_in_bytes(haystack, LeakScanPolicy::AllowTargetPrefixPlain)
}

#[cfg(test)]
#[path = "cook_sibling_seed_tests.rs"]
mod tests;

#[cfg(test)]
#[path = "cook_sibling_seed_adversarial_tests.rs"]
mod adversarial_tests;
