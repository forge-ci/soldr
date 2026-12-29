//! Cargo `build-dir-new-layout` (`target/<profile>/build/<pkg>/<hash>/{out,run,fingerprint}`)
//! sibling seeding and automatic front-door engagement (forge-ci/soldr#5027, #5765, #5830).

use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::fs;
use std::io;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};

use kernal_api::log::tracing;
use rayon::prelude::*;

use crate::core::SoldrError;

#[cfg(test)]
pub(super) use super::cook_sibling_seed_auto::{
    classify_auto_seed_lane, resolve_dest_target_root_with_inputs, SiblingLanePolicy,
};
pub(crate) use super::cook_sibling_seed_auto::{
    cli_manifest_path, resolve_workspace_root_from_manifest,
};

use super::cook_sibling_seed::io_ops::{
    all_dep_info_targets_exist, is_completed_fingerprint_dir, parse_dep_info_full,
    scan_and_stage_file, stage_relative_symlink, walk_tree_entries_tolerant, FileTransferPolicy,
    StageFileOutcome, WalkedEntry,
};
use super::cook_sibling_seed::types::{
    normalize_path, CargoHomeDir, LeakScanPolicy, PathLeakMatcher, RewriteSyntax,
    SeedProfileLockGuard, TargetRewrite, UnitCommitResult, VolumeReflinkLatch,
};
use super::cook_sibling_seed::{
    all_sources_are_registry_or_git_cached, infer_cargo_home_raw, is_not_found_err, is_real_dir,
    verify_cargo_home_identity, AtomicSeedCounters, SiblingSeedOptions, SiblingSeedReport,
};

#[derive(Debug, Clone)]
struct BuildDirUnit {
    /// Stable identifier `<pkg>/<hash>` used in commit hooks and diagnostics.
    unit_id: String,
    pkg_name: String,
    dep_info_paths: Vec<PathBuf>,
    out_entries: Vec<WalkedEntry>,
    run_entries: Vec<WalkedEntry>,
    fingerprint_dir: PathBuf,
    is_build_script_run: bool,
}

#[derive(Default)]
struct ParallelUnitCounters {
    units_seeded: AtomicU64,
    units_skipped_existing: AtomicU64,
    units_skipped_path_leak: AtomicU64,
    files: AtomicSeedCounters,
}

/// Detect whether `src_profile/build` contains Cargo `build-dir-new-layout`
/// units (`build/<pkg>/<hash>/{out,run,fingerprint}`) without following symlinks
/// (`ADV3-10`).
pub(super) fn has_build_dir_new_layout(src_profile: &Path) -> bool {
    let build_root = src_profile.join("build");
    if !is_real_dir(&build_root) {
        return false;
    }
    let Ok(pkgs) = fs::read_dir(&build_root) else {
        return false;
    };
    for pkg_entry in pkgs.flatten() {
        let pkg_path = pkg_entry.path();
        if !is_real_dir(&pkg_path) {
            continue;
        }
        let Ok(hashes) = fs::read_dir(&pkg_path) else {
            continue;
        };
        for hash_entry in hashes.flatten() {
            let hash_path = hash_entry.path();
            if is_real_dir(&hash_path) && is_real_dir(&hash_path.join("fingerprint")) {
                return true;
            }
        }
    }
    false
}

