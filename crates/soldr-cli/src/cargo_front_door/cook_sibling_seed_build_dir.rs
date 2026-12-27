//! Cargo `build-dir-new-layout` (`target/<profile>/build/<pkg>/<hash>/{out,run,fingerprint}`)
//! sibling seeding and automatic front-door engagement (forge-ci/soldr#5027).

use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::atomic::AtomicBool;

use kernal_api::log::tracing;

use crate::core::SoldrError;

use super::cook_hydrate::profile_dir_name;
use super::cook_hydrate_profile::hydrate_profile_name;
use super::cook_sibling_seed::{
    all_sources_are_registry_or_git, collect_detected_cargo_homes,
    contains_non_target_workspace_bytes, contains_subslice, discover_sibling_worktrees,
    normalize_path, parse_dep_info_sources, resolve_active_cargo_home, resolve_profile_dir,
    seed_registry_and_git_units_from_sibling, stage_single_file, verify_cargo_home_identity,
    walk_regular_files, SiblingSeedOptions, SiblingSeedReport,
};

#[derive(Debug, Clone)]
struct BuildDirUnit {
    /// Stable identifier `<pkg>/<hash>` used in commit hooks and diagnostics.
    unit_id: String,
    pkg_name: String,
    dep_info_paths: Vec<PathBuf>,
    out_files: Vec<PathBuf>,
    run_files: Vec<PathBuf>,
    fingerprint_dir: PathBuf,
    is_build_script_run: bool,
}

/// Detect whether `src_profile/build` contains Cargo `build-dir-new-layout`
/// units (`build/<pkg>/<hash>/{out,run,fingerprint}`).
pub(super) fn has_build_dir_new_layout(src_profile: &Path) -> bool {
    let build_root = src_profile.join("build");
    let Ok(pkgs) = fs::read_dir(&build_root) else {
        return false;
    };
    for pkg_entry in pkgs.flatten() {
        let pkg_path = pkg_entry.path();
        if !pkg_path.is_dir() {
            continue;
        }
        let Ok(hashes) = fs::read_dir(&pkg_path) else {
            continue;
        };
        for hash_entry in hashes.flatten() {
            let hash_path = hash_entry.path();
            if hash_path.is_dir() && hash_path.join("fingerprint").is_dir() {
                return true;
            }
        }
    }
    false
}

