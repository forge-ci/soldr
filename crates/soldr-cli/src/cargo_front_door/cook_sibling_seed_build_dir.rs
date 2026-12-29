//! Cargo `build-dir-new-layout` (`target/<profile>/build/<pkg>/<hash>/{out,run,fingerprint}`)
//! sibling seeding and automatic front-door engagement (forge-ci/soldr#5027, #5765, #5830).

use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::fs;
use std::io;
use std::path::{Component, Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::Instant;

use kernal_api::hash::Sha256Hasher;
use kernal_api::log::tracing;
use rayon::prelude::*;
use soldr_core::cargo_args::CargoInvocation;

use crate::core::SoldrError;

use super::cook_hydrate::resolve_configured_build_targets;
use super::cook_hydrate_profile::hydrate_profile_name;
use super::cook_sibling_seed::io_ops::{
    all_dep_info_targets_exist, is_completed_fingerprint_dir, parse_dep_info_full,
    scan_and_stage_file, stage_relative_symlink, walk_tree_entries_tolerant, FileTransferPolicy,
    StageFileOutcome, WalkedEntry,
};
use super::cook_sibling_seed::types::{
    normalize_path, CargoHomeDir, DestTargetDir, LeakScanPolicy, PathLeakMatcher, ProfileDirName,
    RewriteSyntax, SeedProfileLockGuard, SiblingTargetDir, TargetRewrite, UnitCommitResult,
    VolumeReflinkLatch, WorktreeRoot,
};
use super::cook_sibling_seed::{
    all_sources_are_registry_or_git_cached, discover_sibling_worktrees, infer_cargo_home_raw,
    is_not_found_err, is_real_dir, resolve_active_cargo_home, resolve_profile_dir, seed_under_lock,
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
                    let _ = fs::remove_dir_all(&unit_stage);
                    ctx.counters
                        .units_skipped_existing
                        .fetch_add(1, Ordering::Relaxed);
                    Ok(())
                }
                Ok(UnitCommitOutcome::PathLeak) => {
                    let _ = fs::remove_dir_all(&unit_stage);
                    ctx.counters
                        .units_skipped_path_leak
                        .fetch_add(1, Ordering::Relaxed);
                    Ok(())
                }
                Ok(UnitCommitOutcome::Vanished) => {
                    let _ = fs::remove_dir_all(&unit_stage);
                    tracing::debug!(
                        unit = %unit.unit_id,
                        "skipping vanished live-sibling unit during seeding"
                    );
                    Ok(())
                }
                Err(err) => {
                    let _ = fs::remove_dir_all(&unit_stage);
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

/// Collect warm unit IDs in a profile dir (both legacy `.fingerprint/<id>` and
/// new-layout `build/<pkg>/<hash>` with completed fingerprint) for set-diff
/// top-up gating (`ADV3-19`).
fn collect_warm_unit_ids(profile_dir: &Path) -> BTreeSet<String> {
    let mut ids = BTreeSet::new();
    let legacy_fp = profile_dir.join(".fingerprint");
    if let Ok(entries) = fs::read_dir(&legacy_fp) {
        for entry in entries.flatten() {
            let path = entry.path();
            if is_completed_fingerprint_dir(&path) {
                ids.insert(format!("legacy:{}", entry.file_name().to_string_lossy()));
            }
        }
    }
    let build_dir = profile_dir.join("build");
    if let Ok(pkgs) = fs::read_dir(&build_dir) {
        for pkg in pkgs.flatten() {
            let pkg_path = pkg.path();
            if !is_real_dir(&pkg_path) {
                continue;
            }
            let pkg_name = pkg.file_name().to_string_lossy().into_owned();
            if let Ok(hashes) = fs::read_dir(&pkg_path) {
                for hash in hashes.flatten() {
                    if is_completed_fingerprint_dir(&hash.path().join("fingerprint")) {
                        ids.insert(format!(
                            "bd:{pkg_name}/{}",
                            hash.file_name().to_string_lossy()
                        ));
                    }
                }
            }
        }
    }
    ids
}

fn hash_cargo_lock(workspace_root: &Path) -> Option<[u8; 32]> {
    let bytes = fs::read(workspace_root.join("Cargo.lock")).ok()?;
    let mut hasher = Sha256Hasher::new();
    hasher.update(&bytes);
    Some(*hasher.finalize().as_bytes())
}

fn read_toolchain_channel(workspace_root: &Path) -> Option<String> {
    crate::core::read_rust_toolchain_manifest(workspace_root)
        .ok()
        .and_then(|m| m.channel)
        .map(|s| s.trim().to_owned())
        .filter(|s| !s.is_empty())
}

fn hex_sha256_opt(sha: Option<[u8; 32]>) -> String {
    match sha {
        Some(bytes) => crate::core::hex_lower(&bytes),
        None => "none".to_owned(),
    }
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

/// Resolve the Cargo workspace root from a manifest path (handling workspace
/// members invoked from subdirectories, `package.workspace`, and ancestor
/// `[workspace]` manifests respecting `workspace.exclude`, MAT-06).
pub(crate) fn resolve_workspace_root_from_manifest(manifest_path: &Path) -> PathBuf {
    let Some(manifest_dir) = manifest_path.parent() else {
        return manifest_path.to_path_buf();
    };
    let own = read_toml(manifest_path);
    if own.as_ref().is_some_and(|m| m.get("workspace").is_some()) {
        return manifest_dir.to_path_buf();
    }
    if let Some(pointer) = own
        .as_ref()
        .and_then(|m| m.get("package")?.get("workspace")?.as_str())
    {
        return lexically_normal(&manifest_dir.join(pointer));
    }
    for dir in manifest_dir.ancestors().skip(1) {
        let Some(candidate) = read_toml(&dir.join("Cargo.toml")) else {
            continue;
        };
        let Some(workspace) = candidate.get("workspace") else {
            continue;
        };
        if !workspace_excludes(workspace, dir, manifest_dir) {
            return dir.to_path_buf();
        }
    }
    manifest_dir.to_path_buf()
}

fn read_toml(path: &Path) -> Option<toml::Value> {
    toml::from_str(&fs::read_to_string(path).ok()?).ok()
}

fn workspace_excludes(workspace: &toml::Value, root: &Path, member: &Path) -> bool {
    let Ok(relative) = member.strip_prefix(root) else {
        return false;
    };
    workspace
        .get("exclude")
        .and_then(toml::Value::as_array)
        .is_some_and(|entries| {
            entries
                .iter()
                .filter_map(toml::Value::as_str)
                .any(|entry| relative.starts_with(entry))
        })
}

#[expect(
    clippy::wildcard_enum_match_arm,
    reason = "path component normalization"
)]
fn lexically_normal(path: &Path) -> PathBuf {
    let mut out = PathBuf::new();
    for component in path.components() {
        match component {
            Component::ParentDir => {
                out.pop();
            }
            Component::CurDir => {}
            other => out.push(other.as_os_str()),
        }
    }
    out
}

pub(crate) fn cli_manifest_path(args: &[String]) -> Option<PathBuf> {
    let mut iter = args.iter().take_while(|arg| arg.as_str() != "--");
    let mut found = None;
    while let Some(arg) = iter.next() {
        if arg == "--manifest-path" {
            if let Some(val) = iter.next() {
                found = Some(PathBuf::from(val));
            }
        } else if let Some(val) = arg.strip_prefix("--manifest-path=") {
            found = Some(PathBuf::from(val));
        }
    }
    let path = found?;
    if path.is_absolute() {
        Some(path)
    } else {
        std::env::current_dir().ok().map(|cwd| cwd.join(path))
    }
}

/// Compatibility classification for automatic sibling seeding (`ADV3-19`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum SiblingLanePolicy {
    /// Standard default toolchain & default flags: may fall back to sibling
    /// `target/` or own `workspace_root/target` when seeding a nested lane.
    Standard,
    /// Specialized lane (`dylint`, `miri`, `llvm-cov`, custom `RUSTFLAGS`, or
    /// `+toolchain` / `RUSTUP_TOOLCHAIN` override): ONLY seed from matching
    /// relative target paths, never falling back to default `target/`.
    StrictRelativeOnly,
    /// Explicit toolchain override (e.g. `+nightly` or `RUSTUP_TOOLCHAIN`)
    /// targeting the workspace's default `target/` directory: skip auto-seed
    /// altogether so incompatible units are never copied into `target/`.
    IncompatibleSkip,
}

