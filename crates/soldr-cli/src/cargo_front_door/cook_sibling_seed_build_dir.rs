//! Cargo `build-dir-new-layout` (`target/<profile>/build/<pkg>/<hash>/{out,run,fingerprint}`)
//! sibling seeding and automatic front-door engagement (forge-ci/soldr#5027, #5765).

use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::fs;
use std::io;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};

use kernal_api::log::tracing;
use rayon::prelude::*;

use crate::core::SoldrError;

#[cfg(test)]
pub(super) use super::cook_sibling_seed_auto::resolve_dest_target_root_with_inputs;

use super::cook_sibling_seed::{
    all_sources_are_registry_or_git_cached, contains_non_target_workspace_bytes_with_finder,
    infer_cargo_home_raw, is_not_found_err, normalize_path, parse_dep_info_sources,
    stage_single_file_from_bytes, verify_cargo_home_identity, walk_regular_files_tolerant,
    AtomicSeedCounters, SiblingSeedOptions, SiblingSeedReport, SubsliceFinder, TargetRewrite,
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

#[derive(Default)]
struct ParallelUnitCounters {
    units_seeded: AtomicU64,
    units_skipped_existing: AtomicU64,
    units_skipped_path_leak: AtomicU64,
    files: AtomicSeedCounters,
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
    reason = "build-dir sibling seeding threads options, directories, rewrite rules, and commit callback"
)]
pub(super) fn seed_build_dir_new_layout<F>(
    opts: &SiblingSeedOptions,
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
    F: Fn(&str) -> Result<(), SoldrError> + Sync,
{
    let build_root = src_profile.join("build");
    if !build_root.is_dir() {
        return Ok(());
    }

    let units = collect_build_dir_units(&build_root)?;
    if units.is_empty() {
        return Ok(());
    }

    let (eligible_run_units, eligible_compile_units, skipped_first_party) =
        classify_build_dir_units(
            units,
            opts.sibling_cargo_home.as_deref(),
            sibling_ws_norm,
            sibling_target_norm,
            dest_cargo_home_norm,
        )?;
    report.units_skipped_first_party += skipped_first_party;

    if eligible_run_units.is_empty() && eligible_compile_units.is_empty() {
        return Ok(());
    }

    let ws_str = sibling_ws_norm.to_string_lossy().into_owned();
    let target_str = sibling_target_norm.to_string_lossy().into_owned();
    let ws_bytes = ws_str.as_bytes();
    let target_bytes = target_str.as_bytes();
    let ws_finder = SubsliceFinder::new(ws_bytes);
    let ws_json_owned = ws_str.contains('\\').then(|| ws_str.replace('\\', "\\\\"));
    let target_json_owned = ws_json_owned
        .is_some()
        .then(|| target_str.replace('\\', "\\\\"));
    let ws_json_finder = ws_json_owned
        .as_deref()
        .map(|s| SubsliceFinder::new(s.as_bytes()));

    // One shared staging root per seed run instead of one TempDir per unit (MAT-05).
    let shared_stage =
        kernal_api::fs::TemporaryDirectory::in_directory(dst_profile, ".soldr-seed-stage-")?;
    let counters = ParallelUnitCounters::default();
    let scan_ctx = UnitScanContext {
        src_profile,
        dst_profile,
        shared_stage_root: shared_stage.path(),
        ws_finder: &ws_finder,
        target_bytes,
        ws_json_finder: ws_json_finder.as_ref(),
        target_json_bytes: target_json_owned.as_deref().map(str::as_bytes),
        target_rewrite,
        reflink_supported,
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
    explicit_sibling_cargo_home: Option<&Path>,
    sibling_ws_norm: &Path,
    sibling_target_norm: &Path,
    dest_cargo_home_norm: &Path,
) -> Result<(Vec<BuildDirUnit>, Vec<BuildDirUnit>, u64), SoldrError> {
    // Parse all compile-unit `.d` dep-info files ONCE in parallel, tolerating
    // vanished files from a concurrently building live sibling (MAT-04, MAT-05).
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
                for dep in &unit.dep_info_paths {
                    match parse_dep_info_sources(dep) {
                        Ok(sources) => all_sources.extend(sources),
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
                Ok(Some((unit, all_sources)))
            },
        )
        .collect::<Result<Vec<_>, _>>()?;

    let parsed_compile_units: Vec<(BuildDirUnit, Vec<PathBuf>)> =
        parsed_compile_units.into_iter().flatten().collect();

    // Deduplicate raw CARGO_HOME prefixes before canonicalizing (MAT-05).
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
    src_profile: &'a Path,
    dst_profile: &'a Path,
    shared_stage_root: &'a Path,
    ws_finder: &'a SubsliceFinder<'a>,
    target_bytes: &'a [u8],
    ws_json_finder: Option<&'a SubsliceFinder<'a>>,
    target_json_bytes: Option<&'a [u8]>,
    target_rewrite: &'a TargetRewrite<'a>,
    reflink_supported: &'a AtomicBool,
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
            if ctx.dst_profile.join(rel_fp).is_dir() {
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

fn file_leaks_workspace_path(
    bytes: &[u8],
    allow_target_prefix: bool,
    json_escaped: bool,
    ctx: &UnitScanContext<'_>,
) -> bool {
    if ctx.ws_finder.is_empty() {
        return false;
    }
    let raw_leaks = if allow_target_prefix {
        contains_non_target_workspace_bytes_with_finder(bytes, ctx.ws_finder, ctx.target_bytes)
    } else {
        ctx.ws_finder.contains_in(bytes)
    };
    if raw_leaks {
        return true;
    }
    if json_escaped {
        if let Some(json_finder) = ctx.ws_json_finder {
            return if allow_target_prefix {
                contains_non_target_workspace_bytes_with_finder(
                    bytes,
                    json_finder,
                    ctx.target_json_bytes.unwrap_or(&[]),
                )
            } else {
                json_finder.contains_in(bytes)
            };
        }
    }
    false
}

struct FileStagePolicy {
    allow_target_prefix: bool,
    rewrite_target_prefix: bool,
    json_escaped: bool,
}

fn scan_and_stage_one_file(
    src_file: &Path,
    unit_stage: &Path,
    policy: FileStagePolicy,
    record_move: Option<&mut BTreeMap<PathBuf, PathBuf>>,
    ctx: &UnitScanContext<'_>,
    local_counters: &AtomicSeedCounters,
) -> Result<Option<UnitCommitOutcome>, SoldrError> {
    let bytes = match fs::read(src_file) {
        Ok(bytes) => bytes,
        Err(err) if err.kind() == io::ErrorKind::NotFound => {
            return Ok(Some(UnitCommitOutcome::Vanished));
        }
        Err(err) => return Err(err.into()),
    };
    if file_leaks_workspace_path(&bytes, policy.allow_target_prefix, policy.json_escaped, ctx) {
        return Ok(Some(UnitCommitOutcome::PathLeak));
    }
    let rel = src_file
        .strip_prefix(ctx.src_profile)
        .map_err(|err| SoldrError::Io(io::Error::other(err.to_string())))?;
    let staged_path = unit_stage.join(rel);
    if !stage_single_file_from_bytes(
        src_file,
        &staged_path,
        Some(&bytes),
        policy.rewrite_target_prefix,
        policy.json_escaped,
        ctx.target_rewrite,
        ctx.reflink_supported,
        local_counters,
    )? {
        return Ok(Some(UnitCommitOutcome::Vanished));
    }
    if let Some(moves) = record_move {
        moves.insert(staged_path, ctx.dst_profile.join(rel));
    }
    Ok(None)
}

/// Single-pass scan + stage + atomic fingerprint-last commit for one unit.
/// Scans small metadata files (`fingerprint/`, `run/`, `.d`) first to fail fast
/// on path leaks, and passes already-read bytes directly to staging to avoid
/// double-reading multi-GiB artifacts on non-reflink filesystems (MAT-03, MAT-05).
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
    let fp_files = match walk_regular_files_tolerant(&unit.fingerprint_dir) {
        Ok(files) => files,
        Err(err) if err.kind() == io::ErrorKind::NotFound => {
            return Ok(UnitCommitOutcome::Vanished)
        }
        Err(err) => return Err(err.into()),
    };

    fs::create_dir_all(unit_stage)?;
    let staged_fp_dir = unit_stage.join(rel_fp_dir);
    fs::create_dir_all(&staged_fp_dir)?;
    let mut staged_moves: BTreeMap<PathBuf, PathBuf> = BTreeMap::new();
    let local_counters = AtomicSeedCounters::default();

    // 1. Scan + stage fingerprint/ files first (small) — committed LAST.
    for src_file in fp_files {
        let is_json = is_fingerprint_json(&src_file);
        let policy = FileStagePolicy {
            allow_target_prefix: is_json,
            rewrite_target_prefix: is_json,
            json_escaped: is_json,
        };
        if let Some(early) =
            scan_and_stage_one_file(&src_file, unit_stage, policy, None, ctx, &local_counters)?
        {
            return Ok(early);
        }
    }

    // 2. Scan + stage run/ files (small).
    for src_file in &unit.run_files {
        let rewrite = is_rewritable_run_file(src_file);
        let policy = FileStagePolicy {
            allow_target_prefix: rewrite,
            rewrite_target_prefix: rewrite,
            json_escaped: false,
        };
        if let Some(early) = scan_and_stage_one_file(
            src_file,
            unit_stage,
            policy,
            Some(&mut staged_moves),
            ctx,
            &local_counters,
        )? {
            return Ok(early);
        }
    }

    // 3. Scan + stage out/ files (.d files first, then larger binaries/archives).
    let dep_first = unit
        .out_files
        .iter()
        .filter(|f| unit.dep_info_paths.contains(*f))
        .chain(
            unit.out_files
                .iter()
                .filter(|f| !unit.dep_info_paths.contains(*f)),
        );
    for src_file in dep_first {
        let is_dep_info = unit.dep_info_paths.contains(src_file);
        let policy = FileStagePolicy {
            allow_target_prefix: is_dep_info
                || (unit.is_build_script_run && is_build_script_archive_or_obj(src_file)),
            rewrite_target_prefix: is_dep_info,
            json_escaped: false,
        };
        if let Some(early) = scan_and_stage_one_file(
            src_file,
            unit_stage,
            policy,
            Some(&mut staged_moves),
            ctx,
            &local_counters,
        )? {
            return Ok(early);
        }
    }

    // Hook fires AFTER staging and BEFORE moving any file into dst_profile.
    before_unit_commit(&unit.unit_id)?;

    // Commit out/ and run/ files first.
    for (src, dst) in staged_moves {
        if let Some(parent) = dst.parent() {
            fs::create_dir_all(parent)?;
        }
        fs::rename(&src, &dst)?;
    }
    // Commit fingerprint/ LAST so an interrupted seed never leaves a forged fingerprint.
    let final_fp_dir = ctx.dst_profile.join(rel_fp_dir);
    if let Some(parent) = final_fp_dir.parent() {
        fs::create_dir_all(parent)?;
    }
    fs::rename(&staged_fp_dir, &final_fp_dir)?;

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
        if path.is_dir() {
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
        if !fp_dir.is_dir() {
            continue;
        }
        let Some(hash_name) = unit_dir.file_name().and_then(|n| n.to_str()) else {
            continue;
        };
        let out_dir = unit_dir.join("out");
        let out_files = if out_dir.is_dir() {
            match walk_regular_files_tolerant(&out_dir) {
                Ok(files) => files,
                Err(err) if err.kind() == io::ErrorKind::NotFound => continue,
                Err(err) => return Err(err.into()),
            }
        } else {
            Vec::new()
        };
        let run_dir = unit_dir.join("run");
        let run_files = if run_dir.is_dir() {
            match walk_regular_files_tolerant(&run_dir) {
                Ok(files) => files,
                Err(err) if err.kind() == io::ErrorKind::NotFound => continue,
                Err(err) => return Err(err.into()),
            }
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
            pkg_name: pkg_name.to_owned(),
            dep_info_paths,
            out_files,
            run_files,
            fingerprint_dir: fp_dir,
            is_build_script_run,
        });
    }
    Ok(())
}
