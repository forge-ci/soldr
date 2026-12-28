//! Cargo `build-dir-new-layout` (`target/<profile>/build/<pkg>/<hash>/{out,run,fingerprint}`)
//! sibling seeding and automatic front-door engagement (forge-ci/soldr#5027, #5765).

use std::collections::{BTreeMap, BTreeSet, HashMap};
use std::fs;
use std::io;
use std::path::{Component, Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};

use kernal_api::hash::Sha256Hasher;
use kernal_api::log::tracing;
use rayon::prelude::*;

use crate::core::SoldrError;

use super::cook_hydrate::profile_dir_name;
use super::cook_hydrate_profile::hydrate_profile_name;
use super::cook_sibling_seed::{
    all_sources_are_registry_or_git_cached, contains_non_target_workspace_bytes_with_finder,
    discover_sibling_worktrees, infer_cargo_home_raw, is_not_found_err, normalize_path,
    parse_dep_info_sources, resolve_active_cargo_home, resolve_profile_dir,
    seed_registry_and_git_units_from_sibling, stage_single_file_from_bytes,
    verify_cargo_home_identity, walk_regular_files_tolerant, AtomicSeedCounters,
    SiblingSeedOptions, SiblingSeedReport, SubsliceFinder, TargetRewrite,
};

const SEED_STAMP_FILE_NAME: &str = ".soldr-sibling-seed.stamp";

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

/// Count candidate warm unit directories in a profile dir to rank siblings and
/// decide whether bounded top-up seeding is warranted.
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