/// Seed eligible registry and git units from Cargo's `build-dir-new-layout`
/// (`src_profile/build/<pkg>/<hash>/{out,run,fingerprint}`) while holding
/// [`SeedProfileLockGuard`] (`ST-12`).
#[expect(
    clippy::too_many_arguments,
    reason = "build-dir sibling seeding threads lock guard, options, directories, matchers, latch, and commit callback"
)]
pub(super) fn seed_build_dir_new_layout<F>(
    lock: &SeedProfileLockGuard,
    opts: &SiblingSeedOptions,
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
    F: Fn(&str) -> Result<(), SoldrError> + Sync,
{
    let build_root = src_profile.join("build");
    if !is_real_dir(&build_root) {
        return Ok(());
    }

    let units = collect_build_dir_units(&build_root)?;
    if units.is_empty() {
        return Ok(());
    }

    let (eligible_run_units, eligible_compile_units, skipped_first_party) =
        classify_build_dir_units(
            units,
            opts.sibling_cargo_home.as_ref(),
            sibling_ws_norm,
            sibling_target_norm,
            dest_cargo_home_norm,
        )?;
    report.units_skipped_first_party += skipped_first_party;

    if eligible_run_units.is_empty() && eligible_compile_units.is_empty() {
        return Ok(());
    }

    // One shared staging root per seed run under &SeedProfileLockGuard (ST-12, MAT-05).
    let shared_stage = lock.create_staging_root()?;

    // ADV3-15: probe reflink support ONCE before entering Rayon par_iter() so
    // ext4/tmpfs never races N concurrent FICLONE(EOPNOTSUPP) calls.
    let probe_sample = eligible_compile_units
        .iter()
        .chain(eligible_run_units.iter())
        .find_map(|u| {
            u.out_entries.iter().find_map(|e| match e {
                WalkedEntry::RegularFile(p) => Some(p.as_path()),
                WalkedEntry::SafeRelSymlink { .. } | WalkedEntry::UnsafeSymlink(_) => None,
            })
        });
    reflink_latch.probe_once(probe_sample, shared_stage.path());

    let counters = ParallelUnitCounters::default();
    let scan_ctx = UnitScanContext {
        lock,
        src_profile,
        shared_stage_root: shared_stage.path(),
        leak_matcher,
        target_rewrite,
        reflink_latch,
        counters: &counters,
    };

    // Phase 1: build-script-run units first (so generated headers/archives exist).
    seed_build_dir_phase(&eligible_run_units, "run", &scan_ctx, before_unit_commit)?;
    // Phase 2: compile units.
    seed_build_dir_phase(
        &eligible_compile_units,
        "lib",
        &scan_ctx,
        before_unit_commit,
    )?;

    report.units_seeded += counters.units_seeded.load(Ordering::Relaxed);
    report.units_skipped_existing += counters.units_skipped_existing.load(Ordering::Relaxed);
    report.units_skipped_path_leak += counters.units_skipped_path_leak.load(Ordering::Relaxed);
    report.files_materialized += counters.files.files_materialized.load(Ordering::Relaxed);
    report.files_reflinked += counters.files.files_reflinked.load(Ordering::Relaxed);
    report.files_copied += counters.files.files_copied.load(Ordering::Relaxed);
    Ok(())
}

fn classify_build_dir_units(
    units: Vec<BuildDirUnit>,
    explicit_sibling_cargo_home: Option<&CargoHomeDir>,
    sibling_ws_norm: &Path,
    sibling_target_norm: &Path,
    dest_cargo_home_norm: &Path,
) -> Result<(Vec<BuildDirUnit>, Vec<BuildDirUnit>, u64), SoldrError> {
    let mut raw_compile_units = Vec::new();
    let mut run_units = Vec::new();
    for unit in units {
        if unit.is_build_script_run {
            run_units.push(unit);
        } else {
            raw_compile_units.push(unit);
        }
    }

    let parsed_compile_units: Vec<Option<(BuildDirUnit, Vec<PathBuf>)>> = raw_compile_units
        .into_par_iter()
        .map(
            |unit| -> Result<Option<(BuildDirUnit, Vec<PathBuf>)>, SoldrError> {
                let mut all_sources = Vec::new();
                let mut all_targets = Vec::new();
                for dep in &unit.dep_info_paths {
                    match parse_dep_info_full(dep) {
                        Ok(parsed) => {
                            all_targets.extend(parsed.targets);
                            all_sources.extend(parsed.sources);
                        }
                        Err(err) if is_not_found_err(&err) => {
                            tracing::debug!(
                                unit = %unit.unit_id,
                                dep = %dep.display(),
                                "skipping vanished sibling compile unit dep-info"
                            );
                            return Ok(None);
                        }
                        Err(err) => return Err(err),
                    }
                }
                // ADV3-01: skip pipelined/in-progress units whose LHS output does not exist yet.
                if !all_dep_info_targets_exist(&all_targets) {
                    tracing::debug!(
                        unit = %unit.unit_id,
                        "skipping in-progress sibling compile unit with missing dep-info target"
                    );
                    return Ok(None);
                }
                Ok(Some((unit, all_sources)))
            },
        )
        .collect::<Result<Vec<_>, _>>()?;

    let parsed_compile_units: Vec<(BuildDirUnit, Vec<PathBuf>)> =
        parsed_compile_units.into_iter().flatten().collect();

    let mut raw_cargo_homes = BTreeSet::new();
    for (_, sources) in &parsed_compile_units {
        for src in sources {
            if let Some(raw) = infer_cargo_home_raw(src) {
                raw_cargo_homes.insert(raw);
            }
        }
    }
    let detected_cargo_homes: BTreeSet<PathBuf> = raw_cargo_homes
        .into_iter()
        .map(|raw| normalize_path(Path::new(&raw)))
        .collect();
    verify_cargo_home_identity(
        explicit_sibling_cargo_home,
        &detected_cargo_homes,
        dest_cargo_home_norm,
    )?;

    let mut pkgs_with_eligible_compile = BTreeSet::new();
    let mut pkgs_with_first_party = BTreeSet::new();
    let mut eligible_compile_units = Vec::new();
    let mut dir_cache: HashMap<PathBuf, PathBuf> = HashMap::new();
    let mut skipped_first_party = 0u64;

    for (unit, all_sources) in parsed_compile_units {
        if all_sources.is_empty()
            || !all_sources_are_registry_or_git_cached(
                &all_sources,
                dest_cargo_home_norm,
                sibling_target_norm,
                sibling_ws_norm,
                &mut dir_cache,
            )
        {
            skipped_first_party += 1;
            pkgs_with_first_party.insert(unit.pkg_name);
            continue;
        }
        pkgs_with_eligible_compile.insert(unit.pkg_name.clone());
        eligible_compile_units.push(unit);
    }

    let mut eligible_run_units = Vec::new();
    for unit in run_units {
        if pkgs_with_eligible_compile.contains(&unit.pkg_name)
            && !pkgs_with_first_party.contains(&unit.pkg_name)
        {
            eligible_run_units.push(unit);
        } else {
            skipped_first_party += 1;
        }
    }

    Ok((
        eligible_run_units,
        eligible_compile_units,
        skipped_first_party,
    ))
}

struct UnitScanContext<'a> {
    lock: &'a SeedProfileLockGuard,
    src_profile: &'a Path,
    shared_stage_root: &'a Path,
    leak_matcher: &'a PathLeakMatcher,
    target_rewrite: &'a TargetRewrite,
    reflink_latch: &'a VolumeReflinkLatch,
    counters: &'a ParallelUnitCounters,
}

