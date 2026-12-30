//! `soldr cargo ...` front door, profile-debug-default detection, linker
//! injection, low-disk warning, and the cargo arg-parsing helpers shared
//! with `rust_plan`. Extracted from `main.rs` as part of issue #339.
//!
//! Split into sub-modules under `cargo_front_door/`:
//! - [`subcommand`] — argv-level cargo subcommand sniffing, cacheability
//!   classification, and target-flag detection.
//! - [`inputs`] — hashing inputs shared with `rust_plan` (profile,
//!   target, feature, env-var, manifest, and config hashes).
//! - [`profile_debug`] — `[profile.<P>].debug` default detection and
//!   the `CARGO_PROFILE_<P>_DEBUG=false` injection / one-shot warning.
//! - [`target`] — target-triple resolution and `SOLDR_LINKER` injection.
//! - [`disk`] — low-disk warning, free-space probing, PATH/arg helpers.
//!
//! This file owns the cross-cutting `run_cargo_front_door` entry, the
//! `--no-gc-target*` flag stripping, the cargo output-capture wrappers,
//! the known-subcommand fetch hook, and the build-session bookkeeping.

use crate::core::{suppress_windows_console_window, SoldrError, SoldrPaths};
use crate::fetch::VersionSpec;
use crate::trampoline::{
    refresh_sidecar_after_cargo, strip_no_trampoline_flag, try_run_trampoline, FellThroughPlan,
    TrampolineDecision,
};
use crate::zccache::{cache_lifecycle_from_env, command_lifetime_shutdown_timeout, CacheLifecycle};
#[cfg(test)]
use crate::zccache::{SOLDR_CACHE_LIFECYCLE_ENV_VAR, SOLDR_CACHE_SHUTDOWN_TIMEOUT_SECS_ENV_VAR};
use crate::{gc, resolve_toolchain_binary_for_channel};
use std::collections::BTreeMap;
use std::ffi::OsString;
use std::io::{Read, Seek, SeekFrom, Write};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

mod build_session;
pub(crate) mod cache_annotations; // soldr#3924 — where those annotations go
mod cache_plan;
pub(crate) mod cache_states; // soldr#2302 — HIT/MISS annotations + stats
pub(crate) mod cache_stats_file; // soldr#2302 — session-keyed stats reader
pub(crate) mod canonical;
pub(crate) mod canonical_runtime;
mod clang_cl_shim;
mod cmake_need;
mod codegen_units;
mod component_install;
mod config_args;
pub(crate) mod cook_hydrate;
pub(crate) mod cook_hydrate_profile;
pub mod cook_sibling_seed;
mod cook_sibling_seed_auto;
pub(crate) use cook_sibling_seed_auto::{cli_manifest_path, resolve_workspace_root_from_manifest};
mod cook_sibling_seed_build_dir;
mod cook_sibling_seed_stage;
mod darwin_embed;
/// soldr#2546 — opt-in build process tracing (`soldr --debug`).
pub(crate) mod debug_trace;
mod disk;
mod dylint_execution;
use dylint_execution::DylintExecution;
mod fast_fmt;
mod fingerprint_noise;
mod fresh_units; // soldr#5211
mod host_tooling;
mod inputs;
mod install_notice;
mod job_budget;
mod line_endings;
pub(crate) mod line_relay; // soldr#3929
mod lockfile_proof;
mod log_summary;
mod nested_cargo;
/// soldr#2924 — direct nested-Cargo self-lock guard.
mod nested_cargo_guard;
mod nextest_admission;
mod nextest_wrapper_prebuild;
pub(crate) mod no_cache_detach;
mod orphan_rmeta;
/// `--porcelain` / `SOLDR_PORCELAIN` machine-readable front-door mode.
pub(crate) mod porcelain;
/// Failure/error identities and ANSI stripping for the porcelain digest.
mod porcelain_errors;
/// Failing-test digest for the porcelain summary (soldr#3961).
mod porcelain_failures;
/// `soldr lint` porcelain report and log (soldr#3958).
pub(crate) mod porcelain_lint;
mod porcelain_warnings;
mod profile_debug;
pub(crate) mod provision;
mod run_prepare_checks;
mod strip_diagnostics;
mod subcommand;
mod target;
/// soldr#1802 — elapsed-seconds prefixes on relayed child output.
pub(crate) mod timestamp_tee;
mod zig_shim;
mod zthreads_fallback;

