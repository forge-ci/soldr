//! CLI entry logic for `soldr`. The binary shim at `crates/soldr-cli/src/main.rs`
//! calls [`run`]; `lib.rs` glob-re-exports this module at the crate root.
use clap::Parser;
use std::io::Write;

use crate::{
    archive_cmd, bootstrap, build_from_source_cmd, cache, cargo_front_door, cook, core, doctor,
    dylint_cook, env_cmd, exec_cmd, exit_guard, fuzzy_match, gc, install_shims, lint_cmd, logs_cmd,
    multicall, optimize, prepare_cmd, save_load, self_relocate, shim_dir, startup_profile,
    startup_trace, target_alias, toolchain, toolchain_doctor, toolchain_ensure, toolchain_link,
    version_trampoline, wrapper,
};

#[cfg(test)]
pub(crate) use crate::cli_args::ZccacheSourceArg;
pub(crate) use crate::cli_args::{
    is_cargo_builtin_verb, CacheSubcommand, Cli, Commands, DaemonBuildsSubcommand,
    DaemonSubcommand, DefenderExclusionsSubcommand, GcCargoArgs, GcListKind, GcSubcommand,
    GcSweepArgs, LogsSubcommand, ToolchainSubcommand, TrimProfileArg, CARGO_BUILTIN_VERBS,
    SOLDR_BUILTIN_VERBS,
};

use crate::core::{suppress_windows_console_window, SoldrError, SoldrPaths};
use crate::exit_guard::guarded_exit;
use crate::fetch::VersionSpec;

pub(crate) use crate::binaries::{
    current_soldr_binary, non_empty_env_path, parse_tool_spec, resolve_toolchain_binary,
    resolve_toolchain_binary_for_channel, rustup_binary,
};

// soldr#1368 — argv/cross-compile dispatch helpers extracted from this
// file to stay under the LOC guard. Re-exported at the crate root so
// existing bare-name call sites (and `main_tests.rs` via `use super::*`)
// keep resolving.
pub(crate) use crate::cli_dispatch::*;

pub(crate) const TEST_CARGO_BIN_ENV_VAR: &str = "SOLDR_TEST_CARGO_BIN";
pub(crate) const TEST_FREE_DISK_BYTES_ENV_VAR: &str = "SOLDR_TEST_FREE_DISK_BYTES";
pub(crate) const JSON_SCHEMA_VERSION: u32 = 1;
pub(crate) const LOW_DISK_WARNING_THRESHOLD_BYTES: u64 = 2 * 1024 * 1024 * 1024;
/// Opt-in escape hatch for advanced workflows that intentionally inject
/// soldr/zccache workspace-pinned state into `soldr cargo ...`.
pub(crate) const TRUST_INHERITED_SOLDR_ENV_VAR: &str = "SOLDR_TRUST_INHERITED_ENV";

/// Collect argv as UTF-8, reporting a non-UTF-8 argument instead of panicking.
///
/// `std::env::args()` panics mid-iteration on non-UTF-8 bytes (reachable on
/// Unix with raw path bytes). The CLI dispatch layer is `&str`-typed and
/// forwards argv to cargo, where lossy conversion would silently mangle paths
/// into a wrong build, so non-UTF-8 arguments are refused with their index and
/// raw bytes.
///
/// Environment variables need no equivalent check: soldr inherits them without
/// parsing, so non-UTF-8 env var names and values round-trip cleanly.
fn collect_utf8_args(
    args: impl Iterator<Item = std::ffi::OsString>,
) -> Result<Vec<String>, String> {
    let mut collected = Vec::new();
    for (index, arg) in args.enumerate() {
        match arg.into_string() {
            Ok(value) => collected.push(value),
            Err(raw) => {
                return Err(format!(
                    concat!(
                        "soldr: argument {index} is not valid UTF-8: {raw:?}
",
                        "soldr: arguments must be UTF-8; this one cannot be ",
                        "forwarded to cargo without corrupting it (soldr#2658).",
                    ),
                    index = index,
                    raw = raw,
                ));
            }
        }
    }
    Ok(collected)
}

/// True when this invocation is a direct Cargo compiler wrapper callback
/// (`soldr /path/to/rustc ...`), which bypasses clap and can execute on the
/// OS main thread without a 16 MiB stack thread (soldr#4519).
pub fn is_fast_wrapper_entry() -> bool {
    let mut args = std::env::args_os();
    let _argv0 = args.next();
    let Some(first) = args.next() else {
        return false;
    };
    let Some(first) = first.to_str() else {
        return false;
    };
    crate::wrapper_role::explicit_callback(first)
}