pub(crate) fn classify_auto_seed_lane(
    args: &[String],
    workspace_root: &Path,
    dest_target: &Path,
    env_rustup_toolchain: Option<&str>,
    env_has_custom_rustflags: bool,
    is_dylint_scope: bool,
) -> SiblingLanePolicy {
    let parsed = CargoInvocation::parse(args);
    let subcmd = super::subcommand::first_cargo_subcommand(args);
    let is_special_subcmd =
        is_dylint_scope || matches!(subcmd, Some("dylint" | "miri" | "llvm-cov"));

    let workspace_channel = read_toolchain_channel(workspace_root);
    let override_tc = parsed.toolchain.as_deref().or_else(|| {
        env_rustup_toolchain
            .map(str::trim)
            .filter(|v| !v.is_empty())
    });
    let toolchain_mismatch =
        override_tc.is_some_and(|tc| workspace_channel.as_deref().is_none_or(|ws_ch| ws_ch != tc));

    let is_default_target =
        normalize_path(dest_target) == normalize_path(&workspace_root.join("target"));
    if toolchain_mismatch && is_default_target {
        return SiblingLanePolicy::IncompatibleSkip;
    }
    if is_special_subcmd || toolchain_mismatch || env_has_custom_rustflags {
        return SiblingLanePolicy::StrictRelativeOnly;
    }
    SiblingLanePolicy::Standard
}