pub(crate) use cache_plan::CargoCachePlan;
pub(crate) use config_args::extract_config_args;
use config_args::insert_cargo_global_args;
use nested_cargo_guard::NestedCargoGuard;

const CARGO_WAIT_TIMEOUT_ENV_VAR: &str = "SOLDR_CARGO_WAIT_TIMEOUT_SECS";
const CARGO_WAIT_HEARTBEAT_SECS: u64 = 60;
const KILLED_CARGO_REAP_TIMEOUT_SECS: u64 = 5;
/// How long a Cargo child gets to act on a forwarded SIGTERM/SIGINT before
/// its tree is killed. 100ms raced the child's own handler on loaded hosts
/// (a shell defers traps until its foreground command returns), so the
/// handler was killed mid-write; cooperative children exit well within this.
const FORWARDED_SIGNAL_GRACE: std::time::Duration = std::time::Duration::from_secs(2);
const CAPTURE_PIPE_EOF_GRACE: Duration = Duration::from_secs(2);
const COMPILE_JOURNAL_TAIL_WAIT: Duration = Duration::from_secs(2);
const COMPILE_JOURNAL_TAIL_POLL: Duration = Duration::from_millis(25);
const BUILD_HISTORY_RETRY_ATTEMPTS: usize = 20;
const BUILD_HISTORY_RETRY_POLL: Duration = Duration::from_millis(25);
// -- Re-exports for cross-module callers --
// External modules (`gc`, `rust_plan`, `main`)
// reach into `crate::cargo_front_door::*` using the names that existed
// on the flat file. Re-export them from the sub-modules so the public
// API is byte-for-byte identical after the split.
pub(crate) use disk::{
    available_space, existing_filesystem_probe_path, existing_filesystem_probe_path_normalized,
};
#[cfg(test)]
pub(crate) use disk::{low_disk_warning_for_free_bytes, low_disk_warning_for_path};
pub(crate) use inputs::cargo_target_triple;
#[cfg(test)]
pub(crate) use inputs::{build_env_inputs, stable_hash_json};
#[cfg(test)]
pub(crate) use subcommand::cargo_args_specify_target;
pub(crate) use subcommand::{
    cargo_args_are_cacheable, cargo_args_may_compile_unmediated,
    cargo_args_should_apply_rustfmt_shim, cargo_args_use_reserved_no_cache,
    classify_subcommand_kind, first_cargo_subcommand, first_cargo_subcommand_index,
    CargoSubcommandKind,
};

/// 64-bit build session id: high 32 bits = unix-ms truncated, low 32
/// bits = pid-XOR-nanos so two concurrent builds in the same ms never
/// collide. Cheap and good enough for in-process correlation.
pub(crate) fn generate_build_session_id() -> u64 {
    let nanos = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_nanos())
        .unwrap_or(0);
    let high = ((nanos / 1_000_000) as u64) & 0xFFFF_FFFF;
    let low = ((nanos as u64) ^ (std::process::id() as u64)) & 0xFFFF_FFFF;
    (high << 32) | low
}

struct CargoAbortLogRequest<'a> {
    paths: &'a SoldrPaths,
    session_id: u64,
    repo_root: &'a Path,
    started_at_ms: i64,
    ended_at_ms: i64,
    args: &'a [String],
    timeout: bool,
    cargo_wait_timeout: Option<Duration>,
    cleanup: CargoAbortCleanupReport,
    message: &'a str,
    auto_retry_planned: bool,
}

type CargoRunResult = Result<
    (
        std::process::ExitStatus,
        Option<String>,
        Option<Vec<String>>,
        Option<porcelain::PorcelainLogArtifact>,
    ),
    SoldrError,
>;