fn hash_cargo_lock(workspace_root: &Path) -> Option<[u8; 32]> {
    let bytes = fs::read(workspace_root.join("Cargo.lock")).ok()?;
    let mut hasher = Sha256Hasher::new();
    hasher.update(&bytes);
    Some(*hasher.finalize().as_bytes())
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

fn cli_manifest_path(args: &[String]) -> Option<PathBuf> {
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

struct PickedSibling {
    workspace: PathBuf,
    target: PathBuf,
    warm_units: usize,
    lock_sha_hex: String,
}

/// Pick the best sibling `(workspace, target_root)` for `(target_triple, profile)`,
/// ranking by `(cargo_lock_sha256_matches, warm_unit_count)` (MAT-06).
///
/// When `strict_relative_target` is true (e.g. Dylint nightly lanes, MAT-02),
/// ONLY matching relative target paths (`sib_ws.join(rel_target)`) are eligible
/// and fallback to `sib_ws/target` (or own `workspace_root/target`) is disabled.
/// When `strict_relative_target` is false and `dest_target != workspace_root/target`
/// (e.g. `target/lint-targets/<lane>`), self `workspace_root/target` is also
/// eligible as a candidate (MAT-06).
fn pick_warmest_sibling(
    workspace_root: &Path,
    dest_target: &Path,
    siblings: &[PathBuf],
    target_triple: Option<&str>,
    profile: &str,
    strict_relative_target: bool,
) -> Option<PickedSibling> {
    let ws_norm = normalize_path(workspace_root);
    let dest_norm = normalize_path(dest_target);
    let rel_target = dest_norm.strip_prefix(&ws_norm).ok().map(Path::to_path_buf);
    let self_lock = hash_cargo_lock(workspace_root);

    let mut best: Option<((bool, usize), PickedSibling)> = None;
    let mut consider = |cand_ws: &Path, cand_target: PathBuf, cand_lock: Option<[u8; 32]>| {
        if normalize_path(&cand_target) == dest_norm {
            return;
        }
        let sib_profile = resolve_profile_dir(&cand_target, target_triple, profile);
        let units = count_warm_units(&sib_profile);
        if units == 0 {
            return;
        }
        let lock_matches = self_lock.is_some() && cand_lock == self_lock;
        let rank = (lock_matches, units);
        if best.as_ref().is_none_or(|(best_rank, _)| rank > *best_rank) {
            best = Some((
                rank,
                PickedSibling {
                    workspace: cand_ws.to_path_buf(),
                    target: cand_target,
                    warm_units: units,
                    lock_sha_hex: hex_sha256_opt(cand_lock),
                },
            ));
        }
    };

    for sib_ws in siblings {
        let sib_lock = hash_cargo_lock(sib_ws);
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
            consider(sib_ws, sib_target, sib_lock);
        }
    }

    if !strict_relative_target {
        let self_default_target = workspace_root.join("target");
        if normalize_path(&self_default_target) != dest_norm {
            consider(workspace_root, self_default_target, self_lock);
        }
    }

    best.map(|(_, picked)| picked)
}

fn format_seed_stamp(picked: &PickedSibling) -> String {
    format!(
        "{}\n{}\n{}\n",
        normalize_path(&picked.target).display(),
        picked.warm_units,
        picked.lock_sha_hex
    )
}

fn read_seed_stamp(dst_profile: &Path) -> Option<String> {
    fs::read_to_string(dst_profile.join(SEED_STAMP_FILE_NAME)).ok()
}

fn write_seed_stamp(dst_profile: &Path, content: &str) {
    let _ = fs::write(dst_profile.join(SEED_STAMP_FILE_NAME), content);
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
    /// When true (Dylint nightly lanes), seed strictly from matching relative
    /// target paths and never fall back to stable `target/`.
    pub(crate) strict_relative_target: bool,
}

/// Best-effort automatic sibling seeding for a fresh worktree target dir
/// (called from `cargo_front_door::run_prepare`, soldr#5027, #5765).
pub(crate) async fn maybe_auto_seed_from_sibling(args: &[String]) {
    if !sibling_seed_enabled() {
        return;
    }
    let is_dylint = crate::dylint_toolchain::active_scope_channel().is_some()
        || super::subcommand::first_cargo_subcommand(args) == Some("dylint");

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
    let profile = profile_dir_name(&hydrate_profile_name(args)).to_owned();

    let mut targets = Vec::new();
    let mut seen_triples = BTreeSet::new();
    for raw in super::subcommand::cargo_args_targets(args) {
        if seen_triples.insert(raw.to_owned()) {
            match crate::core::TargetSpec::parse(raw) {
                Ok(spec) => targets.push(spec),
                Err(err) => {
                    tracing::warn!(
                        target = raw,
                        %err,
                        "skipping sibling auto-seed for invalid --target"
                    );
                }
            }
        }
    }

    let _ = auto_seed_targets_for_workspace(
        &workspace_root,
        &dest_target,
        &targets,
        &profile,
        &dest_cargo_home,
        is_dylint,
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
    profile: &str,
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

    // Always seed the host profile first (handles plain host builds AND ensures
    // host proc-macros / build_script_build binaries are present before any
    // `--target <triple>` units, MAT-01).
    let host_inputs = AutoSeedInputs {
        workspace_root,
        dest_target,
        target_triple: None,
        profile,
        dest_cargo_home,
        strict_relative_target,
    };
    let mut combined = auto_seed_single_target_with_siblings(&host_inputs, &siblings);

    for spec in targets {
        let target_inputs = AutoSeedInputs {
            workspace_root,
            dest_target,
            target_triple: Some(spec),
            profile,
            dest_cargo_home,
            strict_relative_target,
        };
        let target_report = auto_seed_single_target_with_siblings(&target_inputs, &siblings);
        combined = merge_seed_reports(combined, target_report);
    }

    combined
}

/// Testable core for automatic sibling seeding: when `target_triple.is_some()`,
/// seeds the host profile (`None`) first before `Some(triple)` (MAT-01).
#[cfg(test)]
pub(crate) async fn auto_seed_for_workspace(
    inputs: &AutoSeedInputs<'_>,
) -> Option<SiblingSeedReport> {
    let targets: Vec<crate::core::TargetSpec> = inputs.target_triple.cloned().into_iter().collect();
    auto_seed_targets_for_workspace(
        inputs.workspace_root,
        inputs.dest_target,
        &targets,
        inputs.profile,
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
        resolve_profile_dir(inputs.dest_target, target_str.as_deref(), inputs.profile);
    let picked = pick_warmest_sibling(
        inputs.workspace_root,
        inputs.dest_target,
        siblings,
        target_str.as_deref(),
        inputs.profile,
        inputs.strict_relative_target,
    )?;

    // MAT-06: bounded idempotent top-up instead of permanently bailing out on 1 unit.
    let dst_units = count_warm_units(&dst_profile);
    if picked.warm_units <= dst_units {
        return None;
    }
    let expected_stamp = format_seed_stamp(&picked);
    if dst_units > 0 && read_seed_stamp(&dst_profile).as_deref() == Some(expected_stamp.as_str()) {
        return None;
    }

    let report = match seed_registry_and_git_units_from_sibling(&SiblingSeedOptions {
        sibling_workspace: picked.workspace.clone(),
        sibling_target: picked.target.clone(),
        dest_target: inputs.dest_target.to_path_buf(),
        target_triple: inputs.target_triple.cloned(),
        profile: inputs.profile.to_owned(),
        dest_cargo_home: inputs.dest_cargo_home.to_path_buf(),
        sibling_cargo_home: None,
    }) {
        Ok(report) => report,
        Err(err) => {
            tracing::warn!(
                sibling = %picked.workspace.display(),
                dest = %inputs.dest_target.display(),
                profile = inputs.profile,
                target = ?target_str,
                %err,
                "sibling worktree auto-seed failed"
            );
            return None;
        }
    };

    write_seed_stamp(&dst_profile, &expected_stamp);
    if report.units_seeded > 0 {
        tracing::info!(
            units_seeded = report.units_seeded,
            units_skipped_existing = report.units_skipped_existing,
            units_skipped_path_leak = report.units_skipped_path_leak,
            files_reflinked = report.files_reflinked,
            files_copied = report.files_copied,
            elapsed_ms = report.elapsed_ms,
            sibling = %picked.workspace.display(),
            "auto-seeded worktree target dir from sibling worktree"
        );
    }
    Some(report)
}
