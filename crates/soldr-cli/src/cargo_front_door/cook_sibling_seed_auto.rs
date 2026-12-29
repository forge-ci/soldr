//! Automatic front-door sibling worktree selection, ranking, and multi-target
//! seeding orchestration (forge-ci/soldr#5027, #5765).

use std::collections::BTreeSet;
use std::fs;
use std::path::{Component, Path, PathBuf};

use kernal_api::hash::Sha256Hasher;
use kernal_api::log::tracing;

use super::cook_hydrate::profile_dir_name;
use super::cook_hydrate_profile::hydrate_profile_name;
use super::cook_sibling_seed::{
    discover_sibling_worktrees, normalize_path, resolve_active_cargo_home, resolve_profile_dir,
    seed_registry_and_git_units_from_sibling, SiblingSeedOptions, SiblingSeedReport,
};

const SEED_STAMP_FILE_NAME: &str = ".soldr-sibling-seed.stamp";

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