include!("history_and_timeout.rs");
include!("journal_archive.rs");
include!("environment_and_cleanup.rs");
include!("run.rs");
include!("run_prepare.rs");
include!("run_finish.rs");
include!("output_capture.rs");
include!("subcommand_bootstrap.rs");
#[cfg(test)]
fn resolve_dylint_binary<S>(
    crate_name: &str,
    fetched: Result<crate::fetch::FetchResult, SoldrError>,
    _source_build: S,
) -> Result<std::path::PathBuf, SoldrError>
where
    S: FnOnce() -> Result<std::path::PathBuf, SoldrError>,
{
    match fetched {
        Ok(result) => {
            if result.cached {
                eprintln!("soldr: using cached {} v{}", crate_name, result.version);
            } else {
                eprintln!("soldr: downloaded {} v{}", crate_name, result.version);
            }
            Ok(result.binary_path)
        }
        Err(error) => {
            let version = crate::fetch::known_tools::lookup_by_crate(crate_name)
                .and_then(|spec| spec.pinned_version)
                .unwrap_or("unknown");
            Err(dylint_unavailable_error(crate_name, version, &error))
        }
    }
}

/// Resolve transitive runtime dependencies for `cargo-<sub>` and append
/// their bin directories to `extra_bin_dirs` (PATH-prepended on the
/// child cargo) and any required env overrides to `extra_env`.
///
/// Registered bootstraps:
///   - `cargo dylint`, and any other subcommand whose project config
///     declares a bare `dylint-link` → ensure the managed `dylint-link` on
///     PATH (soldr#3571; the config-declared case also fires for plain
///     cargo verbs via `ensure_known_subcommand_tool`).
///   - `cargo zigbuild` → ensure `zig` is on PATH (PR #841).
///   - explicit legacy `cargo zigbuild --target *-apple-darwin` → ensure
///     Apple SDK on disk + set `SDKROOT` env (issue #854).
///   - `cargo xwin build --target *-pc-windows-msvc` → ensure `clang`
///     shim on PATH that forces `--driver-mode=cl` (PR #849).
///   - `cargo nextest archive --target {darwin,windows-msvc}` → reuse the
///     blessed SDK + clang/lld prep from `soldr build` (soldr#1432/#1524).
async fn append_subcommand_transitive_bin_dirs(
    sub: &str,
    args: &[String],
    paths: &SoldrPaths,
    search_path: Option<&std::ffi::OsStr>,
    extra_bin_dirs: &mut Vec<std::path::PathBuf>,
    extra_env: &mut Vec<(String, String)>,
    extra_cargo_args: &mut Vec<String>,
) -> Result<(), SoldrError> {
    // soldr#3571: `cargo dylint` always needs the managed `dylint-link`; any
    // OTHER subcommand needs it when the project's own cargo config drives
    // rustc with a bare `dylint-link` (a configured lint crate's standalone
    // compiler pass). The detection lives behind one helper so the two
    // entry points — this transitive bootstrap and the plain-cargo-verb
    // early return in `ensure_known_subcommand_tool`, which never reaches
    // this function — cannot drift apart.
    ensure_dylint_link_bin_dir(sub, args, paths, search_path, extra_bin_dirs).await?;
    if sub == "zigbuild" {
        let zig_dir = crate::fetch::ensure_zig(paths).await?;
        extra_bin_dirs.push(zig_dir.clone());
        // Explicit legacy `soldr cargo zigbuild --target *-apple-darwin`
        // needs the Apple SDK on disk + `SDKROOT` exported so cargo-zigbuild's
        // mach-O linker can resolve `-framework IOKit` / etc.
        // Without this, every Rust dep with an Apple-framework
        // dependency (ring, sysinfo, dirs, …) fails to link.
        if let Some(triple) = subcommand::cargo_args_target(args) {
            append_zigbuild_env_overrides(paths, triple, extra_env)?;
            if crate::core::TargetTriple::from_triple(triple)
                .is_ok_and(crate::core::TargetTriple::is_darwin)
            {
                let sdk_dir = crate::fetch::ensure_apple_sdk(paths, Some(triple)).await?;
                // Don't clobber a caller-set SDKROOT — escape hatch
                // for users with their own Xcode SDK or a custom one.
                if crate::core::EnvKey::Sdkroot.get_os().is_none() {
                    extra_env.push((
                        "SDKROOT".to_string(),
                        sdk_dir.to_string_lossy().into_owned(),
                    ));
                }
                if crate::core::EnvKey::PkgConfigSysrootDir.get_os().is_none() {
                    extra_env.push((
                        "PKG_CONFIG_SYSROOT_DIR".to_string(),
                        sdk_dir.to_string_lossy().into_owned(),
                    ));
                }
            }
        }
    }
    if let Some(triple) = nextest_archive_zig_target(args) {
        let zig_dir = crate::fetch::ensure_zig(paths).await?;
        extra_bin_dirs.push(zig_dir);
        append_zigbuild_env_overrides(paths, triple, extra_env)?;
    }
    // `soldr cargo xwin build --target *-pc-windows-msvc` needs a
    // `clang` shim that forces `--driver-mode=cl`. ring's build.rs
    // hard-codes `c.compiler("clang")` for the aarch64 target which
    // overrides cc-rs's env-driven compiler choice (so just setting
    // CC_<triple>=clang-cl doesn't help). Putting our shim on PATH
    // wins ring's `clang` PATH lookup. See `clang_cl_shim` for the
    // full rationale.
    //
    // In addition, the same lane needs a real LLVM toolchain on PATH
    // — clang-cl / lld-link / llvm-lib — for cargo-xwin's link step
    // to succeed on a stock Linux runner without apt-installed LLVM.
    // soldr fetches the toolchain from `zackees/clang-tool-chain-bins`
    // and prepends its `bin/` to PATH alongside the clang shim. Env
    // overrides for CC_<triple> / CXX_<triple> / AR_<triple> / LD_<triple>
    // are set to absolute paths inside the fetched bin dir so cc-rs
    // and rustc find the right driver even if PATH ordering shifts.
    // On hosts not in the managed LLVM matrix (macOS), we log and fall
    // back to system clang/lld-link/llvm-lib on PATH.
    if sub == "xwin" {
        if let Some(triple) = subcommand::cargo_args_target(args) {
            if crate::core::TargetTriple::from_triple(triple)
                .is_ok_and(crate::core::TargetTriple::is_windows_msvc)
            {
                match crate::fetch::ensure_llvm_toolchain(paths).await {
                    Ok(llvm_bin_dir) => {
                        let ext = std::env::consts::EXE_SUFFIX;
                        let clang = llvm_bin_dir.join(format!("clang{ext}"));
                        let clang_cl = llvm_bin_dir.join(format!("clang-cl{ext}"));
                        let llvm_lib = llvm_bin_dir.join(format!("llvm-lib{ext}"));
                        let lld_link = llvm_bin_dir.join(format!("lld-link{ext}"));
                        let shim_dir =
                            clang_cl_shim::ensure_clang_cl_shim_for_real_clang(paths, &clang)?;
                        extra_bin_dirs.push(shim_dir);
                        let suffix = triple.replace('-', "_");
                        // Don't clobber caller-set values — escape hatch
                        // for users who pinned their own LLVM build.
                        // Note: `compute_subcommand_env_overrides` sets
                        // bare names (`clang-cl` / `llvm-lib`) for the
                        // same triple; the absolute paths we set here
                        // win because they're pushed into `extra_env`
                        // and applied AFTER the env loop checks
                        // `var_os().is_none()` (transitive env applies
                        // unconditionally — see the apply loop below).
                        // To avoid that double-set racing, gate on
                        // `var_os` here too: the bare-name fallback
                        // still hits PATH which now contains the
                        // LLVM bin dir.
                        for (key, val) in [
                            (crate::core::EnvFamily::Cc.with_segment(&suffix), &clang_cl),
                            (crate::core::EnvFamily::Cxx.with_segment(&suffix), &clang_cl),
                            (crate::core::EnvFamily::Ar.with_segment(&suffix), &llvm_lib),
                            (crate::core::EnvFamily::Ld.with_segment(&suffix), &lld_link),
                        ] {
                            if key.get_os().is_none() {
                                extra_env.push((
                                    key.name().to_owned(),
                                    val.to_string_lossy().into_owned(),
                                ));
                            }
                        }
                        extra_bin_dirs.push(llvm_bin_dir);
                    }
                    Err(SoldrError::UnsupportedPlatform(msg)) => {
                        let shim_dir = clang_cl_shim::ensure_clang_cl_shim(paths)?;
                        extra_bin_dirs.push(shim_dir);
                        eprintln!(
                            "soldr: skipping managed LLVM bootstrap: {msg}; \
                             falling back to system clang/lld-link/llvm-lib on PATH"
                        );
                    }
                    Err(err) => return Err(err),
                }

                // zlib-ng's ARM optimizations are unbuildable under
                // clang-cl — chain a toolchain-file wrapper that turns
                // them off for the aarch64 lane. See
                // `ensure_zlib_ng_arm_cmake_wrapper` for the full
                // root-cause writeup (cross-run 28574600982 fix).
                if let Some((key, value)) = ensure_zlib_ng_arm_cmake_wrapper(paths, triple)? {
                    if key.get_os().is_none() {
                        extra_env.push((key.name().to_owned(), value));
                    }
                }
            }
        }
    }
    if let Some(triple) = nextest_archive_blessed_target(args) {
        let prep = crate::blessed_build::prepare(paths, triple, &[]).await?;
        if crate::core::TargetTriple::from_triple(triple)
            .is_ok_and(crate::core::TargetTriple::is_windows_msvc)
            && prep.xwin_cache_dir.is_none()
        {
            return Err(SoldrError::Other(format!(
                "cargo nextest archive for {triple} requires the managed xwin-cache; \
                 the blessed toolchain could not materialize it"
            )));
        }
        append_blessed_prep_to_subcommand_bootstrap(
            prep,
            extra_bin_dirs,
            extra_env,
            extra_cargo_args,
        );
    }
    Ok(())
}