/// Seed eligible registry and git units from Cargo's `build-dir-new-layout`
/// (`src_profile/build/<pkg>/<hash>/{out,run,fingerprint}`).
#[expect(
    clippy::too_many_arguments,
    reason = "build-dir sibling seeding threads options, directories, and commit callback"
)]
pub(super) fn seed_build_dir_new_layout<F>(
    opts: &SiblingSeedOptions,
    src_profile: &Path,
    dst_profile: &Path,
    sibling_ws_norm: &Path,
    sibling_target_norm: &Path,
    dest_cargo_home_norm: &Path,
    reflink_supported: &AtomicBool,
    report: &mut SiblingSeedReport,
    before_unit_commit: &mut F,
) -> Result<(), SoldrError>
where
    F: FnMut(&str) -> Result<(), SoldrError>,
{
    let build_root = src_profile.join("build");
    if !build_root.is_dir() {
        return Ok(());
    }

    let units = collect_build_dir_units(&build_root)?;
    if units.is_empty() {
        return Ok(());
    }

    let all_dep_infos: Vec<PathBuf> = units
        .iter()
        .flat_map(|u| u.dep_info_paths.iter().cloned())
        .collect();
    let detected_cargo_homes = collect_detected_cargo_homes(&all_dep_infos)?;
    verify_cargo_home_identity(
        opts.sibling_cargo_home.as_deref(),
        &detected_cargo_homes,
        dest_cargo_home_norm,
    )?;

    // First pass: classify compile units (units with `out/*.d`) per package so
    // we know which packages are strictly third-party registry/git before
    // considering their build-script-run (`run/root-output`) units.
    let mut pkgs_with_eligible_compile = BTreeSet::new();
    let mut pkgs_with_first_party = BTreeSet::new();
    let mut eligible_compile_units = Vec::new();
    let mut run_units = Vec::new();

    for unit in units {
        if unit.is_build_script_run {
            run_units.push(unit);
            continue;
        }
        let mut all_sources = Vec::new();
        for dep in &unit.dep_info_paths {
            all_sources.extend(parse_dep_info_sources(dep)?);
        }
        if all_sources.is_empty()
            || !all_sources_are_registry_or_git(
                &all_sources,
                dest_cargo_home_norm,
                sibling_target_norm,
                sibling_ws_norm,
            )
        {
            report.units_skipped_first_party += 1;
            pkgs_with_first_party.insert(unit.pkg_name);
            continue;
        }
        pkgs_with_eligible_compile.insert(unit.pkg_name.clone());
        eligible_compile_units.push(unit);
    }

    // Seed eligible build-script-run units first (so downstream libraries'
    // referenced `out/` generated headers/archives exist on disk), then seed
    // compile units.
    let mut ordered_units = Vec::with_capacity(run_units.len() + eligible_compile_units.len());
    for unit in run_units {
        if pkgs_with_eligible_compile.contains(&unit.pkg_name)
            && !pkgs_with_first_party.contains(&unit.pkg_name)
        {
            ordered_units.push(unit);
        } else {
            report.units_skipped_first_party += 1;
        }
    }
    ordered_units.extend(eligible_compile_units);

    for unit in ordered_units {
        let rel_fp = unit
            .fingerprint_dir
            .strip_prefix(src_profile)
            .map_err(|e| SoldrError::Other(e.to_string()))?;
        if dst_profile.join(rel_fp).is_dir() {
            report.units_skipped_existing += 1;
            continue;
        }
        if build_dir_unit_leaks_workspace_path(&unit, sibling_ws_norm, sibling_target_norm)? {
            report.units_skipped_path_leak += 1;
            continue;
        }
        stage_and_commit_build_dir_unit(
            &unit,
            src_profile,
            dst_profile,
            &opts.sibling_target,
            &opts.dest_target,
            reflink_supported,
            report,
            before_unit_commit,
        )?;
        report.units_seeded += 1;
    }

    Ok(())
}

fn collect_build_dir_units(build_root: &Path) -> Result<Vec<BuildDirUnit>, SoldrError> {
    let mut pkg_dirs = Vec::new();
    for entry in fs::read_dir(build_root)? {
        let path = entry?.path();
        if path.is_dir() {
            pkg_dirs.push(path);
        }
    }
    pkg_dirs.sort();

    let mut units = Vec::new();
    for pkg_dir in pkg_dirs {
        let Some(pkg_name) = pkg_dir
            .file_name()
            .and_then(|n| n.to_str())
            .map(str::to_owned)
        else {
            continue;
        };
        let mut hash_dirs = Vec::new();
        for entry in fs::read_dir(&pkg_dir)? {
            let path = entry?.path();
            if path.is_dir() {
                hash_dirs.push(path);
            }
        }
        hash_dirs.sort();

        for unit_dir in hash_dirs {
            let fp_dir = unit_dir.join("fingerprint");
            if !fp_dir.is_dir() {
                continue;
            }
            let Some(hash_name) = unit_dir.file_name().and_then(|n| n.to_str()) else {
                continue;
            };
            let out_dir = unit_dir.join("out");
            let out_files = if out_dir.is_dir() {
                walk_regular_files(&out_dir)?
            } else {
                Vec::new()
            };
            let run_dir = unit_dir.join("run");
            let run_files = if run_dir.is_dir() {
                walk_regular_files(&run_dir)?
            } else {
                Vec::new()
            };
            let dep_info_paths: Vec<PathBuf> = out_files
                .iter()
                .filter(|p| p.extension().and_then(|e| e.to_str()) == Some("d"))
                .cloned()
                .collect();
            let is_build_script_run =
                dep_info_paths.is_empty() && run_dir.join("root-output").is_file();
            if dep_info_paths.is_empty() && !is_build_script_run {
                continue;
            }
            units.push(BuildDirUnit {
                unit_id: format!("{pkg_name}/{hash_name}"),
                pkg_name: pkg_name.clone(),
                dep_info_paths,
                out_files,
                run_files,
                fingerprint_dir: fp_dir,
                is_build_script_run,
            });
        }
    }
    Ok(units)
}

