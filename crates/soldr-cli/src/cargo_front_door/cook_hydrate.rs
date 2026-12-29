//! Cargo-front-door pre-flight: probe the daemon's `cook_index_v2`
//! for a match and hydrate the workspace `target/` tree on hit
//! (issue #578, meta #579, #5830).
//!
//! Auto-hydrate is **ON by default**. Three opt-out mechanisms, in
//! precedence order (highest wins):
//!
//! 1. `SOLDR_COOK_AUTO_HYDRATE=0|1` (env var)
//! 2. `[soldr.cook] auto_hydrate = false` in `rust-toolchain.toml`
//! 3. `[cook] auto_hydrate = false` in `~/.soldr/config.toml`
//!
//! Hot-path budget: a CookLookup miss with the daemon up must cost
//! < 100 ms. A daemon-down path is silent. Pre-flight failure NEVER
//! blocks the cargo invocation — every branch falls through cleanly.

use super::cook_hydrate_profile::hydrate_profile_name;
use super::cook_sibling_seed_build_dir::{cli_manifest_path, resolve_workspace_root_from_manifest};
use crate::cache_lib::cook_archive::{
    self, compute_recipe_hash_proxy, cook_cache_dir, detect_packed_cargo_home,
    hydrate_from_verified_base, quarantine_artifact, sha_abbrev, CookArchivePath, CookCacheDir,
    VerifiedUnpackedBase, VerifiedUnpackedOutcome, WritableTargetDir,
};
use crate::core::git::{branch_lineage, origin_url};
use crate::core::tool_output;
use crate::core::{
    read_rust_toolchain_manifest, CookConfig, RustcVersionLine, SoldrConfig, SoldrPaths,
    TargetTriple, ToolchainChannel,
};
use crate::daemon::client::{self, CookLookupOutcome};
use kernal_api::log::tracing;
use soldr_core::cargo_args::{CargoProfile, ParsedCargoInvocation};
use std::path::{Path, PathBuf};
use std::time::Instant;

/// Strong digest newtype for the workspace cook recipe hash (`ST-17`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct RecipeHash([u8; 32]);

impl RecipeHash {
    fn as_bytes(&self) -> [u8; 32] {
        self.0
    }
}

/// Strong digest newtype for a cook archive's SHA-256 (`ST-17`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct ArchiveSha256([u8; 32]);

impl ArchiveSha256 {
    fn as_bytes(&self) -> &[u8; 32] {
        &self.0
    }
}

/// Conservative decision for a cooked-artifact restore. Unknown historical
/// values always skip instead of gambling CI wall time on a nominal hit.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum CookRestoreDecision {
    Restore {
        estimated_transport_ms: u64,
    },
    Skip {
        estimated_transport_ms: Option<u64>,
        reason: &'static str,
    },
}

#[derive(Debug)]
enum TimedRestoreOutcome<T> {
    Restored(T),
    ShaMismatch,
    Failed,
}

/// Verify and extract under one wall timer. Verification reads the complete
/// archive, so excluding it would under-report the restore cost precisely for
/// the large artifacts this gate exists to police.
#[cfg(test)]
fn timed_verified_extract<T, E>(
    verify: impl FnOnce() -> Result<bool, E>,
    extract: impl FnOnce() -> Option<T>,
) -> (TimedRestoreOutcome<T>, u64) {
    let restore_started = Instant::now();
    let outcome = match verify() {
        Ok(true) => extract().map_or(TimedRestoreOutcome::Failed, TimedRestoreOutcome::Restored),
        Ok(false) => TimedRestoreOutcome::ShaMismatch,
        Err(_) => TimedRestoreOutcome::Failed,
    };
    let restore_elapsed_ms =
        u64::try_from(restore_started.elapsed().as_millis()).unwrap_or(u64::MAX);
    (outcome, restore_elapsed_ms)
}

/// Floor on archive restore bandwidth, in compressed bytes per millisecond
/// (16 MiB/s), used to estimate a restore before it runs (soldr#3117).
const COOK_RESTORE_FLOOR_BYTES_PER_MS: u64 = 16 * 1024 * 1024 / 1000;