struct PickedSibling {
    workspace: PathBuf,
    target: PathBuf,
    unit_ids: BTreeSet<String>,
    lock_sha_hex: String,
    toolchain_channel: String,
}

/// Pick the best compatible sibling `(workspace, target_root)` for
/// `(target_triple, profile)` (`ADV3-19`).
///
/// Hard compatibility gates:
/// - `Cargo.lock` SHA-256 MUST match (incompatible lockfiles are rejected).
/// - `rust-toolchain.toml` channel MUST match (incompatible toolchains rejected).
/// - When `strict_relative_target` is true, ONLY matching relative target paths
///   (`sib_ws.join(rel_target)`) are eligible; fallback to default `target/` is
///   disabled.
fn pick_warmest_sibling(
    workspace_root: &Path,
    dest_target: &Path,
    siblings: &[PathBuf],
    target_triple: Option<&str>,
    profile: &ProfileDirName,
    strict_relative_target: bool,
) -> Option<PickedSibling> {
    let ws_norm = normalize_path(workspace_root);
    let dest_norm = normalize_path(dest_target);
    let rel_target = dest_norm.strip_prefix(&ws_norm).ok().map(Path::to_path_buf);
    let self_lock = hash_cargo_lock(workspace_root);
    let self_channel = read_toolchain_channel(workspace_root);

    let mut best: Option<(usize, PickedSibling)> = None;
    let mut consider = |cand_ws: &Path,
                        cand_target: PathBuf,
                        cand_lock: Option<[u8; 32]>,
                        cand_channel: Option<&str>| {
        if normalize_path(&cand_target) == dest_norm {
            return;
        }
        // ADV3-19: hard-gate Cargo.lock and toolchain compatibility.
        if cand_lock != self_lock {
            return;
        }
        if cand_channel != self_channel.as_deref() {
            return;
        }
        let sib_profile = resolve_profile_dir(&cand_target, target_triple, profile);
        let unit_ids = collect_warm_unit_ids(&sib_profile);
        let units = unit_ids.len();
        if units == 0 {
            return;
        }
        if best
            .as_ref()
            .is_none_or(|(best_units, _)| units > *best_units)
        {
            best = Some((
                units,
                PickedSibling {
                    workspace: cand_ws.to_path_buf(),
                    target: cand_target,
                    unit_ids,
                    lock_sha_hex: hex_sha256_opt(cand_lock),
                    toolchain_channel: cand_channel.unwrap_or("default").to_owned(),
                },
            ));
        }
    };

    for sib_ws in siblings {
        let sib_lock = hash_cargo_lock(sib_ws);
        let sib_channel = read_toolchain_channel(sib_ws);
        let mut candidate_targets = Vec::new();
        if let Some(rel) = &rel_target {
            candidate_targets.push(sib_ws.join(rel));
        }
        if !strict_relative_target {
            let default_target = sib_ws.join("target");
            if !candidate_targets.contains(&default_target) {
                candidate_targets.push(default_target);
            }
        }
        for sib_target in candidate_targets {
            consider(sib_ws, sib_target, sib_lock, sib_channel.as_deref());
        }
    }

    if !strict_relative_target {
        let self_default_target = workspace_root.join("target");
        if normalize_path(&self_default_target) != dest_norm {
            consider(
                workspace_root,
                self_default_target,
                self_lock,
                self_channel.as_deref(),
            );
        }
    }

    best.map(|(_, picked)| picked)
}