fn seed_build_dir_phase<F>(
    units: &[BuildDirUnit],
    phase_tag: &str,
    ctx: &UnitScanContext<'_>,
    before_unit_commit: &F,
) -> Result<(), SoldrError>
where
    F: Fn(&str) -> Result<(), SoldrError> + Sync,
{
    if units.is_empty() {
        return Ok(());
    }

    units
        .par_iter()
        .enumerate()
        .try_for_each(|(idx, unit)| -> Result<(), SoldrError> {
            let rel_fp = unit
                .fingerprint_dir
                .strip_prefix(ctx.src_profile)
                .map_err(|err| SoldrError::Io(io::Error::other(err.to_string())))?;
            if is_real_dir(&ctx.lock.dst_profile().join(rel_fp)) {
                ctx.counters
                    .units_skipped_existing
                    .fetch_add(1, Ordering::Relaxed);
                return Ok(());
            }

            let unit_stage = ctx.shared_stage_root.join(format!("{phase_tag}-{idx}"));
            match scan_stage_and_commit_unit(unit, rel_fp, &unit_stage, ctx, before_unit_commit) {
                Ok(UnitCommitOutcome::Seeded) => {
                    ctx.counters.units_seeded.fetch_add(1, Ordering::Relaxed);
                    Ok(())
                }
                Ok(UnitCommitOutcome::AlreadyExists) => {
                    let _ = crate::cache_lib::artifact_lease::remove_dir_all_exclusive(&unit_stage);
                    ctx.counters
                        .units_skipped_existing
                        .fetch_add(1, Ordering::Relaxed);
                    Ok(())
                }
                Ok(UnitCommitOutcome::PathLeak) => {
                    let _ = crate::cache_lib::artifact_lease::remove_dir_all_exclusive(&unit_stage);
                    ctx.counters
                        .units_skipped_path_leak
                        .fetch_add(1, Ordering::Relaxed);
                    Ok(())
                }
                Ok(UnitCommitOutcome::Vanished) => {
                    let _ = crate::cache_lib::artifact_lease::remove_dir_all_exclusive(&unit_stage);
                    tracing::debug!(
                        unit = %unit.unit_id,
                        "skipping vanished live-sibling unit during seeding"
                    );
                    Ok(())
                }
                Err(err) => {
                    let _ = crate::cache_lib::artifact_lease::remove_dir_all_exclusive(&unit_stage);
                    Err(err)
                }
            }
        })
}