fn nextest_archive_blessed_target(args: &[String]) -> Option<&str> {
    let sub_idx = first_cargo_subcommand_index(args)?;
    if args[sub_idx] != "nextest" {
        return None;
    }
    if first_nextest_verb(args, sub_idx) != Some("archive") {
        return None;
    }
    let triple = subcommand::cargo_args_target(args)?;
    crate::core::TargetTriple::from_triple(triple)
        .is_ok_and(|t| t.is_darwin() || t.is_windows_msvc())
        .then_some(triple)
}

fn nextest_archive_zig_target(args: &[String]) -> Option<&str> {
    let sub_idx = first_cargo_subcommand_index(args)?;
    if args[sub_idx] != "nextest" || first_nextest_verb(args, sub_idx) != Some("archive") {
        return None;
    }
    subcommand::cargo_args_target(args).filter(|triple| is_zig_linux_cross_target(triple))
}

fn is_zig_linux_cross_target(triple: &str) -> bool {
    crate::core::TargetTriple::parse_ignoring_glibc_floor(triple).is_ok_and(|t| {
        t.is_linux_musl() || t == crate::core::TargetTriple::AARCH64_UNKNOWN_LINUX_GNU
    })
}

fn zig_cross_target(args: &[String]) -> Option<&str> {
    if let Some(target) = nextest_archive_zig_target(args) {
        return Some(target);
    }
    let sub_idx = first_cargo_subcommand_index(args)?;
    (args[sub_idx] == "zigbuild")
        .then(|| subcommand::cargo_args_target(args))
        .flatten()
        .filter(|target| is_zig_linux_cross_target(target))
}