fn decide_cook_restore(archive_bytes: u64, compile_duration_ms: u64) -> CookRestoreDecision {
    if archive_bytes == 0 {
        return CookRestoreDecision::Skip {
            estimated_transport_ms: None,
            reason: "archive has no recorded bytes",
        };
    }
    if compile_duration_ms == 0 {
        return CookRestoreDecision::Skip {
            estimated_transport_ms: None,
            reason: "no prior compile duration is recorded",
        };
    }

    let estimated_transport_ms = archive_bytes.div_ceil(COOK_RESTORE_FLOOR_BYTES_PER_MS);
    if estimated_transport_ms >= compile_duration_ms {
        CookRestoreDecision::Skip {
            estimated_transport_ms: Some(estimated_transport_ms),
            reason: "estimated transport is not cheaper than the avoided compile",
        }
    } else {
        CookRestoreDecision::Restore {
            estimated_transport_ms,
        }
    }
}

fn is_cook_performance_miss(restore_elapsed_ms: u64, compile_duration_ms: u64) -> bool {
    compile_duration_ms > 0 && restore_elapsed_ms >= compile_duration_ms
}

/// Run the pre-flight. Best-effort across the board.
pub async fn maybe_hydrate(args: &[String], paths: &SoldrPaths, rustc: &Path) {
    let _ = try_hydrate(args, paths, rustc).await;
}

fn cook_lookup_is_worthwhile(sock: &Path) -> bool {
    lookup_worthwhile_from_status(client::status(sock))
}

fn lookup_worthwhile_from_status(
    status: Result<crate::daemon::protocol::StatusInfo, client::ClientError>,
) -> bool {
    match status {
        Ok(info) => info.cook_stats.is_none_or(|stats| stats.entries > 0),
        Err(client::ClientError::NotRunning) => false,
        Err(_) => true,
    }
}

/// Fast local pre-check: returns `true` when `<cook_cache_dir>` contains either
/// any `*.tar.zst` archive (including symlinked archives) OR any valid
/// `unpacked/<sha>/` base directory (`MAT-08`, `ADV3-13`).
fn cook_cache_dir_has_archives(cook_dir: &Path) -> bool {
    let Ok(entries) = std::fs::read_dir(cook_dir) else {
        return false;
    };
    let has_tarball = entries.flatten().any(|entry| {
        entry
            .file_name()
            .to_str()
            .is_some_and(|name| name.ends_with(".tar.zst"))
            && std::fs::metadata(entry.path()).is_ok_and(|meta| meta.is_file())
    });
    if has_tarball {
        return true;
    }
    let unpacked_dir = cook_dir.join("unpacked");
    let Ok(unpacked_entries) = std::fs::read_dir(&unpacked_dir) else {
        return false;
    };
    unpacked_entries.flatten().any(|entry| {
        let name = entry.file_name();
        let name_str = name.to_string_lossy();
        !name_str.starts_with(".staging-")
            && !name_str.starts_with(".soldr-deleting-")
            && std::fs::symlink_metadata(entry.path())
                .is_ok_and(|meta| meta.file_type().is_dir() && !meta.file_type().is_symlink())
    })
}

/// Exhaustive target scope for hydration (`ADV3-12`, `ADV3-20`).
#[derive(Debug, Clone, PartialEq, Eq)]
enum HydrateTargetScope {
    /// Unscoped host build landing directly in `target_root/<profile>`.
    UnscopedHost(String),
    /// Explicit `--target <triple>` (or `CARGO_BUILD_TARGET` / `.cargo/config.toml`)
    /// landing in `target_root/<triple>/<profile>`.
    ExplicitTarget(String),
}