/// Zero-sized proof witness that the current process environment passed
/// banned-environment validation (`ADV-7-02`, forge-ci/soldr#5769, #5834).
///
/// Constructed once at the top of `soldr_cli::run()` before multicall shim
/// dispatch or `RUSTC_WRAPPER` callback routing so no entry point can bypass
/// `ZCCACHE_DISABLE` rejection.
#[derive(Debug, Clone, Copy)]
pub(crate) struct ValidatedProcessEnv(());

impl ValidatedProcessEnv {
    pub(crate) fn capture() -> Result<Self, SoldrError> {
        cargo_front_door::reject_banned_zccache_disable()?;
        Ok(Self(()))
    }
}

/// Full soldr CLI entry invoked by the `crates/soldr-cli/src/main.rs` shim.
pub fn run() -> std::process::ExitCode {
    let validated_env = match ValidatedProcessEnv::capture() {
        Ok(validated) => validated,
        Err(error) => {
            eprintln!("soldr: {error}");
            exit_guard::mark_spoke();
            return std::process::ExitCode::from(1);
        }
    };
    let raw_args = match collect_utf8_args(std::env::args_os()) {
        Ok(args) => args,
        Err(message) => {
            eprintln!("{message}");
            exit_guard::mark_spoke();
            return std::process::ExitCode::from(1);
        }
    };
    // soldr#1934: a trampoline shim cannot set argv[0], so it passes its own
    // path in the environment. Restoring it here — before anything reads argv
    // — is what makes the trampoline and hardlink shapes the same program.
    let raw_args = multicall::apply_shim_argv0_override(raw_args);
    // soldr#4810: opt-in platform trust roots, before any HTTP client exists.
    soldr_fetch::fetch::tls_roots::apply_platform_roots_env();

    let inherited_provenance = crate::replay_nextest::InheritedProvenance::capture();
    let compiler_callback = match crate::wrapper_role::capture(&raw_args) {
        Ok(callback) => callback,
        Err(error) => {
            eprintln!("soldr: {error}");
            exit_guard::mark_spoke();
            return std::process::ExitCode::from(1);
        }
    };
    // Re-entrancy guard (soldr#2547/#2566): judge inherited parentage and
    // stamp IN_SOLDR_PID before any dispatch, spawn, or runtime setup.
    if let Some(code) = crate::reentrancy_guard::enforce_and_mark(&raw_args, compiler_callback) {
        exit_guard::mark_spoke();
        guarded_exit(code);
    }
    // soldr#2571: from here on, every startup boundary is announced under
    // SOLDR_STARTUP_TRACE. A client that wedges before its command produces
    // output then names the last phase it completed instead of going silent.
    startup_trace::phase(startup_trace::phase::REENTRANCY_GUARD);

    if !multicall::toolchain_shim_should_defer_to_rustc_wrapper(&raw_args) {
        match multicall::maybe_dispatch_validated(&raw_args, &validated_env) {
            Some(multicall::MulticallDispatch::Exit(code)) => guarded_exit(code),
            Some(multicall::MulticallDispatch::SoldrArgs(args)) => {
                // soldr#3855: a shim-dispatched command (e.g. the `rustfmt`
                // shim cargo fmt launches) talks to the daemon too. Without
                // the broker connector it dialed the private daemon endpoint
                // and always saw NotRunning, even with a live daemon.
                let _ = crate::broker_control_transport::install();
                guarded_exit(run_with_args_sync_first(
                    "soldr",
                    &args,
                    &inherited_provenance,
                    &validated_env,
                ));
            }
            None => {}
        }
    }
    startup_trace::phase(startup_trace::phase::MULTICALL_DISPATCH);

    // Client-work discovery is pure: preserve the entry guard, then avoid
    // image staging, global version probes, broker setup and the async runtime.
    // An explicit version pin still takes the ordinary trampoline route.
    if raw_args.get(1).is_some_and(|arg| arg == "lint")
        && raw_args.get(2).is_some_and(|arg| arg == "plan")
        && soldr_as_env_pin().is_none()
    {
        let code = crate::lint_attest::print_plan(&raw_args[3..]).unwrap_or_else(report_and_exit);
        exit_guard::mark_spoke();
        guarded_exit(code);
    }
    guarded_exit(run_main(
        raw_args,
        &inherited_provenance,
        compiler_callback,
        &validated_env,
    ));
}

