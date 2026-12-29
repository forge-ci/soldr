//! Cargo-front-door pre-flight: probe the daemon's `cook_index_v2`
//! for a match and hydrate the workspace `target/` tree on hit
//! (issue #578, meta #579).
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
use crate::cache_lib::cook_archive::{
    self, compute_recipe_hash_proxy, cook_cache_dir, detect_packed_cargo_home,
    hydrate_via_unpacked_reflink, quarantine_artifact, sha_abbrev, unpacked_dir_for_sha,
    verify_sha256,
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
///
/// Restore is `sha256` verify + zstd decode + tar write. zstd decoding speed
/// is independent of the compression level, so the level-19 pack that took
/// minutes says nothing about it: a 742 MB cook archive (4.4 GB tree) verified
/// and extracted in 5.3 s on a developer host, about 140 MB/s of compressed
/// input, and the CI stable-tree archive is 187 MiB. The floor sits roughly
/// nine times under that measurement so that a slow runner disk still cannot
/// make the estimate optimistic. The measured `performance miss` line after a
/// restore remains the honest check.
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

    // Only the restore is on the table: the pack that produced the archive
    // is sunk cost. The previous estimate charged that pack again and then
    // assumed a restore as slow as a level-19 compression, which declined
    // every hit whose compile the compile cache already served -- exactly
    // the CI shape this gate is meant to speed up (soldr#3117).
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

/// Run the pre-flight. Best-effort across the board — any error
/// (missing manifest, missing Cargo.lock, daemon down, parse failure,
/// SHA mismatch, extract failure) silently returns to the caller so
/// cargo runs normally.
pub async fn maybe_hydrate(args: &[String], paths: &SoldrPaths, rustc: &Path) {
    let _ = try_hydrate(args, paths, rustc).await;
}

/// Whether computing a cook lookup key can still pay off.
///
/// Deliberately conservative in both directions:
///
/// * An **explicitly empty** index (`entries == 0`) is the one case we
///   skip on. Nothing can match, so the key work is pure waste.
/// * A status reply **without** cook stats means "unknown" — an older
///   daemon predating the field would otherwise lose hydration it used
///   to perform, so we fall through and behave exactly as before.
/// * A daemon that is **not running** skips too: [`client::cook_lookup`]
///   talks to the same socket and cannot succeed either, so the key work
///   would be discarded a few hundred milliseconds later regardless. This
///   does not suppress hydration that would otherwise have happened; it
///   only stops paying for a lookup that is already guaranteed to fail.
/// * Any **other** failure (a status reply that timed out, a protocol
///   error) is "unknown" and falls through to the lookup. A daemon whose
///   control plane is still warming up after launch answers a 2 s status
///   probe late but the lookup fine; reading that timeout as "no daemon"
///   silently disabled hydration for every `soldr cook` that had just
///   brought its own daemon up (soldr#3117).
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

/// Fast local pre-check: if `<cook_cache_dir>` does not exist or contains no
/// `*.tar.zst` cook archives, skip hydration without issuing a daemon IPC
/// `status` round-trip (soldr#5765 / MAT-08).
fn cook_cache_dir_has_archives(cook_dir: &Path) -> bool {
    let Ok(entries) = std::fs::read_dir(cook_dir) else {
        return false;
    };
    entries.flatten().any(|entry| {
        entry
            .file_name()
            .to_str()
            .is_some_and(|name| name.ends_with(".tar.zst"))
            && entry.file_type().is_ok_and(|ft| ft.is_file())
    })
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct HydrateScope {
    lookup_triple: String,
    extract_dir: PathBuf,
}

/// Build the ordered hydration scopes for a cargo invocation (MAT-01 & MAT-02):
/// - Plain host builds hydrate `(host_triple, target_root)`.
/// - Single or multi-`--target` builds hydrate the host profile
///   `(host_triple, target_root)` FIRST (for host proc-macros & build scripts),
///   then each unique requested `--target <triple>` into `target_root/<triple>`.
fn build_hydrate_plan(
    target_root: &Path,
    host_triple: Option<&str>,
    args: &[String],
    env_hydrate_target: Option<&str>,
) -> Vec<HydrateScope> {
    let mut explicit_targets: Vec<String> = Vec::new();
    for raw in super::subcommand::cargo_args_targets(args) {
        if !explicit_targets.iter().any(|existing| existing == raw) {
            explicit_targets.push(raw.to_owned());
        }
    }
    if explicit_targets.is_empty() {
        if let Some(env_target) = env_hydrate_target
            .map(str::trim)
            .filter(|value| !value.is_empty())
        {
            explicit_targets.push(env_target.to_owned());
        }
    }

    let mut plan = Vec::new();
    if let Some(host) = host_triple {
        plan.push(HydrateScope {
            lookup_triple: host.to_owned(),
            extract_dir: target_root.to_path_buf(),
        });
    }
    for triple in explicit_targets {
        plan.push(HydrateScope {
            extract_dir: target_root.join(&triple),
            lookup_triple: triple,
        });
    }
    plan
}

struct HydrateSharedContext<'a> {
    sock: &'a Path,
    cook_dir: &'a Path,
    recipe_hash: [u8; 32],
    cook_profile: &'a str,
    channel: &'a str,
    rustc_version: &'a str,
    origin: Option<&'a str>,
    lineage: &'a [String],
}

fn handle_sha_mismatch(artifact: &Path, sha256: &[u8; 32]) {
    let abbrev = sha_abbrev(sha256);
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
        ctx.recipe_hash,
        scope.lookup_triple.clone(),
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

    let artifact = PathBuf::from(&path);
    let unpacked_base = unpacked_dir_for_sha(ctx.cook_dir, &sha256);
    let target_dir = &scope.extract_dir;
    let (restore_outcome, restore_elapsed_ms) = timed_verified_extract(
        || {
            if unpacked_base.is_dir() {
                Ok(true)
            } else {
                verify_sha256(&artifact, &sha256)
            }
        },
        || {
            std::fs::create_dir_all(target_dir).ok()?;
            let (base_dir, report) =
                hydrate_via_unpacked_reflink(&artifact, ctx.cook_dir, &sha256, target_dir).ok()?;
            warn_if_cargo_home_mismatch(&base_dir);
            Some(report)
        },
    );
    let report = match restore_outcome {
        TimedRestoreOutcome::Restored(report) => report,
        TimedRestoreOutcome::ShaMismatch => {
            handle_sha_mismatch(&artifact, &sha256);
            return false;
        }
        TimedRestoreOutcome::Failed => return false,
    };

    let _ = client::cook_touch(ctx.sock, sha256);
    emit_hydrate_line(HydrateLog {
        sha256: &sha256,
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

async fn try_hydrate(args: &[String], paths: &SoldrPaths, rustc: &Path) -> Option<()> {
    let manifest_path = crate::trampoline::find_nearest_manifest()?;
    let manifest_dir = manifest_path.parent()?.to_path_buf();

    // Cargo.lock must exist — without it the recipe hash is undefined.
    if !manifest_dir.join("Cargo.lock").is_file() {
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
    if !auto_hydrate_enabled(&manifest_dir, &config.cook) {
        return None;
    }

    // Fast-skip without daemon IPC when no local cook archives exist (MAT-08).
    let cook_dir = cook_cache_dir(paths);
    if !cook_cache_dir_has_archives(&cook_dir) {
        return None;
    }

    let profile = hydrate_profile(args);
    let profile_dir = profile.target_dir_name();
    let cwd = std::env::current_dir().unwrap_or_else(|_| manifest_dir.clone());
    let target_root = resolve_target_root_in(&cwd, &manifest_dir, args);
    let host_triple = TargetTriple::detect_in_dir(&manifest_dir)
        .ok()
        .map(|t| t.to_string());
    let env_hydrate_target = crate::core::EnvKey::SoldrCookHydrateTarget.var().ok();
    let pending_scopes: Vec<HydrateScope> = build_hydrate_plan(
        &target_root,
        host_triple.as_deref(),
        args,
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

    let recipe_hash = compute_recipe_hash_proxy(&manifest_dir)?;
    let channel: String = read_rust_toolchain_manifest(&manifest_dir)
        .ok()
        .and_then(|m| m.channel)
        .and_then(|raw| ToolchainChannel::parse(&raw).ok())
        .map(|ch| ch.to_string())
        .unwrap_or_default();
    let rustc_version = rustc_version_for_hydrate(rustc)?;
    let rustc_version_str = rustc_version.into_inner();
    let (origin, lineage) =
        kernal_api::rt::tokio::join!(origin_url(&manifest_dir), branch_lineage(&manifest_dir));
    let ctx = HydrateSharedContext {
        sock: &sock,
        cook_dir: &cook_dir,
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

/// cargo profile NAME (the same string cargo passes through to
/// `[profile.<NAME>]`). Maps to a directory name via
/// [`CargoProfile::target_dir_name`].
pub(super) fn resolve_profile_name(args: &[String]) -> String {
    ParsedCargoInvocation::parse(args)
        .effective_profile()
        .unwrap_or(CargoProfile::Dev)
        .as_str()
        .to_string()
}

/// Map a cargo profile name to its target/ directory name. cargo writes
/// `dev` and `test` to `target/debug/`, and `release` and `bench` to
/// `target/release/`; a custom profile uses its own name.
pub(crate) fn profile_dir_name(profile: &str) -> &str {
    match CargoProfile::parse(profile) {
        Some(CargoProfile::Dev | CargoProfile::Test) => CargoProfile::Dev.target_dir_name(),
        Some(CargoProfile::Release | CargoProfile::Bench) => {
            CargoProfile::Release.target_dir_name()
        }
        Some(CargoProfile::Custom(_)) | None => profile,
    }
}

/// The cook-index key for a cargo profile. Profiles that share a target
/// directory share a cooked tree, so `test` finds a `dev` archive and `bench`
/// finds a `release` one (soldr#4108).
pub(crate) fn cook_index_profile_name(profile: &str) -> &str {
    match CargoProfile::parse(profile) {
        Some(CargoProfile::Dev | CargoProfile::Test) => CargoProfile::Dev.cook_index_name(),
        Some(CargoProfile::Release | CargoProfile::Bench) => {
            CargoProfile::Release.cook_index_name()
        }
        Some(CargoProfile::Custom(_)) | None => profile,
    }
}

/// Resolve the extraction root for a hydrated cook archive.
///
/// Packed archives record entries with the profile directory as the leading
/// component (`release/`, `debug/`, ...). Without `--target`, bare `target/`
/// is the extraction root; with `--target X`, `soldr cook` packs from
/// `target/X/<profile>` (`resolve_cook_target_dir` in `cook.rs`), so the
/// extraction root must be `target/X` (soldr#3043). Keyed off the literal
/// `--target` in argv (with [`SOLDR_COOK_HYDRATE_TARGET_ENV`] as the fallback
/// via [`explicit_target_scope`] for `soldr cook`'s `cargo chef prepare`),
/// not [`resolve_target_triple`].
///
/// Known key/scope asymmetry: [`resolve_target_triple`] (used for index
/// lookup) falls back to the host triple when `--target` is absent, so a
/// plain `cargo build` can match an archive cooked with `--target <host>`
/// and extract it into bare `target/` (where cargo reads for an unscoped
/// host build). Closing that mismatch requires an index/archive-schema change.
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

/// The triple this invocation's artifacts are scoped under, or `None` for an
/// unscoped (host, no `--target`) build whose artifacts land directly in the
/// target root. argv wins; [`SOLDR_COOK_HYDRATE_TARGET_ENV`] is the fallback
/// for `soldr cook`'s own `cargo chef prepare` (soldr#3043).
/// Whether `soldr cook` has already cooked `target_dir` in place.
///
/// `target_dir` is the archive's extraction root (`target/<triple>/`); the
/// cook writes its marker one level down, in the profile directory it cooked
/// (`resolve_cook_target_dir` in cook.rs), so the check is scoped to the
/// profile this build resolves to.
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

/// `rustc -V` for the cook-index key. A failure is not silent: the hydrate
/// lookup degrades to a miss, but only after saying why (soldr#3381).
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