fn emit_zig_cross_linker_preflight(
    command: &std::process::Command,
    args: &[String],
) -> Result<(), SoldrError> {
    let Some(target) = zig_cross_target(args) else {
        return Ok(());
    };
    let base_target = crate::core::TargetTriple::parse_ignoring_glibc_floor(target)
        .map(crate::core::TargetTriple::as_str)
        .unwrap_or(target);
    let key = crate::core::EnvFamily::CargoTargetLinker
        .try_with_segment(&base_target.replace('-', "_").to_ascii_uppercase())
        .ok_or_else(|| SoldrError::Other(format!("invalid linker target {target:?}")))?;
    let linker = command
        .get_envs()
        .find_map(|(name, value)| (key.matches(name)).then_some(value))
        .flatten()
        .map(std::ffi::OsStr::to_os_string)
        .or_else(|| key.get_os());
    validate_zig_cross_linker(target, linker.as_deref())?;
    let key = key.name();
    eprintln!(
        "soldr: cross-link preflight requested_target={target} effective_target={base_target} artifact_target={base_target} linker={} env={key} status=ok",
        linker.as_deref().unwrap_or_default().to_string_lossy()
    );
    Ok(())
}

fn validate_zig_cross_linker(
    target: &str,
    linker: Option<&std::ffi::OsStr>,
) -> Result<(), SoldrError> {
    let linker = linker.ok_or_else(|| {
        SoldrError::Other(format!(
            "cross-link preflight failed for {target}: target linker is unset"
        ))
    })?;
    let path = std::path::Path::new(linker);
    if path.components().count() == 1 {
        let name = linker.to_string_lossy().to_ascii_lowercase();
        let name = name.strip_suffix(".exe").unwrap_or(&name);
        let host_fallback = matches!(name, "cc" | "gcc" | "clang" | "ld")
            || name
                .strip_prefix("clang-")
                .is_some_and(|version| version.chars().all(|ch| ch.is_ascii_digit()));
        if host_fallback {
            return Err(SoldrError::Other(format!(
                "cross-link preflight failed for {target}: `{}` is a bare host linker; configure the target-scoped Zig/cross linker before compiling target objects",
                linker.to_string_lossy()
            )));
        }
    }
    Ok(())
}