impl HydrateTargetScope {
    fn lookup_triple(&self) -> &str {
        match self {
            Self::UnscopedHost(t) | Self::ExplicitTarget(t) => t.as_str(),
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct HydrateScope {
    scope: HydrateTargetScope,
    lookup_triple: String,
    extract_dir: PathBuf,
}

impl HydrateScope {
    fn unscoped_host(host: String, target_root: &Path) -> Self {
        Self {
            lookup_triple: host.clone(),
            scope: HydrateTargetScope::UnscopedHost(host),
            extract_dir: target_root.to_path_buf(),
        }
    }

    fn explicit_target(triple: String, target_root: &Path) -> Self {
        Self {
            extract_dir: target_root.join(&triple),
            lookup_triple: triple.clone(),
            scope: HydrateTargetScope::ExplicitTarget(triple),
        }
    }
}

/// Resolve Cargo's effective `--target` list from (in precedence order):
/// 1. CLI `--target` flags (deduplicated, in order)
/// 2. `CARGO_BUILD_TARGET` environment variable
/// 3. `.cargo/config` / `.cargo/config.toml` `[build].target` (string or array)
///    walking up from `cwd`, then `$CARGO_HOME/config[.toml]` (`ADV3-12(3)`).
pub(super) fn resolve_configured_build_targets(
    cwd: &Path,
    args: &[String],
    env_build_target: Option<&str>,
    cargo_home: Option<&Path>,
) -> Vec<String> {
    let mut out = Vec::new();
    for raw in super::subcommand::cargo_args_targets(args) {
        let trimmed = raw.trim();
        if !trimmed.is_empty() && !out.iter().any(|existing| existing == trimmed) {
            out.push(trimmed.to_owned());
        }
    }
    if !out.is_empty() {
        return out;
    }
    if let Some(env_val) = env_build_target
        .map(str::trim)
        .filter(|value| !value.is_empty())
    {
        out.push(env_val.to_owned());
        return out;
    }
    if let Some(config_targets) = config_file_build_targets(cwd, cargo_home) {
        for raw in config_targets {
            let trimmed = raw.trim();
            if !trimmed.is_empty() && !out.iter().any(|existing| existing == trimmed) {
                out.push(trimmed.to_owned());
            }
        }
    }
    out
}

fn config_file_build_targets(cwd: &Path, cargo_home: Option<&Path>) -> Option<Vec<String>> {
    for dir in cwd.ancestors() {
        if let Some(targets) = dot_cargo_build_targets(&dir.join(".cargo")) {
            return Some(targets);
        }
    }
    let home = cargo_home?;
    dot_cargo_build_targets(home)
}

fn dot_cargo_build_targets(dir: &Path) -> Option<Vec<String>> {
    let file = ["config", "config.toml"]
        .into_iter()
        .map(|name| dir.join(name))
        .find(|path| path.is_file())?;
    let parsed: toml::Value = toml::from_str(&std::fs::read_to_string(file).ok()?).ok()?;
    let target_val = parsed.get("build")?.get("target")?;
    match target_val {
        toml::Value::String(s) => {
            let trimmed = s.trim();
            (!trimmed.is_empty()).then(|| vec![trimmed.to_owned()])
        }
        toml::Value::Array(items) => {
            let values: Vec<String> = items
                .iter()
                .filter_map(toml::Value::as_str)
                .map(str::trim)
                .filter(|s| !s.is_empty())
                .map(str::to_owned)
                .collect();
            (!values.is_empty()).then_some(values)
        }
        toml::Value::Integer(_)
        | toml::Value::Float(_)
        | toml::Value::Boolean(_)
        | toml::Value::Datetime(_)
        | toml::Value::Table(_) => None,
    }
}

/// Build the ordered hydration scopes for a cargo invocation (`MAT-01`, `MAT-02`,
/// `ADV3-12`):
/// - Plain host builds (no explicit target): hydrate `(UnscopedHost(host), target_root)`.
/// - Cross-target builds (`--target <cross>` where `<cross> != host`): hydrate
///   `(UnscopedHost(host), target_root)` FIRST (for host proc-macros & build
///   scripts), then each unique requested `<triple>` into `target_root/<triple>`.
/// - Explicit `--target <host>` (or `SOLDR_COOK_HYDRATE_TARGET=<host>`): do NOT
///   double-extract the same `<host>` archive into both `target_root` AND
///   `target_root/<host>` (`ADV3-12(1)`) — emit ONLY `ExplicitTarget(<host>)`
///   into `target_root/<host>` (plus any other explicit targets).
fn build_hydrate_plan_with_targets(
    target_root: &Path,
    host_triple: Option<&str>,
    configured_targets: Vec<String>,
    env_hydrate_target: Option<&str>,
) -> Vec<HydrateScope> {
    let mut explicit_targets = configured_targets;
    if explicit_targets.is_empty() {
        if let Some(env_target) = env_hydrate_target
            .map(str::trim)
            .filter(|value| !value.is_empty())
        {
            explicit_targets.push(env_target.to_owned());
        }
    }

    let explicit_includes_host =
        host_triple.is_some_and(|host| explicit_targets.iter().any(|t| t == host));

    let mut plan = Vec::new();
    if let Some(host) = host_triple {
        if !explicit_includes_host {
            plan.push(HydrateScope::unscoped_host(host.to_owned(), target_root));
        }
    }
    for triple in explicit_targets {
        plan.push(HydrateScope::explicit_target(triple, target_root));
    }
    plan
}

#[cfg(test)]
fn build_hydrate_plan(
    target_root: &Path,
    host_triple: Option<&str>,
    args: &[String],
    env_hydrate_target: Option<&str>,
) -> Vec<HydrateScope> {
    let explicit_targets = resolve_configured_build_targets(Path::new(""), args, None, None);
    build_hydrate_plan_with_targets(
        target_root,
        host_triple,
        explicit_targets,
        env_hydrate_target,
    )
}

struct HydrateSharedContext<'a> {
    sock: &'a Path,
    cook_dir: CookCacheDir,
    recipe_hash: RecipeHash,
    cook_profile: &'a str,
    channel: &'a str,
    rustc_version: &'a str,
    origin: Option<&'a str>,
    lineage: &'a [String],
}

fn handle_sha_mismatch(artifact: &Path, sha256: ArchiveSha256) {
    let abbrev = sha_abbrev(sha256.as_bytes());
    if let Ok(quarantined) = quarantine_artifact(artifact) {
        eprintln!(
            "{} cook artifact sha256 mismatch — quarantined to {}",
            yellow_warning_prefix(),
            quarantined.display()
        );
    } else {
        eprintln!(
            "{} cook artifact sha256 mismatch for {abbrev} — quarantine failed",
            yellow_warning_prefix()
        );
    }
}

fn hydrate_single_scope(ctx: &HydrateSharedContext<'_>, scope: &HydrateScope) -> bool {
    let Ok(outcome) = client::cook_lookup_with_branch_lineage(
        ctx.sock,
        ctx.recipe_hash.as_bytes(),
        scope.scope.lookup_triple().to_owned(),
        ctx.cook_profile.to_string(),
        ctx.channel.to_string(),
        ctx.rustc_version.to_string(),
        ctx.origin.map(str::to_owned),
        ctx.lineage.to_vec(),
    ) else {
        return false;
    };

    let CookLookupOutcome::Hit {
        sha256,
        path,
        size_bytes,
        origin_url_normalized,
        matched_recipe_hash,
        exact_recipe_match,
        branch_name,
        compile_duration_ms,
        save_elapsed_ms: _,
    } = outcome
    else {
        return false;
    };
    let archive_sha = ArchiveSha256(sha256);

    let estimated_transport_ms = match decide_cook_restore(size_bytes, compile_duration_ms) {
        CookRestoreDecision::Restore {
            estimated_transport_ms,
        } => estimated_transport_ms,
        CookRestoreDecision::Skip {
            estimated_transport_ms,
            reason,
        } => {
            let estimate = estimated_transport_ms
                .map(|value| value.to_string())
                .unwrap_or_else(|| "unknown".to_string());
            eprintln!(
                "soldr cook: decision=skip  size_bytes={size_bytes}  estimated_transport_ms={estimate}  compile_elapsed_ms={compile_duration_ms}  reason={reason}"
            );
            return false;
        }
    };

    let artifact = CookArchivePath::new(&path);
    let target_dir = WritableTargetDir::new(&scope.extract_dir);
    // ADV3-04: acquire shared ArtifactUse lease on unpacked/<sha>/ BEFORE
    // skipping SHA-256 verification and hold VerifiedUnpackedBase across the
    // entire materialization so cook_gc cannot race deletion mid-hydrate!
    let restore_started = Instant::now();
    let restore_outcome = match VerifiedUnpackedBase::acquire_and_prepare(
        &artifact,
        &ctx.cook_dir,
        archive_sha.as_bytes(),
        true,
    ) {
        Ok(VerifiedUnpackedOutcome::Ready(verified_base)) => {
            match hydrate_from_verified_base(&verified_base, &target_dir) {
                Ok(report) => {
                    warn_if_cargo_home_mismatch(verified_base.dir());
                    TimedRestoreOutcome::Restored(report)
                }
                Err(_) => TimedRestoreOutcome::Failed,
            }
        }
        Ok(VerifiedUnpackedOutcome::ShaMismatch) => TimedRestoreOutcome::ShaMismatch,
        Err(_) => TimedRestoreOutcome::Failed,
    };
    let restore_elapsed_ms =
        u64::try_from(restore_started.elapsed().as_millis()).unwrap_or(u64::MAX);

    let report = match restore_outcome {
        TimedRestoreOutcome::Restored(report) => report,
        TimedRestoreOutcome::ShaMismatch => {
            handle_sha_mismatch(artifact.as_path(), archive_sha);
            return false;
        }
        TimedRestoreOutcome::Failed => return false,
    };

    let _ = client::cook_touch(ctx.sock, *archive_sha.as_bytes());
    emit_hydrate_line(HydrateLog {
        sha256: archive_sha.as_bytes(),
        size_bytes,
        origin_hint: origin_url_normalized.as_deref(),
        matched_recipe_hash: matched_recipe_hash.as_ref(),
        exact_recipe_match,
        branch_name: branch_name.as_deref(),
        restore_elapsed_ms,
        compile_duration_ms,
        estimated_transport_ms,
        report: &report,
    });
    if is_cook_performance_miss(restore_elapsed_ms, compile_duration_ms) {
        eprintln!(
            "soldr cook: performance miss  decision=restore  size_bytes={size_bytes}  elapsed_ms={restore_elapsed_ms}  compile_elapsed_ms={compile_duration_ms}"
        );
    }
    true
}

/// Resolve the workspace root directory containing `Cargo.lock` from either
/// `--manifest-path` or the nearest manifest, walking up to `[workspace]` when
/// invoked from a member subdirectory (`ADV3-12(2)`).
fn resolve_hydrate_workspace_dir(args: &[String]) -> Option<PathBuf> {
    let manifest_path =
        cli_manifest_path(args).or_else(crate::trampoline::find_nearest_manifest)?;
    Some(resolve_workspace_root_from_manifest(&manifest_path))
}

async fn try_hydrate(args: &[String], paths: &SoldrPaths, rustc: &Path) -> Option<()> {
    let workspace_dir = resolve_hydrate_workspace_dir(args)?;

    // Cargo.lock must exist at the workspace root — without it the recipe hash is undefined.
    if !workspace_dir.join("Cargo.lock").is_file() {
        return None;
    }

    // Auto-hydrate gating (env > rust-toolchain.toml > config.toml).
    let config = match SoldrConfig::load(&paths.config_file) {
        Ok(config) => config,
        Err(error) => {
            tracing::warn!(%error, "disabling cook auto-hydration because soldr config is invalid");
            return None;
        }
    };
    if !auto_hydrate_enabled(&workspace_dir, &config.cook) {
        return None;
    }

    // Fast-skip without daemon IPC when no local cook archives or unpacked bases exist.
    let cook_dir = cook_cache_dir(paths);
    if !cook_cache_dir_has_archives(&cook_dir) {
        return None;
    }

    let profile = hydrate_profile(args);
    let profile_dir = profile.target_dir_name();
    let cwd = std::env::current_dir().unwrap_or_else(|_| workspace_dir.clone());
    let target_root = resolve_target_root_in(&cwd, &workspace_dir, args);
    let host_triple = TargetTriple::detect_in_dir(&workspace_dir)
        .ok()
        .map(|t| t.to_string());
    let env_hydrate_target = crate::core::EnvKey::SoldrCookHydrateTarget.var().ok();
    let env_build_target = crate::core::EnvKey::CargoBuildTarget.var().ok();
    let cargo_home = current_cargo_home();
    let configured_targets = resolve_configured_build_targets(
        &cwd,
        args,
        env_build_target.as_deref(),
        cargo_home.as_deref(),
    );
    let pending_scopes: Vec<HydrateScope> = build_hydrate_plan_with_targets(
        &target_root,
        host_triple.as_deref(),
        configured_targets,
        env_hydrate_target.as_deref(),
    )
    .into_iter()
    .filter(|scope| !target_already_cooked(&scope.extract_dir, profile_dir))
    .collect();
    if pending_scopes.is_empty() {
        return None;
    }

    let sock = client::default_sock_path(paths);
    if !cook_lookup_is_worthwhile(&sock) {
        return None;
    }

    let recipe_hash = RecipeHash(compute_recipe_hash_proxy(&workspace_dir)?);
    let channel: String = read_rust_toolchain_manifest(&workspace_dir)
        .ok()
        .and_then(|m| m.channel)
        .and_then(|raw| ToolchainChannel::parse(&raw).ok())
        .map(|ch| ch.to_string())
        .unwrap_or_default();
    let rustc_version = rustc_version_for_hydrate(rustc)?;
    let rustc_version_str = rustc_version.into_inner();
    let (origin, lineage) =
        kernal_api::rt::tokio::join!(origin_url(&workspace_dir), branch_lineage(&workspace_dir));
    let ctx = HydrateSharedContext {
        sock: &sock,
        cook_dir: CookCacheDir::new(cook_dir),
        recipe_hash,
        cook_profile: profile.cook_index_name(),
        channel: &channel,
        rustc_version: &rustc_version_str,
        origin: origin.as_deref(),
        lineage: &lineage,
    };

    let mut hydrated_any = false;
    for scope in &pending_scopes {
        if hydrate_single_scope(&ctx, scope) {
            hydrated_any = true;
        }
    }
    hydrated_any.then_some(())
}

struct HydrateLog<'a> {
    sha256: &'a [u8; 32],
    size_bytes: u64,
    origin_hint: Option<&'a str>,
    matched_recipe_hash: Option<&'a [u8; 32]>,
    exact_recipe_match: bool,
    branch_name: Option<&'a str>,
    restore_elapsed_ms: u64,
    compile_duration_ms: u64,
    estimated_transport_ms: u64,
    report: &'a cook_archive::ExtractReport,
}

fn emit_hydrate_line(log: HydrateLog<'_>) {
    let HydrateLog {
        sha256,
        size_bytes,
        origin_hint,
        matched_recipe_hash,
        exact_recipe_match,
        branch_name,
        restore_elapsed_ms,
        compile_duration_ms,
        estimated_transport_ms,
        report,
    } = log;
    let mib = size_bytes as f64 / 1024.0 / 1024.0;
    let origin = origin_hint.unwrap_or("none");
    let match_kind = if exact_recipe_match {
        "exact"
    } else {
        "fallback"
    };
    let matched = matched_recipe_hash
        .map(sha_abbrev)
        .unwrap_or_else(|| "unknown".to_string());
    let branch = branch_name.unwrap_or("unknown");
    eprintln!(
        "{}  sha256={}  size_bytes={size_bytes}  size={mib:.1} MiB  elapsed_ms={restore_elapsed_ms}  estimated_transport_ms={estimated_transport_ms}  compile_elapsed_ms={compile_duration_ms}  decision=restore  origin-hint={origin}  match={match_kind} recipe={matched} branch={branch}  (files +{} ={})",
        green_hydrate_prefix(),
        sha_abbrev(sha256),
        report.files_written,
        report.files_skipped,
    );
}

fn green_hydrate_prefix() -> String {
    crate::color_choice::paint_stderr(
        "soldr cook: auto-hydrate activated",
        crate::color_choice::GREEN,
    )
}

fn yellow_warning_prefix() -> String {
    crate::color_choice::paint_stderr("soldr cook: warning:", crate::color_choice::YELLOW)
}

fn current_cargo_home() -> Option<PathBuf> {
    if let Some(env_val) = crate::core::toolchain_homes::ToolchainEnv::from_process()
        .cargo_home
        .filter(|v| !v.is_empty())
    {
        return Some(PathBuf::from(env_val));
    }
    let home = crate::core::EnvKey::Home
        .get_os()
        .or_else(|| crate::core::EnvKey::Userprofile.get_os())?;
    Some(PathBuf::from(home).join(concat!(".car", "go")))
}

fn warn_if_cargo_home_mismatch(unpacked_base: &Path) {
    let Some(packed) = detect_packed_cargo_home(unpacked_base) else {
        return;
    };
    let Some(current) = current_cargo_home() else {
        return;
    };
    let norm_packed = std::fs::canonicalize(&packed).unwrap_or(packed);
    let norm_current = std::fs::canonicalize(&current).unwrap_or(current);
    if norm_packed != norm_current {
        eprintln!(
            "{} cook archive built under CARGO_HOME={} but current CARGO_HOME={}; Cargo may rebuild dependencies (Dirty: the path to the source changed)",
            yellow_warning_prefix(),
            norm_packed.display(),
            norm_current.display(),
        );
    }
}

/// Resolve auto-hydrate setting with the documented precedence.
pub fn auto_hydrate_enabled(manifest_dir: &Path, global: &CookConfig) -> bool {
    if let Some(val) = crate::core::EnvKey::SoldrCookAutoHydrate.get_os() {
        let s = val.to_string_lossy();
        let trimmed = s.trim().to_ascii_lowercase();
        if !trimmed.is_empty() {
            return crate::core::flag_value(&trimmed);
        }
    }
    if let Ok(manifest) = read_rust_toolchain_manifest(manifest_dir) {
        if let Some(b) = manifest
            .soldr
            .and_then(|s| s.cook)
            .and_then(|c| c.auto_hydrate)
        {
            return b;
        }
    }
    global.auto_hydrate
}

#[cfg(test)]
fn resolve_target_triple(manifest_dir: &Path, args: &[String]) -> Option<String> {
    if let Some(value) = super::subcommand::cargo_args_target_value(args) {
        return Some(value);
    }
    TargetTriple::detect_in_dir(manifest_dir)
        .ok()
        .map(|t| t.to_string())
}

fn hydrate_profile(args: &[String]) -> CargoProfile {
    let raw = hydrate_profile_name(args);
    CargoProfile::parse(&raw).unwrap_or(CargoProfile::Dev)
}

pub(super) fn resolve_profile_name(args: &[String]) -> String {
    ParsedCargoInvocation::parse(args)
        .effective_profile()
        .unwrap_or(CargoProfile::Dev)
        .as_str()
        .to_string()
}

pub(crate) fn profile_dir_name(profile: &str) -> &str {
    match CargoProfile::parse(profile) {
        Some(CargoProfile::Dev | CargoProfile::Test) => CargoProfile::Dev.target_dir_name(),
        Some(CargoProfile::Release | CargoProfile::Bench) => {
            CargoProfile::Release.target_dir_name()
        }
        Some(CargoProfile::Custom(_)) | None => profile,
    }
}

pub(crate) fn cook_index_profile_name(profile: &str) -> &str {
    match CargoProfile::parse(profile) {
        Some(CargoProfile::Dev | CargoProfile::Test) => CargoProfile::Dev.cook_index_name(),
        Some(CargoProfile::Release | CargoProfile::Bench) => {
            CargoProfile::Release.cook_index_name()
        }
        Some(CargoProfile::Custom(_)) | None => profile,
    }
}

fn resolve_target_root_in(cwd: &Path, manifest_dir: &Path, args: &[String]) -> PathBuf {
    let inputs = crate::core::cargo_target_dir::CargoTargetDirInputs::from_process(cwd, args);
    crate::core::cargo_target_dir::resolve_cargo_target_dir(&inputs)
        .unwrap_or_else(|| manifest_dir.join("target"))
}

#[cfg(test)]
fn resolve_target_dir(manifest_dir: &Path, args: &[String]) -> PathBuf {
    let root = resolve_target_root_in(manifest_dir, manifest_dir, args);
    match explicit_target_scope(args) {
        Some(triple) => root.join(triple),
        None => root,
    }
}

fn target_already_cooked(target_dir: &Path, profile_dir: &str) -> bool {
    target_dir
        .join(profile_dir)
        .join(crate::cook::COOK_MARKER_FILE_NAME)
        .is_file()
}

#[cfg(test)]
fn explicit_target_scope(args: &[String]) -> Option<String> {
    if let Some(triple) = super::subcommand::cargo_args_target_value(args) {
        return Some(triple);
    }
    crate::core::EnvKey::SoldrCookHydrateTarget
        .var()
        .ok()
        .map(|value| value.trim().to_string())
        .filter(|value| !value.is_empty())
}

pub(crate) fn rustc_version_for_hydrate(rustc: &Path) -> Option<RustcVersionLine> {
    let mut stderr = std::io::stderr();
    rustc_version_for_hydrate_with(rustc, &mut stderr, tool_output::default_log_path())
}

pub(crate) fn rustc_version_for_hydrate_with(
    rustc: &Path,
    warn: &mut dyn std::io::Write,
    log_path: Option<PathBuf>,
) -> Option<RustcVersionLine> {
    let sinks = tool_output::ToolSinks {
        stderr: &mut *warn,
        log_path,
    };
    match tool_output::rustc_version_line_validated_with_sinks(rustc, sinks) {
        Ok(version) => Some(version),
        Err(error) => {
            let _ = writeln!(
                warn,
                "soldr: warning: cook hydrate skipped; could not resolve rustc version: {error}"
            );
            None
        }
    }
}

#[cfg(test)]
#[path = "cook_hydrate_tests.rs"]
mod tests;