fn format_seed_stamp(picked: &PickedSibling) -> String {
    let mut ids_hasher = Sha256Hasher::new();
    for id in &picked.unit_ids {
        ids_hasher.update(id.as_bytes());
        ids_hasher.update(b"\n");
    }
    let ids_hex = crate::core::hex_lower(ids_hasher.finalize().as_bytes());
    format!(
        "{}\n{}\n{}\n{}\n",
        normalize_path(&picked.target).display(),
        ids_hex,
        picked.lock_sha_hex,
        picked.toolchain_channel
    )
}

fn merge_seed_reports(
    a: Option<SiblingSeedReport>,
    b: Option<SiblingSeedReport>,
) -> Option<SiblingSeedReport> {
    match (a, b) {
        (None, None) => None,
        (Some(r), None) | (None, Some(r)) => Some(r),
        (Some(mut x), Some(y)) => {
            x.units_seeded += y.units_seeded;
            x.units_skipped_first_party += y.units_skipped_first_party;
            x.units_skipped_path_leak += y.units_skipped_path_leak;
            x.units_skipped_existing += y.units_skipped_existing;
            x.files_materialized += y.files_materialized;
            x.files_reflinked += y.files_reflinked;
            x.files_copied += y.files_copied;
            x.elapsed_ms += y.elapsed_ms;
            Some(x)
        }
    }
}

/// Frozen inputs for automatic sibling worktree seeding (`soldr#5506`, `ST-11`).
#[derive(Debug, Clone)]
pub(crate) struct AutoSeedInputs<'a> {
    pub(crate) workspace_root: &'a Path,
    pub(crate) dest_target: &'a Path,
    pub(crate) target_triple: Option<&'a crate::core::TargetSpec>,
    pub(crate) profile: ProfileDirName,
    pub(crate) dest_cargo_home: &'a Path,
    /// When true (Dylint / nightly / custom RUSTFLAGS lanes), seed strictly from
    /// matching relative target paths and never fall back to default `target/`.
    pub(crate) strict_relative_target: bool,
}