use soldr_core::cargo_args::first_nextest_verb_index;

fn first_nextest_verb(args: &[String], nextest_idx: usize) -> Option<&str> {
    first_nextest_verb_index(args, nextest_idx)
        .and_then(|index| args.get(index))
        .map(String::as_str)
}

fn append_blessed_prep_to_subcommand_bootstrap(
    prep: crate::blessed_build::BlessedPrep,
    extra_bin_dirs: &mut Vec<std::path::PathBuf>,
    extra_env: &mut Vec<(String, String)>,
    extra_cargo_args: &mut Vec<String>,
) {
    extra_bin_dirs.extend(prep.path_prefix());
    extra_env.extend(prep.env);
    extra_cargo_args.extend(prep.cargo_args);
}

/// Write the cmake toolchain-file WRAPPER that disables zlib-ng's ARM
/// optimizations for `aarch64-pc-windows-msvc` cross-compiles, and
/// return the `(env var, path)` pair to export on the child cargo.
/// Returns `Ok(None)` for every other triple.
///
/// ## Why (run 28574600982, windows-arm lane)
///
/// libz-ng-sys builds vendored zlib-ng via cmake. Under clang-cl
/// (`_MSC_VER` defined, but none of MSVC's compiler intrinsics exist),
/// zlib-ng's ARM feature detection is self-INCONSISTENT:
///
/// * `HAVE_ARMV8_INTRIN` probes `__crc32w` from `<intrin.h>` — an
///   MSVC-only declaration clang-cl doesn't ship → probe fails. But
///   the GNU-asm probe `HAVE_ARMV8_INLINE_ASM` passes, so cmake
///   enables `ARM_CRC32` anyway — and `acle_intrins.h`'s `_MSC_VER`
///   code path then requires exactly the missing `__crc32b/h/w/d`
///   intrinsics: `crc32_armv8.c` fails with "call to undeclared
///   function '__crc32b'".
/// * The NEON path includes MSVC's `arm64_neon.h`, whose
///   `vld1q_*_x4` macros expand to `neon_ld1m4_*` compiler magic that
///   clang-cl neither declares nor lowers. The `NEON_HAS_LD4` probe
///   dies at link ("undefined symbol: neon_ld1m4_q32"), and the
///   fallback inline functions zlib-ng then compiles collide with the
///   still-defined macros ("type specifier missing" in
///   `adler32_neon.c` via `neon_intrins.h`).
///
/// Turning `WITH_NEON` / `WITH_ARMV8` / `WITH_ARMV6` off makes
/// zlib-ng build its portable C fallbacks — the only combination
/// clang-cl can actually compile until upstream zlib-ng grows real
/// clang-cl ARM64 support.
///
/// ## How the wrapper reaches cmake
///
/// cargo-xwin exports `CMAKE_TOOLCHAIN_FILE_<underscore-triple>` on
/// the child cargo. The `cmake` crate (used by libz-ng-sys's
/// build.rs) checks the DASH-triple form of that variable FIRST
/// (`getenv_target_os` in cmake-rs), so soldr exports
/// `CMAKE_TOOLCHAIN_FILE_aarch64-pc-windows-msvc` pointing at this
/// wrapper. The wrapper chain-includes cargo-xwin's real clang-cl
/// toolchain file via `$ENV{...}` (still present in the build-script
/// environment) so compiler/linker setup is byte-identical, then
/// force-caches the three `WITH_*` toggles.
fn ensure_zlib_ng_arm_cmake_wrapper(
    paths: &SoldrPaths,
    triple: &str,
) -> Result<Option<(crate::core::TargetEnvKey, String)>, SoldrError> {
    if crate::core::TargetTriple::from_triple(triple).ok()
        != Some(crate::core::TargetTriple::AARCH64_PC_WINDOWS_MSVC)
    {
        return Ok(None);
    }
    let dir = paths.root.join("cmake").join(triple);
    std::fs::create_dir_all(&dir).map_err(|e| {
        SoldrError::Other(format!("create cmake wrapper dir {}: {e}", dir.display()))
    })?;
    let wrapper = dir.join("clang-cl-arm-toolchain.cmake");
    let underscore = triple.replace('-', "_");
    let content = format!(
        r#"# Written by soldr (cross-run 28574600982 fix) — do not edit; regenerated each run.
# Chain-include cargo-xwin's generated clang-cl toolchain file (it
# exports the underscore-form env var on the child cargo) so the
# compiler/linker setup is unchanged.
if(DEFINED ENV{{CMAKE_TOOLCHAIN_FILE_{underscore}}})
    include("$ENV{{CMAKE_TOOLCHAIN_FILE_{underscore}}}")
endif()

# zlib-ng's ARM optimizations require MSVC-only compiler intrinsics
# (__crc32*, neon_ld1m4_*) that clang-cl does not implement; its cmake
# feature detection half-enables them anyway and the build dies in
# crc32_armv8.c / adler32_neon.c. Force the portable C fallbacks.
set(WITH_NEON OFF CACHE BOOL "soldr: MSVC-intrinsic-only under clang-cl" FORCE)
set(WITH_ARMV8 OFF CACHE BOOL "soldr: MSVC-intrinsic-only under clang-cl" FORCE)
set(WITH_ARMV6 OFF CACHE BOOL "soldr: MSVC-intrinsic-only under clang-cl" FORCE)
"#
    );
    std::fs::write(&wrapper, content).map_err(|e| {
        SoldrError::Other(format!("write cmake wrapper {}: {e}", wrapper.display()))
    })?;
    Ok(Some((
        crate::core::EnvFamily::CmakeToolchainFile.target(triple),
        wrapper.to_string_lossy().into_owned(),
    )))
}

