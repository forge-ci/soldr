//! Automatic front-door sibling worktree selection, compatibility gating, and
//! multi-target seeding orchestration (forge-ci/soldr#5027, #5765, #5830).

use std::collections::BTreeSet;
use std::fs;
use std::path::{Component, Path, PathBuf};
use std::time::Instant;

use kernal_api::hash::Sha256Hasher;
use kernal_api::log::tracing;
use soldr_core::cargo_args::CargoInvocation;

use super::cook_hydrate::resolve_configured_build_targets;
use super::cook_hydrate_profile::hydrate_profile_name;
use super::cook_sibling_seed::io_ops::is_completed_fingerprint_dir;
use super::cook_sibling_seed::types::{
    normalize_path, CargoHomeDir, DestTargetDir, ProfileDirName, SeedProfileLockGuard,
    SiblingTargetDir, WorktreeRoot,
};
use super::cook_sibling_seed::{
    discover_sibling_worktrees, is_real_dir, resolve_active_cargo_home, resolve_profile_dir,
    seed_under_lock, SiblingSeedOptions, SiblingSeedReport,
};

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