/// Best-effort automatic sibling seeding for a fresh worktree target dir
/// (called from `cargo_front_door::run_prepare`, soldr#5027, #5765, #5830).
pub(crate) async fn maybe_auto_seed_from_sibling(args: &[String]) {
    if !sibling_seed_enabled() {
        return;
    }
    let Some(manifest_path) =
        cli_manifest_path(args).or_else(crate::trampoline::find_nearest_manifest)
    else {
        return;
    };
    let workspace_root = resolve_workspace_root_from_manifest(&manifest_path);
    let Ok(dest_cargo_home) = resolve_active_cargo_home() else {
        return;
    };
    let dest_target = resolve_dest_target_root(&workspace_root, args);

    let is_dylint_scope = crate::dylint_toolchain::active_scope_channel().is_some();
    let env_rustup_tc = crate::core::EnvKey::RustupToolchain.var().ok();
    let has_custom_rustflags = [
        crate::core::EnvKey::Rustflags,
        crate::core::EnvKey::CargoEncodedRustflags,
        crate::core::EnvKey::CargoBuildRustflags,
    ]
    .into_iter()
    .any(|k| k.var().is_ok_and(|v| !v.trim().is_empty()));

    let lane_policy = classify_auto_seed_lane(
        args,
        &workspace_root,
        &dest_target,
        env_rustup_tc.as_deref(),
        has_custom_rustflags,
        is_dylint_scope,
    );
    let strict_relative_target = match lane_policy {
        SiblingLanePolicy::IncompatibleSkip => return,
        SiblingLanePolicy::StrictRelativeOnly => true,
        SiblingLanePolicy::Standard => false,
    };

    let profile = ProfileDirName::from_profile_str(&hydrate_profile_name(args));
    let cwd = std::env::current_dir().unwrap_or_else(|_| workspace_root.clone());
    let env_build_target = crate::core::EnvKey::CargoBuildTarget.var().ok();

    let mut targets = Vec::new();
    for raw in resolve_configured_build_targets(
        &cwd,
        args,
        env_build_target.as_deref(),
        Some(&dest_cargo_home),
    ) {
        match crate::core::TargetSpec::parse(&raw) {
            Ok(spec) => targets.push(spec),
            Err(err) => {
                tracing::warn!(
                    target = raw,
                    %err,
                    "skipping sibling auto-seed for invalid build target"
                );
            }
        }
    }

    let _ = auto_seed_targets_for_workspace(
        &workspace_root,
        &dest_target,
        &targets,
        &profile,
        &dest_cargo_home,
        strict_relative_target,
    )
    .await;
}

/// Seed host profile ONCE (when any `--target` is present, MAT-01), then each
/// unique requested target triple (MAT-02). When `targets` is empty, seeds the
/// host profile (`target_triple: None`).
pub(crate) async fn auto_seed_targets_for_workspace(
    workspace_root: &Path,
    dest_target: &Path,
    targets: &[crate::core::TargetSpec],
    profile: &ProfileDirName,
    dest_cargo_home: &Path,
    strict_relative_target: bool,
) -> Option<SiblingSeedReport> {
    let siblings = match discover_sibling_worktrees(workspace_root).await {
        Ok(siblings) => siblings,
        Err(err) => {
            tracing::warn!(
                workspace = %workspace_root.display(),
                %err,
                "sibling worktree discovery failed during auto-seed"
            );
            Vec::new()
        }
    };

    let host_inputs = AutoSeedInputs {
        workspace_root,
        dest_target,
        target_triple: None,
        profile: profile.clone(),
        dest_cargo_home,
        strict_relative_target,
    };
    let mut combined = auto_seed_single_target_with_siblings(&host_inputs, &siblings);

    for spec in targets {
        let target_inputs = AutoSeedInputs {
            workspace_root,
            dest_target,
            target_triple: Some(spec),
            profile: profile.clone(),
            dest_cargo_home,
            strict_relative_target,
        };
        let target_report = auto_seed_single_target_with_siblings(&target_inputs, &siblings);
        combined = merge_seed_reports(combined, target_report);
    }

    combined
}