fn append_zigbuild_env_overrides(
    paths: &SoldrPaths,
    triple: &str,
    extra_env: &mut Vec<(String, String)>,
) -> Result<(), SoldrError> {
    let wrappers = match zig_shim::ensure_zig_wrappers(paths, triple) {
        Ok(wrappers) => wrappers,
        Err(SoldrError::UnsupportedPlatform(_)) => return Ok(()),
        Err(err) => return Err(err),
    };
    // Cargo and cc-rs key their env vars on the base Rust target triple
    // without cargo-zigbuild's optional `.major.minor` glibc floor suffix.
    let base_triple = crate::core::TargetTriple::parse_ignoring_glibc_floor(triple)
        .map(crate::core::TargetTriple::as_str)
        .unwrap_or(triple);
    let suffix = base_triple.replace('-', "_");
    let upper = suffix.to_uppercase();
    for (key, val) in [
        (
            crate::core::EnvFamily::Cc.with_segment(&suffix),
            wrappers.cc.as_path(),
        ),
        (
            crate::core::EnvFamily::Cxx.with_segment(&suffix),
            wrappers.cxx.as_path(),
        ),
        (
            crate::core::EnvFamily::Ar.with_segment(&suffix),
            wrappers.ar.as_path(),
        ),
        (
            crate::core::EnvFamily::Ranlib.with_segment(&suffix),
            wrappers.ranlib.as_path(),
        ),
        (
            crate::core::EnvFamily::CargoTargetLinker.with_segment(&upper),
            wrappers.cc.as_path(),
        ),
    ] {
        if key.get_os().is_none() {
            extra_env.push((key.name().to_owned(), val.to_string_lossy().into_owned()));
        }
    }
    Ok(())
}