fn is_rewritable_run_file(path: &Path) -> bool {
    matches!(
        path.file_name().and_then(|n| n.to_str()),
        Some("root-output" | "stdout" | "stderr" | "output")
    )
}

fn build_dir_unit_leaks_workspace_path(
    unit: &BuildDirUnit,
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

    for file in &unit.out_files {
        let bytes = fs::read(file)?;
        if unit.dep_info_paths.contains(file) {
            if contains_non_target_workspace_bytes(&bytes, &ws_bytes, &target_bytes) {
                return Ok(true);
            }
        } else if contains_subslice(&bytes, &ws_bytes) {
            return Ok(true);
        }
    }

    for file in &unit.run_files {
        let bytes = fs::read(file)?;
        if is_rewritable_run_file(file) {
            if contains_non_target_workspace_bytes(&bytes, &ws_bytes, &target_bytes) {
                return Ok(true);
            }
        } else if contains_subslice(&bytes, &ws_bytes) {
            return Ok(true);
        }
    }

    for file in walk_regular_files(&unit.fingerprint_dir)? {
        let bytes = fs::read(&file)?;
        if contains_subslice(&bytes, &ws_bytes) {
            return Ok(true);
        }
    }

    Ok(false)
}

#[expect(
    clippy::too_many_arguments,
    reason = "build-dir unit staging threads unit metadata, directories, and commit callback"
)]
fn stage_and_commit_build_dir_unit<F>(
    unit: &BuildDirUnit,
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

    let sib_target_str = sibling_target.to_string_lossy();
    let dst_target_str = dest_target.to_string_lossy();

    for src_file in &unit.out_files {
        let rel = src_file
            .strip_prefix(src_profile)
            .map_err(|e| SoldrError::Other(e.to_string()))?;
        let staged_path = stage.path().join(rel);
        let final_path = dst_profile.join(rel);
        let rewrite = unit.dep_info_paths.contains(src_file);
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

    for src_file in &unit.run_files {
        let rel = src_file
            .strip_prefix(src_profile)
            .map_err(|e| SoldrError::Other(e.to_string()))?;
        let staged_path = stage.path().join(rel);
        let final_path = dst_profile.join(rel);
        let rewrite = is_rewritable_run_file(src_file);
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

    // Stage fingerprint/ LAST so an interrupted seed never leaves a forged fingerprint.
    let rel_fp_dir = unit
        .fingerprint_dir
        .strip_prefix(src_profile)
        .map_err(|e| SoldrError::Other(e.to_string()))?;
    let staged_fp_dir = stage.path().join(rel_fp_dir);
    fs::create_dir_all(&staged_fp_dir)?;
    for src_file in walk_regular_files(&unit.fingerprint_dir)? {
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

    before_unit_commit(&unit.unit_id)?;

    for (src, dst) in staged_moves {
        if let Some(parent) = dst.parent() {
            fs::create_dir_all(parent)?;
        }
        fs::rename(&src, &dst)?;
    }
    let final_fp_dir = dst_profile.join(rel_fp_dir);
    if let Some(parent) = final_fp_dir.parent() {
        fs::create_dir_all(parent)?;
    }
    fs::rename(&staged_fp_dir, &final_fp_dir)?;
    Ok(())
}

/// Whether automatic sibling worktree seeding is enabled (`SOLDR_SIBLING_SEED`, default ON).
pub(crate) fn sibling_seed_enabled() -> bool {
    if let Some(val) = crate::core::EnvKey::SoldrSiblingSeed.get_os() {
        let s = val.to_string_lossy();
        let trimmed = s.trim().to_ascii_lowercase();
        if !trimmed.is_empty() {
            return crate::core::flag_value(&trimmed);
        }
    }
    true
}

/// Fast check: does `dst_profile` already look populated with compiled units?
fn profile_dir_has_units(profile_dir: &Path) -> bool {
    let legacy_fp = profile_dir.join(".fingerprint");
    if legacy_fp.is_dir()
        && fs::read_dir(&legacy_fp)
            .ok()
            .and_then(|mut it| it.next())
            .is_some()
    {
        return true;
    }
    let build_dir = profile_dir.join("build");
    if build_dir.is_dir() {
        if let Ok(pkgs) = fs::read_dir(&build_dir) {
            for pkg in pkgs.flatten() {
                if let Ok(hashes) = fs::read_dir(pkg.path()) {
                    for hash in hashes.flatten() {
                        if hash.path().join("fingerprint").is_dir() {
                            return true;
                        }
                    }
                }
            }
        }
    }
    false
}

/// Count candidate warm unit directories in a sibling profile dir to rank siblings.
fn count_warm_units(profile_dir: &Path) -> usize {
    let mut count = 0usize;
    let legacy_fp = profile_dir.join(".fingerprint");
    if let Ok(entries) = fs::read_dir(&legacy_fp) {
        count += entries.flatten().filter(|e| e.path().is_dir()).count();
    }
    let build_dir = profile_dir.join("build");
    if let Ok(pkgs) = fs::read_dir(&build_dir) {
        for pkg in pkgs.flatten() {
            if let Ok(hashes) = fs::read_dir(pkg.path()) {
                count += hashes
                    .flatten()
                    .filter(|h| h.path().join("fingerprint").is_dir())
                    .count();
            }
        }
    }
    count
}

pub(super) fn resolve_dest_target_root_with_inputs(
    manifest_dir: &Path,
    inputs: &crate::core::cargo_target_dir::CargoTargetDirInputs,
) -> PathBuf {
    crate::core::cargo_target_dir::resolve_cargo_target_dir(inputs)
        .unwrap_or_else(|| manifest_dir.join("target"))
}

pub(super) fn resolve_dest_target_root(manifest_dir: &Path, args: &[String]) -> PathBuf {
    let cwd = std::env::current_dir().unwrap_or_else(|_| manifest_dir.to_path_buf());
    let inputs = crate::core::cargo_target_dir::CargoTargetDirInputs::from_process(&cwd, args);
    resolve_dest_target_root_with_inputs(manifest_dir, &inputs)
}

/// Pick the warmest sibling `(workspace, target_root)` for `(target_triple, profile)`.
fn pick_warmest_sibling(
    workspace_root: &Path,
    dest_target: &Path,
    siblings: &[PathBuf],
    target_triple: Option<&str>,
    profile: &str,
) -> Option<(PathBuf, PathBuf)> {
    let ws_norm = normalize_path(workspace_root);
    let dest_norm = normalize_path(dest_target);
    let rel_target = dest_norm.strip_prefix(&ws_norm).ok().map(Path::to_path_buf);

    let mut best: Option<(usize, PathBuf, PathBuf)> = None;
    for sib_ws in siblings {
        let mut candidate_targets = Vec::new();
        if let Some(rel) = &rel_target {
            candidate_targets.push(sib_ws.join(rel));
        }
        let default_target = sib_ws.join("target");
        if !candidate_targets.contains(&default_target) {
            candidate_targets.push(default_target);
        }
        for sib_target in candidate_targets {
            let sib_profile = resolve_profile_dir(&sib_target, target_triple, profile);
            let units = count_warm_units(&sib_profile);
            if units == 0 {
                continue;
            }
            if best.as_ref().is_none_or(|(best_n, _, _)| units > *best_n) {
                best = Some((units, sib_ws.clone(), sib_target));
            }
        }
    }
    best.map(|(_, ws, target)| (ws, target))
}

/// Frozen inputs for automatic sibling worktree seeding (`soldr#5506`).
///
/// Resolving `dest_cargo_home` once at the front-door edge keeps the core
/// seeding routine pure with respect to process-global `CARGO_HOME` so unit
/// tests never race with sibling tests mutating `CARGO_HOME`.
#[derive(Debug, Clone)]
pub(crate) struct AutoSeedInputs<'a> {
    pub(crate) workspace_root: &'a Path,
    pub(crate) dest_target: &'a Path,
    pub(crate) target_triple: Option<&'a crate::core::TargetSpec>,
    pub(crate) profile: &'a str,
    pub(crate) dest_cargo_home: &'a Path,
}

/// Best-effort automatic sibling seeding for a fresh worktree target dir
/// (called from `cargo_front_door::run_prepare`, soldr#5027).
pub(crate) async fn maybe_auto_seed_from_sibling(args: &[String]) {
    if !sibling_seed_enabled() {
        return;
    }
    if crate::dylint_toolchain::active_scope_channel().is_some()
        || super::subcommand::first_cargo_subcommand(args) == Some("dylint")
    {
        return;
    }
    if super::subcommand::cargo_args_targets(args).nth(1).is_some() {
        return;
    }
    let Some(manifest_path) = crate::trampoline::find_nearest_manifest() else {
        return;
    };
    let Some(manifest_dir) = manifest_path.parent() else {
        return;
    };
    let Ok(dest_cargo_home) = resolve_active_cargo_home() else {
        return;
    };
    let dest_target = resolve_dest_target_root(manifest_dir, args);
    let Ok(target_triple) = super::subcommand::cargo_args_target_value(args)
        .as_deref()
        .map(crate::core::TargetSpec::parse)
        .transpose()
    else {
        return;
    };
    let profile = profile_dir_name(&hydrate_profile_name(args)).to_owned();
    let _ = auto_seed_for_workspace(&AutoSeedInputs {
        workspace_root: manifest_dir,
        dest_target: &dest_target,
        target_triple: target_triple.as_ref(),
        profile: &profile,
        dest_cargo_home: &dest_cargo_home,
    })
    .await;
}

/// Testable core for automatic sibling seeding: skips when `dest_profile` is
/// already populated or when no warm sibling worktree exists.
pub(crate) async fn auto_seed_for_workspace(
    inputs: &AutoSeedInputs<'_>,
) -> Option<SiblingSeedReport> {
    let target_str = inputs.target_triple.map(crate::core::TargetSpec::triple);
    let dst_profile =
        resolve_profile_dir(inputs.dest_target, target_str.as_deref(), inputs.profile);
    if profile_dir_has_units(&dst_profile) {
        return None;
    }
    let siblings = discover_sibling_worktrees(inputs.workspace_root)
        .await
        .ok()?;
    if siblings.is_empty() {
        return None;
    }
    let (sibling_workspace, sibling_target) = pick_warmest_sibling(
        inputs.workspace_root,
        inputs.dest_target,
        &siblings,
        target_str.as_deref(),
        inputs.profile,
    )?;
    let report = seed_registry_and_git_units_from_sibling(&SiblingSeedOptions {
        sibling_workspace: sibling_workspace.clone(),
        sibling_target,
        dest_target: inputs.dest_target.to_path_buf(),
        target_triple: inputs.target_triple.cloned(),
        profile: inputs.profile.to_owned(),
        dest_cargo_home: inputs.dest_cargo_home.to_path_buf(),
        sibling_cargo_home: None,
    })
    .ok()?;
    if report.units_seeded > 0 {
        tracing::info!(
            units_seeded = report.units_seeded,
            files_reflinked = report.files_reflinked,
            files_copied = report.files_copied,
            elapsed_ms = report.elapsed_ms,
            sibling = %sibling_workspace.display(),
            "auto-seeded fresh worktree target dir from sibling worktree"
        );
    }
    Some(report)
}