fn run_main(
    raw_args: Vec<String>,
    inherited_provenance: &crate::replay_nextest::InheritedProvenance,
    compiler_callback: bool,
    validated_env: &ValidatedProcessEnv,
) -> i32 {
    // RUSTC_WRAPPER mode: cargo passes `soldr /path/to/rustc <args...>`
    // Must be checked before clap parsing.
    if should_self_relocate_for_invocation(&raw_args) {
        match self_relocate::maybe_reexec_from_runtime(&raw_args) {
            // soldr#2024: a relocated soldr ran with our stdio and said
            // whatever there was to say; we only relay its code.
            Ok(Some(code)) => {
                exit_guard::mark_spoke();
                guarded_exit(code)
            }
            Ok(None) => {}
            Err(error) => guarded_exit(report_and_exit(error)),
        }
    }
    startup_trace::phase(startup_trace::phase::SELF_RELOCATE);

    // Route client control through the broker; standalone daemons never install this hook.
    let _ = crate::broker_control_transport::install();
    startup_trace::phase(startup_trace::phase::BROKER_CONTROL_TRANSPORT);
    if compiler_callback {
        // soldr#2545: a Soldr-owned wrapper lineage must arrive with the
        // effective-wrapper mirror still matching RUSTC_WRAPPER. Drift here
        // means something rewired the wrapper identity mid-build; failing
        // before broker/daemon contact beats silently recompiling the world.
        if let Err(error) =
            crate::wrapper_identity::assert_inherited_wrapper_coherent("wrapper re-entry")
        {
            eprintln!("soldr: {error}");
            exit_guard::mark_spoke();
            guarded_exit(1);
        }
        // Per-phase startup timing for #440. `WrapperProfile::new()` is a
        // cheap branch + one `var_os` syscall when SOLDR_PROFILE_STARTUP
        // is unset, so the dominant production path pays effectively
        // nothing. When set, the profile captures `Instant::now()` at
        // each boundary down to the exec call.
        let mut profile = startup_profile::WrapperProfile::new();
        profile.mark("args_collected");
        // Deliberately NOT calling `global_upgrade::maybe_delegate` here
        // (#1847). That policy decides which soldr owns a *user-facing*
        // invocation; a wrapper invocation is an internal callback Cargo
        // makes once per compile unit, so the question is both wrong and
        // ruinously expensive to ask here:
        //
        // * Wrong — delegating mid-build would swap the compiler wrapper,
        //   and therefore the daemon/cache peer, partway through a build.
        //   The top-level soldr that launched Cargo already applied the
        //   policy for this build.
        // * Expensive — `probe_version` spawns the global soldr binary and
        //   blocks on `--version`. Measured at 52-61 ms here, which showed
        //   up as `pin_check_done` consuming 99.5% of every wrapper
        //   invocation (37-48 ms of a 37-48 ms total). Multiplied by every
        //   compile unit, that is ~20 s on a 500-unit build.
        //
        // The `--as` version pin below is a different question and still
        // applies: an explicitly pinned soldr version must stay in force
        // for the wrapper too, or the build would mix versions.
        if let Some(version) = soldr_as_env_pin() {
            if should_trampoline(&version) {
                return block_on_exit_code(version_trampoline::run(&version, &raw_args[1..]));
            }
        }
        profile.mark("pin_check_done");
        return wrapper::run_rustc_wrapper_validated(&raw_args, profile, validated_env)
            .unwrap_or_else(report_and_exit);
    }

    // `--as <version>` trampoline. Peeled off before clap so the fetched
    // older soldr parses its own argv on its own terms.
    let (pinned_version, trampoline_args) = match extract_as_pin(&raw_args[1..]) {
        Ok(result) => result,
        Err(e) => {
            eprintln!("soldr: {e}");
            guarded_exit(1);
        }
    };
    let pinned_version = pinned_version.or_else(soldr_as_env_pin);

    // UI fixture rendering must never probe another soldr or start a broker.
    // Keep explicit version pins authoritative, then dispatch on the main thread.
    let mut unpinned_ui = vec![raw_args[0].clone()];
    unpinned_ui.extend(trampoline_args.iter().cloned());
    if crate::ui_cmd::is_invocation(&unpinned_ui) {
        if let Some(version) = pinned_version.as_ref().filter(|v| should_trampoline(v)) {
            return block_on_exit_code(version_trampoline::run(version, &trampoline_args));
        }
        return block_on_exit_code(run_with_args_validated(
            &raw_args[0],
            &trampoline_args,
            inherited_provenance,
            validated_env,
        ));
    }

    // Hand off to a newer global soldr BEFORE touching the broker. The broker
    // is a stable singleton that is never replaced automatically (soldr#2549),
    // so an older soldr that spawned it and then delegated would pin every
    // later build on the machine to its older image. That is how a
    // `pip install .` with a stale `soldr==0.9.6` build backend left a 0.9.6
    // broker behind a 0.9.22 install. The newer soldr's front door spawns it.
    // An `--as` pin never delegates, so it keeps spawning from this image.
    // Archive replay must use the exact target-native driver supplied by CI,
    // without probing or delegating to an unrelated global installation.
    let is_archive_replay = if trampoline_args.iter().any(|arg| arg == "replay-nextest") {
        let mut unpinned_args = vec![raw_args[0].clone()];
        unpinned_args.extend(trampoline_args.iter().cloned());
        crate::replay_nextest::is_invocation(&unpinned_args)
    } else {
        false
    };
    if is_archive_replay && pinned_version.is_some() {
        eprintln!(
            "soldr replay-nextest: version overrides are not permitted for target-native replay"
        );
        return 1;
    }
    if pinned_version.is_none() && !is_archive_replay {
        if let Some(global) = crate::global_upgrade::find_delegation_candidate(&raw_args) {
            if let Some(code) = block_on_optional_exit_code(
                crate::global_upgrade::probe_and_delegate(&global, &raw_args),
            ) {
                return code;
            }
        }
        startup_trace::phase(startup_trace::phase::GLOBAL_UPGRADE);
    }

    if !is_archive_replay {
        crate::broker_spawn::maybe_spawn_broker_front_door(&raw_args);
        // soldr#3193: the notice follows the broker spawn.
        crate::broker_inventory::maybe_toast(&raw_args);
    }
    startup_trace::phase(startup_trace::phase::BROKER_FRONT_DOOR);

    if let Some(version) = pinned_version {
        if should_trampoline(&version) {
            return block_on_exit_code(version_trampoline::run(&version, &trampoline_args));
        }
        // Short-circuit: requested version == current. Continue with args
        // that have `--as <ver>` stripped.
        return run_with_args_sync_first(
            &raw_args[0],
            &trampoline_args,
            inherited_provenance,
            validated_env,
        );
    }
    startup_trace::phase(startup_trace::phase::VERSION_PIN);

    run_with_args_sync_first(
        &raw_args[0],
        &raw_args[1..],
        inherited_provenance,
        validated_env,
    )
}