/// Compute environment-variable overrides for the child cargo invocation
/// based on the subcommand and its `--target` argument.
///
/// The only rule today: `cargo xwin build --target <triple>` for any
/// `<triple>` ending in `-pc-windows-msvc` injects
///
///   CC_<triple-underscored>  = clang-cl
///   CXX_<triple-underscored> = clang-cl
///   AR_<triple-underscored>  = llvm-lib
///
/// Why: cc-rs (used by ring, blake3, and other C-FFI crates) detects
/// `target=*-pc-windows-msvc` and formats include flags MSVC-style
/// (`/imsvc <path>`). But cc-rs's default driver for that triple,
/// when `cl.exe` isn't on PATH (typical on Linux cross-compile hosts),
/// is the GNU-flavoured `clang` driver — which interprets `/imsvc`
/// as a literal filename. The result is the build.rs error
///   `clang: error: no such file or directory: '/imsvc'`
/// observed when cross-compiling soldr to windows-arm64 via cargo-xwin
/// on a linux runner.
///
/// The fix is to tell cc-rs to use `clang-cl` (clang's MSVC-compatible
/// driver) explicitly. cc-rs reads `CC_<triple-underscored>` ahead of
/// its default heuristic; setting it routes ring's assembly compilation
/// to the right driver and the build succeeds.
///
/// The caller's existing `CC_*` / `CXX_*` / `AR_*` env vars take
/// precedence (the apply loop checks `std::env::var_os` first); this
/// hook only fills in the gaps.
fn compute_subcommand_env_overrides(args: &[String]) -> Vec<(String, String)> {
    let Some(sub) = first_cargo_subcommand(args) else {
        return Vec::new();
    };
    if sub != "xwin" {
        return Vec::new();
    }
    // Verify the inner verb is `build` / `test` / etc. (anything cc-rs
    // would invoke a build script for). cargo-xwin's other verbs
    // (`download`, `pre-download`) don't compile anything.
    let mut after_sub = args.iter().skip_while(|a| a.as_str() != sub);
    after_sub.next(); // consume the matched `xwin`
    let needs_cc = matches!(
        after_sub.clone().next().map(String::as_str),
        Some("build" | "test" | "check" | "run" | "bench" | "doc" | "clippy" | "rustc"),
    );
    if !needs_cc {
        return Vec::new();
    }
    let Some(triple) = subcommand::cargo_args_target(args) else {
        return Vec::new();
    };
    if !crate::core::TargetTriple::from_triple(triple)
        .is_ok_and(crate::core::TargetTriple::is_windows_msvc)
    {
        return Vec::new();
    }
    let suffix = triple.replace('-', "_");
    vec![
        (format!("CC_{suffix}"), "clang-cl".to_string()),
        (format!("CXX_{suffix}"), "clang-cl".to_string()),
        (format!("AR_{suffix}"), "llvm-lib".to_string()),
    ]
}

#[cfg(test)]
mod backtrace_policy_tests;
#[cfg(test)]
mod cargo_abort_log_tests;
#[cfg(test)]
mod dylint_driver_tests;
#[cfg(test)]
#[path = "dylint_library_cache_route_tests.rs"]
mod dylint_library_cache_route_tests;
#[cfg(test)]
mod dylint_link_ensure_tests;
#[cfg(test)]
mod dylint_link_validation_tests;
#[cfg(test)]
mod dylint_rustup_home_child_tests;
#[cfg(test)]
mod linker_project_config_tests;
#[cfg(test)]
mod output_capture_tests;
#[cfg(test)]
mod porcelain_tests;
#[cfg(test)]
mod run_prepare_tests;
#[cfg(test)]
mod scrub_pool_tests;
#[cfg(test)]
mod signal_tests;
#[cfg(test)]
mod tests;
#[cfg(test)]
mod timeout_tests;
#[cfg(test)]
mod zigbuild_glibc_floor_tests;