enum UnitCommitOutcome {
    Seeded,
    AlreadyExists,
    PathLeak,
    Vanished,
}

fn is_build_script_archive_or_obj(path: &Path) -> bool {
    path.extension()
        .and_then(|e| e.to_str())
        .is_some_and(|ext| {
            ext.eq_ignore_ascii_case("a")
                || ext.eq_ignore_ascii_case("lib")
                || ext.eq_ignore_ascii_case("o")
                || ext.eq_ignore_ascii_case("obj")
        })
}

fn is_fingerprint_json(path: &Path) -> bool {
    path.extension()
        .and_then(|e| e.to_str())
        .is_some_and(|ext| ext.eq_ignore_ascii_case("json"))
}

fn is_rewritable_run_file(path: &Path) -> bool {
    matches!(
        path.file_name().and_then(|n| n.to_str()),
        Some("root-output" | "stdout" | "stderr" | "output")
    )
}

fn stage_one_unit_file(
    src_file: &Path,
    unit_stage: &Path,
    policy: FileTransferPolicy,
    record_move: Option<&mut BTreeMap<PathBuf, PathBuf>>,
    ctx: &UnitScanContext<'_>,
    local_counters: &AtomicSeedCounters,
) -> Result<Option<UnitCommitOutcome>, SoldrError> {
    let rel = src_file
        .strip_prefix(ctx.src_profile)
        .map_err(|err| SoldrError::Io(io::Error::other(err.to_string())))?;
    let staged_path = unit_stage.join(rel);
    match scan_and_stage_file(
        src_file,
        &staged_path,
        policy,
        ctx.leak_matcher,
        ctx.target_rewrite,
        ctx.reflink_latch,
        local_counters,
    )? {
        StageFileOutcome::Staged => {
            if let Some(moves) = record_move {
                moves.insert(staged_path, ctx.lock.dst_profile().join(rel));
            }
            Ok(None)
        }
        StageFileOutcome::PathLeak => Ok(Some(UnitCommitOutcome::PathLeak)),
        StageFileOutcome::Vanished => Ok(Some(UnitCommitOutcome::Vanished)),
    }
}