#[cfg(test)]
pub(crate) async fn auto_seed_for_workspace(
    inputs: &AutoSeedInputs<'_>,
) -> Option<SiblingSeedReport> {
    let targets: Vec<crate::core::TargetSpec> = inputs.target_triple.cloned().into_iter().collect();
    auto_seed_targets_for_workspace(
        inputs.workspace_root,
        inputs.dest_target,
        &targets,
        &inputs.profile,
        inputs.dest_cargo_home,
        inputs.strict_relative_target,
    )
    .await
}

fn auto_seed_single_target_with_siblings(
    inputs: &AutoSeedInputs<'_>,
    siblings: &[PathBuf],
) -> Option<SiblingSeedReport> {
    let target_str = inputs.target_triple.map(crate::core::TargetSpec::triple);
    let dst_profile =
        resolve_profile_dir(inputs.dest_target, target_str.as_deref(), &inputs.profile);
    let picked = pick_warmest_sibling(
        inputs.workspace_root,
        inputs.dest_target,
        siblings,
        target_str.as_deref(),
        &inputs.profile,
        inputs.strict_relative_target,
    )?;

    // ST-12 / ADV3-19: acquire SeedProfileLockGuard BEFORE inspecting destination
    // units or reading/writing `.soldr-sibling-seed.stamp`.
    let lock = match SeedProfileLockGuard::acquire(&dst_profile) {
        Ok(lock) => lock,
        Err(err) => {
            tracing::warn!(
                dest = %dst_profile.display(),
                %err,
                "failed to acquire sibling seed lock"
            );
            return None;
        }
    };

    // ADV3-19: compare eligible unit IDs (set-diff) rather than raw counts so
    // wrong-hash units already in dst_profile cannot block top-up seeding.
    let dst_unit_ids = collect_warm_unit_ids(lock.dst_profile());
    let has_missing_units = picked.unit_ids.iter().any(|id| !dst_unit_ids.contains(id));
    if !has_missing_units {
        return None;
    }

    let expected_stamp = format_seed_stamp(&picked);
    if !dst_unit_ids.is_empty()
        && lock.read_seed_stamp().as_deref() == Some(expected_stamp.as_str())
    {
        return None;
    }

    let opts = SiblingSeedOptions {
        sibling_workspace: WorktreeRoot::new(picked.workspace.clone()),
        sibling_target: SiblingTargetDir::new(picked.target.clone()),
        dest_target: DestTargetDir::new(inputs.dest_target.to_path_buf()),
        target_triple: inputs.target_triple.cloned(),
        profile: inputs.profile.clone(),
        dest_cargo_home: CargoHomeDir::new(inputs.dest_cargo_home.to_path_buf()),
        sibling_cargo_home: None,
    };

    let report = match seed_under_lock(&lock, &opts, Instant::now(), &|_| Ok(())) {
        Ok(report) => report,
        Err(err) => {
            tracing::warn!(
                sibling = %picked.workspace.display(),
                dest = %inputs.dest_target.display(),
                profile = %inputs.profile,
                target = ?target_str,
                %err,
                "sibling worktree auto-seed failed"
            );
            return None;
        }
    };

    let _ = lock.write_seed_stamp_atomic(&expected_stamp);
    log_auto_seed_report(&report, &picked.workspace);
    Some(report)
}

fn log_auto_seed_report(report: &SiblingSeedReport, sibling_ws: &Path) {
    if report.units_seeded > 0 {
        tracing::info!(
            units_seeded = report.units_seeded,
            units_skipped_existing = report.units_skipped_existing,
            units_skipped_path_leak = report.units_skipped_path_leak,
            files_reflinked = report.files_reflinked,
            files_copied = report.files_copied,
            elapsed_ms = report.elapsed_ms,
            sibling = %sibling_ws.display(),
            "auto-seeded worktree target dir from sibling worktree"
        );
    }
}