// Process-lifetime runtime: this drives the whole CLI command (soldr#3836).
#[cfg_attr(
    dylint_lib = "soldr_dylints",
    expect(ban_raw_sync_primitive, reason = "reviewed soldr_dylints exception")
)]
fn block_on_exit_code<F>(future: F) -> i32
where
    F: std::future::Future<Output = Result<i32, SoldrError>>,
{
    match kernal_api::rt::tokio::runtime::Builder::new_multi_thread()
        .enable_all()
        .build()
    {
        Ok(runtime) => runtime.block_on(future).unwrap_or_else(report_and_exit),
        Err(err) => report_and_exit(SoldrError::Other(format!(
            "failed to start async runtime: {err}"
        ))),
    }
}

#[cfg_attr(
    dylint_lib = "soldr_dylints",
    expect(ban_raw_sync_primitive, reason = "reviewed soldr_dylints exception")
)]
fn block_on_optional_exit_code<F>(future: F) -> Option<i32>
where
    F: std::future::Future<Output = Option<i32>>,
{
    match kernal_api::rt::tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
    {
        Ok(runtime) => runtime.block_on(future),
        Err(_) => None,
    }
}

fn soldr_as_env_pin() -> Option<String> {
    crate::core::EnvKey::SoldrAs
        .var()
        .ok()
        .map(|v| v.trim().to_string())
        .filter(|v| !v.is_empty())
}