/// Stage + scan `out/` and `run/` FIRST, then `fingerprint/` LAST so `out_mtime`
/// cannot race ahead of `fingerprint/invoked.timestamp` on a live sibling
/// (`ADV3-01`), then commit under `&SeedProfileLockGuard` (`ST-12`, `ADV3-03`).
fn scan_stage_and_commit_unit<F>(
    unit: &BuildDirUnit,
    rel_fp_dir: &Path,
    unit_stage: &Path,
    ctx: &UnitScanContext<'_>,
    before_unit_commit: &F,
) -> Result<UnitCommitOutcome, SoldrError>
where
    F: Fn(&str) -> Result<(), SoldrError>,
{
    fs::create_dir_all(unit_stage)?;
    let staged_fp_dir = unit_stage.join(rel_fp_dir);
    fs::create_dir_all(&staged_fp_dir)?;
    let mut staged_moves: BTreeMap<PathBuf, PathBuf> = BTreeMap::new();
    let local_counters = AtomicSeedCounters::default();

    // 1. Scan + stage run/ and out/ FIRST (ADV3-01).
    if let Some(early) =
        stage_unit_run_entries(unit, unit_stage, &mut staged_moves, ctx, &local_counters)?
    {
        return Ok(early);
    }
    if let Some(early) =
        stage_unit_out_entries(unit, unit_stage, &mut staged_moves, ctx, &local_counters)?
    {
        return Ok(early);
    }
    // 2. Scan + stage fingerprint/ LAST (ADV3-01).
    if let Some(early) = stage_unit_fingerprint_entries(unit, unit_stage, ctx, &local_counters)? {
        return Ok(early);
    }

    // Hook fires AFTER staging and BEFORE moving any file into dst_profile.
    before_unit_commit(&unit.unit_id)?;

    let final_fp_dir = ctx.lock.dst_profile().join(rel_fp_dir);
    match ctx
        .lock
        .commit_unit_moves(&staged_moves, Some((&staged_fp_dir, &final_fp_dir)))?
    {
        UnitCommitResult::Committed => {
            ctx.counters.files.files_materialized.fetch_add(
                local_counters.files_materialized.load(Ordering::Relaxed),
                Ordering::Relaxed,
            );
            ctx.counters.files.files_reflinked.fetch_add(
                local_counters.files_reflinked.load(Ordering::Relaxed),
                Ordering::Relaxed,
            );
            ctx.counters.files.files_copied.fetch_add(
                local_counters.files_copied.load(Ordering::Relaxed),
                Ordering::Relaxed,
            );
            Ok(UnitCommitOutcome::Seeded)
        }
        UnitCommitResult::AlreadyExists => Ok(UnitCommitOutcome::AlreadyExists),
    }
}

fn stage_unit_run_entries(
    unit: &BuildDirUnit,
    unit_stage: &Path,
    staged_moves: &mut BTreeMap<PathBuf, PathBuf>,
    ctx: &UnitScanContext<'_>,
    local_counters: &AtomicSeedCounters,
) -> Result<Option<UnitCommitOutcome>, SoldrError> {
    for entry in &unit.run_entries {
        let src_file = match entry {
            WalkedEntry::RegularFile(p) => p,
            WalkedEntry::SafeRelSymlink { .. } | WalkedEntry::UnsafeSymlink(_) => {
                return Ok(Some(UnitCommitOutcome::PathLeak));
            }
        };
        let policy = if is_rewritable_run_file(src_file) {
            FileTransferPolicy::RewriteText {
                leak_policy: LeakScanPolicy::AllowTargetPrefixPlain,
                syntax: RewriteSyntax::PlainText,
            }
        } else {
            FileTransferPolicy::DirectKernelTransfer {
                leak_policy: LeakScanPolicy::ForbidAll,
            }
        };
        if let Some(early) = stage_one_unit_file(
            src_file,
            unit_stage,
            policy,
            Some(staged_moves),
            ctx,
            local_counters,
        )? {
            return Ok(Some(early));
        }
    }
    Ok(None)
}