/// Parse CLI arguments before starting Tokio so pure-sync verbs (`save`,
/// `load`, `status`, `clean`, `purge`, `version`, `config`, `logs`, `broker`,
/// `verdict`) execute directly without spawning idle `tokio-rt-worker`
/// threads (`soldr#4769`).
fn run_with_args_sync_first(
    prog: &str,
    args: &[String],
    inherited_provenance: &crate::replay_nextest::InheritedProvenance,
    _validated_env: &ValidatedProcessEnv,
) -> i32 {
    let mut argv: Vec<String> = Vec::with_capacity(args.len() + 1);
    argv.push(prog.to_string());
    argv.extend(args.iter().cloned());
    // Use parse_from (not try_parse_from) so clap handles --help / --version /
    // usage errors with its built-in exit(0) / exit(2), matching the original
    // invocation path's UX exactly.
    let cli = Cli::parse_from(argv);
    startup_trace::phase(startup_trace::phase::CLAP_PARSE);

    let flags = resolve_dispatch_flags(&cli);
    cli.export_global_env();

    match try_dispatch_pure_sync_command(cli.command, flags) {
        Ok(None) => {
            startup_trace::phase(startup_trace::phase::COMMAND_DISPATCH);
            0
        }
        Err(err) => report_and_exit(err),
        Ok(Some(command)) => {
            block_on_exit_code(run_parsed_async(command, flags, inherited_provenance))
        }
    }
}

async fn run_with_args(
    prog: &str,
    args: &[String],
    inherited_provenance: &crate::replay_nextest::InheritedProvenance,
) -> Result<i32, SoldrError> {
    let validated_env = ValidatedProcessEnv::capture()?;
    run_with_args_validated(prog, args, inherited_provenance, &validated_env).await
}

async fn run_with_args_validated(
    prog: &str,
    args: &[String],
    inherited_provenance: &crate::replay_nextest::InheritedProvenance,
    _validated_env: &ValidatedProcessEnv,
) -> Result<i32, SoldrError> {
    let mut argv: Vec<String> = Vec::with_capacity(args.len() + 1);
    argv.push(prog.to_string());
    argv.extend(args.iter().cloned());
    let cli = Cli::parse_from(argv);
    let flags = resolve_dispatch_flags(&cli);
    cli.export_global_env();
    match try_dispatch_pure_sync_command(cli.command, flags)? {
        None => Ok(0),
        Some(command) => run_parsed_async(command, flags, inherited_provenance).await,
    }
}

async fn run_parsed_async(
    command: Commands,
    flags: DispatchFlags,
    inherited_provenance: &crate::replay_nextest::InheritedProvenance,
) -> Result<i32, SoldrError> {
    // Reached only once `block_on_exit_code` has built the multi-thread runtime
    // and is driving this future.
    startup_trace::phase(startup_trace::phase::TOKIO_RUNTIME);
    let outcome = Box::pin(run_cli_parsed(command, flags, inherited_provenance))
        .await
        .map(|_| 0);
    // soldr#2785: attribute the command body. Everything above this line is
    // startup; without a mark here the trace's last entry is `clap_parse` for
    // every invocation, so a slow command reads as slow argument parsing.
    //
    // A command that never returns -- an `exec` onto a fetched tool, or a
    // genuine wedge -- leaves no line, which is the same "entered but never
    // finished" signal the rest of this trace relies on.
    startup_trace::phase(startup_trace::phase::COMMAND_DISPATCH);
    outcome
}

async fn run_dylint_command(
    args: Vec<String>,
    policy: crate::front_door_policy::FrontDoorPolicy,
) -> Result<i32, SoldrError> {
    if args.first().map(String::as_str) == Some("store") {
        return crate::dylint_library_store::run(&args[1..]);
    }
    if args.first().map(String::as_str) == Some("prepare") {
        return crate::dylint_prepare::run(&args[1..]).await;
    }
    if args.first().map(String::as_str) == Some("cook") {
        return dylint_cook::run(&args[1..], policy.cache_enabled()).await;
    }
    let mut forwarded = Vec::with_capacity(args.len() + 1);
    forwarded.push("dylint".to_string());
    forwarded.extend(args);
    cargo_front_door::run_cargo_front_door(&forwarded, policy).await
}

include!("soldr_main_build.rs");
include!("soldr_main_dispatch.rs");
include!("soldr_main_commands.rs");
include!("soldr_main_external.rs");
include!("soldr_main_helpers.rs");