fn stage_unit_out_entries(
    unit: &BuildDirUnit,
    unit_stage: &Path,
    staged_moves: &mut BTreeMap<PathBuf, PathBuf>,
    ctx: &UnitScanContext<'_>,
    local_counters: &AtomicSeedCounters,
) -> Result<Option<UnitCommitOutcome>, SoldrError> {
    let dep_entries = unit
        .out_entries
        .iter()
        .filter(|e| matches!(e, WalkedEntry::RegularFile(p) if unit.dep_info_paths.contains(p)));
    let other_entries = unit
        .out_entries
        .iter()
        .filter(|e| !matches!(e, WalkedEntry::RegularFile(p) if unit.dep_info_paths.contains(p)));
    for entry in dep_entries.chain(other_entries) {
        match entry {
            WalkedEntry::UnsafeSymlink(_) => return Ok(Some(UnitCommitOutcome::PathLeak)),
            WalkedEntry::SafeRelSymlink { path, target } => {
                let rel = path
                    .strip_prefix(ctx.src_profile)
                    .map_err(|err| SoldrError::Io(io::Error::other(err.to_string())))?;
                let staged_path = unit_stage.join(rel);
                if stage_relative_symlink(target, &staged_path, local_counters)? {
                    staged_moves.insert(staged_path, ctx.lock.dst_profile().join(rel));
                }
            }
            WalkedEntry::RegularFile(src_file) => {
                let is_dep_info = unit.dep_info_paths.contains(src_file);
                let policy = if is_dep_info {
                    FileTransferPolicy::RewriteText {
                        leak_policy: LeakScanPolicy::AllowTargetPrefixPlain,
                        syntax: RewriteSyntax::DepInfo,
                    }
                } else if unit.is_build_script_run && is_build_script_archive_or_obj(src_file) {
                    FileTransferPolicy::DirectKernelTransfer {
                        leak_policy: LeakScanPolicy::AllowTargetPrefixPlain,
                    }
                } else {
                    FileTransferPolicy::DirectKernelTransfer {
                        leak_policy: LeakScanPolicy::ForbidAll,
                    }
                };
                if let Some(early) = stage_one_unit_file(
                    src_file,
                    unit_stage,
                    policy,
                    Some(staged_moves),
                    ctx,
                    local_counters,
                )? {
                    return Ok(Some(early));
                }
            }
        }
    }
    Ok(None)
}

fn stage_unit_fingerprint_entries(
    unit: &BuildDirUnit,
    unit_stage: &Path,
    ctx: &UnitScanContext<'_>,
    local_counters: &AtomicSeedCounters,
) -> Result<Option<UnitCommitOutcome>, SoldrError> {
    if !is_completed_fingerprint_dir(&unit.fingerprint_dir) {
        return Ok(Some(UnitCommitOutcome::Vanished));
    }
    let fp_entries = match walk_tree_entries_tolerant(&unit.fingerprint_dir, None) {
        Ok(entries) => entries,
        Err(err) if err.kind() == io::ErrorKind::NotFound => {
            return Ok(Some(UnitCommitOutcome::Vanished));
        }
        Err(err) => return Err(err.into()),
    };
    for entry in fp_entries {
        let src_file = match entry {
            WalkedEntry::RegularFile(p) => p,
            WalkedEntry::SafeRelSymlink { .. } | WalkedEntry::UnsafeSymlink(_) => {
                return Ok(Some(UnitCommitOutcome::PathLeak));
            }
        };
        let policy = if is_fingerprint_json(&src_file) {
            FileTransferPolicy::RewriteText {
                leak_policy: LeakScanPolicy::AllowTargetPrefixJson,
                syntax: RewriteSyntax::JsonString,
            }
        } else {
            FileTransferPolicy::DirectKernelTransfer {
                leak_policy: LeakScanPolicy::ForbidAll,
            }
        };
        if let Some(early) =
            stage_one_unit_file(&src_file, unit_stage, policy, None, ctx, local_counters)?
        {
            return Ok(Some(early));
        }
    }
    Ok(None)
}

fn collect_build_dir_units(build_root: &Path) -> Result<Vec<BuildDirUnit>, SoldrError> {
    let pkg_dirs = list_sorted_subdirs_tolerant(build_root)?;
    let mut units = Vec::new();
    for pkg_dir in pkg_dirs {
        let Some(pkg_name) = pkg_dir
            .file_name()
            .and_then(|n| n.to_str())
            .map(str::to_owned)
        else {
            continue;
        };
        collect_pkg_build_dir_units(&pkg_dir, &pkg_name, &mut units)?;
    }
    Ok(units)
}

fn list_sorted_subdirs_tolerant(dir: &Path) -> Result<Vec<PathBuf>, SoldrError> {
    let entries = match fs::read_dir(dir) {
        Ok(entries) => entries,
        Err(err) if err.kind() == io::ErrorKind::NotFound => return Ok(Vec::new()),
        Err(err) => return Err(err.into()),
    };
    let mut dirs = Vec::new();
    for entry in entries {
        let entry = match entry {
            Ok(entry) => entry,
            Err(err) if err.kind() == io::ErrorKind::NotFound => continue,
            Err(err) => return Err(err.into()),
        };
        let path = entry.path();
        if is_real_dir(&path) {
            dirs.push(path);
        }
    }
    dirs.sort();
    Ok(dirs)
}

fn collect_pkg_build_dir_units(
    pkg_dir: &Path,
    pkg_name: &str,
    units: &mut Vec<BuildDirUnit>,
) -> Result<(), SoldrError> {
    for unit_dir in list_sorted_subdirs_tolerant(pkg_dir)? {
        let fp_dir = unit_dir.join("fingerprint");
        // ADV3-01: require a completed fingerprint directory.
        if !is_completed_fingerprint_dir(&fp_dir) {
            continue;
        }
        let Some(hash_name) = unit_dir.file_name().and_then(|n| n.to_str()) else {
            continue;
        };
        let out_dir = unit_dir.join("out");
        let out_entries = if is_real_dir(&out_dir) {
            match walk_tree_entries_tolerant(&out_dir, Some(&out_dir)) {
                Ok(entries) => entries,
                Err(err) if err.kind() == io::ErrorKind::NotFound => continue,
                Err(err) => return Err(err.into()),
            }
        } else {
            Vec::new()
        };
        let run_dir = unit_dir.join("run");
        let run_entries = if is_real_dir(&run_dir) {
            match walk_tree_entries_tolerant(&run_dir, None) {
                Ok(entries) => entries,
                Err(err) if err.kind() == io::ErrorKind::NotFound => continue,
                Err(err) => return Err(err.into()),
            }
        } else {
            Vec::new()
        };
        let dep_info_paths: Vec<PathBuf> = out_entries
            .iter()
            .filter_map(|entry| match entry {
                WalkedEntry::RegularFile(p)
                    if p.extension().and_then(|e| e.to_str()) == Some("d") =>
                {
                    Some(p.clone())
                }
                WalkedEntry::RegularFile(_)
                | WalkedEntry::SafeRelSymlink { .. }
                | WalkedEntry::UnsafeSymlink(_) => None,
            })
            .collect();
        let is_build_script_run = dep_info_paths.is_empty()
            && fs::symlink_metadata(run_dir.join("root-output"))
                .is_ok_and(|m| m.file_type().is_file());
        if dep_info_paths.is_empty() && !is_build_script_run {
            continue;
        }
        units.push(BuildDirUnit {
            unit_id: format!("{pkg_name}/{hash_name}"),
            pkg_name: pkg_name.to_owned(),
            dep_info_paths,
            out_entries,
            run_entries,
            fingerprint_dir: fp_dir,
            is_build_script_run,
        });
    }
    Ok(())
}
