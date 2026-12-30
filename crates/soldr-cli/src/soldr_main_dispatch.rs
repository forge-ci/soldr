/// The global policy every subcommand handler may need, resolved once by
/// [`run_cli`].
type DispatchFlags = crate::front_door_policy::FrontDoorPolicy;

/// Exit with a handler's exit code, or propagate its error.
fn exit_with(result: Result<i32, SoldrError>) -> Result<(), SoldrError> {
    guarded_exit(result?)
}

/// Normal invocations always use the cache (#5675). Interpret the legacy
/// environment toggle only inside a test harness (`ADV-7-03`).
///
/// An unset OR empty/whitespace-only `SOLDR_CACHE_ENABLED=""` leaves caching
/// enabled (preventing accidental CI YAML `SOLDR_CACHE_ENABLED: ""` from
/// silently bypassing the cache). Explicit `0` / `false` / `off` (such as a
/// parent `soldr --no-cache` handoff, soldr#4447) stays disabled.
pub(crate) fn cache_enabled_for_dispatch(
    cli_no_cache: bool,
    env_value: Option<&std::ffi::OsStr>,
) -> bool {
    if !crate::cli_cache_policy::test_cache_opt_out_allowed() {
        return true;
    }
    if cli_no_cache {
        return false;
    }
    match env_value.and_then(std::ffi::OsStr::to_str) {
        None => true,
        Some(raw) if raw.trim().is_empty() => true,
        Some(_) => crate::cache_lib::cache_enabled_from_env_var(env_value),
    }
}

#[expect(
    clippy::wildcard_enum_match_arm,
    reason = "only lint/cargo commands set SOLDR_LINT_PRIORITY"
)]
fn resolve_dispatch_flags(cli: &Cli) -> DispatchFlags {
    // #4447: an explicit `SOLDR_CACHE_ENABLED=0` from a parent front door
    // (such as `soldr --no-cache cargo dylint` spawning nested `cargo` through
    // the Dylint shim dir) must also stay disabled instead of flipping back to 1.
    // ADV-7-03: an accidental empty `SOLDR_CACHE_ENABLED=""` stays enabled.
    let cache_enabled = cache_enabled_for_dispatch(
        cli.no_cache,
        crate::core::EnvKey::SoldrCacheEnabled.get_os().as_deref(),
    );
    let flags = DispatchFlags::from_flags(cache_enabled, cli.trust_inherited_soldr_env);
    let priority = match &cli.command {
        Commands::Lint { args }
            if matches!(args.first().map(String::as_str), Some("deps" | "ci")) =>
        {
            None
        }
        Commands::Lint { .. }
        | Commands::Dylint { .. }
        | Commands::Test { .. }
        | Commands::Rustfmt { .. }
        | Commands::ClippyDriver { .. } => Some(true),
        Commands::Cargo { args } => {
            cargo_admission_priority(cargo_front_door::first_cargo_subcommand(args))
        }
        Commands::External(args) => cargo_admission_priority(args.first().map(String::as_str)),
        _ => None,
    };
    if let Some(lint) = priority {
        crate::core::EnvKey::SoldrLintPriority.set_var(if lint && flags.cache_enabled() {
            "1"
        } else {
            "0"
        });
    }
    flags
}

fn cargo_admission_priority(verb: Option<&str>) -> Option<bool> {
    match verb {
        Some("clippy" | "dylint" | "fmt") => Some(true),
        Some("test" | "t" | "nextest") => Some(false),
        _ => None,
    }
}

/// Dispatch pure-synchronous CLI verbs before booting the Tokio runtime
/// (`soldr#4769`). Returns `Ok(Some(command))` when the command requires an
/// async runtime.
#[expect(clippy::wildcard_enum_match_arm, reason = "baseline, soldr#5136")]
fn try_dispatch_pure_sync_command(
    command: Commands,
    flags: DispatchFlags,
) -> Result<Option<Commands>, SoldrError> {
    cargo_front_door::reject_banned_zccache_disable()?;
    let handled = match command {
        Commands::Save(args) => guarded_exit(save_load::run_save(args)),
        Commands::Hydrate(args) => guarded_exit(save_load::run_load(args)),
        Commands::Status { json } => run_status_command(json, flags.cache_enabled()),
        Commands::Clean => cache::clear_zccache_cache(),
        Commands::Purge => cache::purge_soldr_cache(),
        Commands::Config { command } => crate::config_cmd::run_config_command(command),
        Commands::Logs { command } => run_logs_command(command),
        Commands::Dumps { command } => crate::cook_watchdog_dump::run_dumps_command(command),
        Commands::Version { json } => run_version_command(json),
        Commands::HostContract { file } => run_host_contract_command(file),
        Commands::SessionEnd { id, clear, json } => cache::run_session_end_command(id, clear, json),
        Commands::Broker { command } => crate::broker_cmd::run_broker_command(command),
        other => return Ok(Some(other)),
    };
    handled.map(|()| None)
}

async fn run_cli_parsed(
    command: Commands,
    flags: DispatchFlags,
    inherited_provenance: &crate::replay_nextest::InheritedProvenance,
) -> Result<(), SoldrError> {
    // Each family handles its own commands and hands any other back.
    let Some(command) = dispatch_build_command(command, flags, inherited_provenance).await?
    else {
        return Ok(());
    };
    let Some(command) = dispatch_toolchain_command(command, flags).await? else {
        return Ok(());
    };
    dispatch_state_command(command, flags).await
}

/// Build, compile and packaging commands. Returns any other command unhandled.
#[expect(clippy::wildcard_enum_match_arm, reason = "baseline, soldr#5136")]
async fn dispatch_build_command(
    command: Commands,
    flags: DispatchFlags,
    inherited_provenance: &crate::replay_nextest::InheritedProvenance,
) -> Result<Option<Commands>, SoldrError> {
    let command = crate::blaze_cmd::route_command(command);
    let handled = match command {
        Commands::Blaze { args, allow_ci } => exit_with(crate::blaze_cmd::run(&args, allow_ci)),
        Commands::Pair => exit_with(crate::pair_cmd::run().await.map(|()| 0)),
        Commands::Remote(args) => {
            exit_with(crate::remote_build::run(args).await.map_err(Into::into))
        }
        Commands::Proxy { command } => {
            exit_with(crate::proxy_cmd::run(command).await.map_err(Into::into))
        }
        Commands::Tailnet { command } => {
            exit_with(crate::tailnet_cmd::run(command).await.map(|()| 0))
        }
        Commands::Attestation { command } => {
            exit_with(crate::attestation_stats::run(command).await.map_err(Into::into))
        }
        Commands::Build { args } => run_blessed_build(args, flags).await,
        Commands::Cc(args) => exit_with(crate::cc_cmd::run(args, crate::cc_cmd::Language::C).await),
        Commands::Cxx(args) => {
            exit_with(crate::cc_cmd::run(args, crate::cc_cmd::Language::Cxx).await)
        }
        Commands::Clang(mut args) => {
            args.clang = true;
            exit_with(crate::cc_cmd::run(args, crate::cc_cmd::Language::C).await)
        }
        Commands::Clangxx(mut args) => {
            args.clang = true;
            exit_with(crate::cc_cmd::run(args, crate::cc_cmd::Language::Cxx).await)
        }
        Commands::Ld(args) => exit_with(crate::ld_cmd::run_ld(args).await),
        Commands::Link(args) => exit_with(crate::ld_cmd::run_link(args).await),
        Commands::Wheel(args) => run_wheel_command(&args, flags, inherited_provenance).await,
        Commands::Cargo { args } => run_cargo_command(args, flags).await,
        Commands::Dylint { args } => exit_with(Box::pin(run_dylint_command(args, flags)).await),
        Commands::Lint { args } => exit_with(lint_cmd::run_lint(&args, flags).await),
        Commands::Test { args } => exit_with(crate::ci_test::run(&args, flags).await),
        Commands::Cook { args } => exit_with(cook::run_cook(&args, flags.cache_enabled()).await),
        Commands::Exec { args } => exit_with(exec_cmd::run_exec(&args)),
        Commands::TestCapacityRunner { args } => {
            exit_with(crate::test_capacity_runner::run(&args, inherited_provenance))
        }
        Commands::ReplayNextest { runner, args } => exit_with(crate::replay_nextest::run(
            &runner,
            &args,
            inherited_provenance,
        )),
        Commands::Archive {
            target,
            stage_dir,
            input,
            extract_dir,
            output,
            zstd_level,
        } => archive_cmd::run(target, output, stage_dir, input, extract_dir, zstd_level),
        Commands::Prepare {
            target,
            github_env,
            save,
            restore,
        } => run_prepare_command(&target, github_env, save, restore).await,
        Commands::BuildFromSource {
            tool,
            target,
            version,
        } => build_from_source_cmd::run(&tool, target, version),
        Commands::Install(args) => crate::install::run(args).await,
        Commands::Env {
            action,
            target,
            shell_export,
            json,
            plan_only,
        } => exit_with(env_cmd::dispatch(action, target, shell_export, json, plan_only).await),
        other => return Ok(Some(other)),
    };
    handled.map(|()| None)
}

/// Toolchain passthroughs and host setup. Returns any other command unhandled.
#[expect(clippy::wildcard_enum_match_arm, reason = "baseline, soldr#5136")]
async fn dispatch_toolchain_command(
    command: Commands,
    flags: DispatchFlags,
) -> Result<Option<Commands>, SoldrError> {
    let cache_enabled = flags.cache_enabled();
    let handled = match command {
        Commands::Rustc { args } => {
            exit_with(toolchain::run_rustc_like("rustc", &args, cache_enabled))
        }
        Commands::Rustfmt { args } => exit_with(toolchain::run_rustfmt(&args, cache_enabled)),
        Commands::ClippyDriver { args } => exit_with(toolchain::run_rustc_like(
            "clippy-driver",
            &args,
            cache_enabled,
        )),
        Commands::Rustdoc { args } => exit_with(toolchain::run_rustdoc(&args, cache_enabled)),
        Commands::RustGdb { args } => {
            exit_with(toolchain::run_toolchain_passthrough("rust-gdb", &args))
        }
        Commands::RustLldb { args } => {
            exit_with(toolchain::run_toolchain_passthrough("rust-lldb", &args))
        }
        Commands::RustAnalyzer { args } => {
            exit_with(toolchain::run_rust_analyzer(&args, cache_enabled))
        }
        Commands::Rustup { args } => exit_with(toolchain::run_rustup_passthrough(&args)),
        Commands::Toolchain { subcommand } => run_toolchain_subcommand(subcommand).await,
        Commands::Bootstrap { json } => exit_with(bootstrap::run_bootstrap(json).await),
        Commands::Doctor {
            json,
            refresh_defender_probe,
            remove_shadowing_shim: fix,
        } => exit_with(doctor::run_doctor(json, refresh_defender_probe, fix).await),
        Commands::Optimize(args) => exit_with(optimize::run_optimize(args).await),
        Commands::Shims { json } => run_shims_command(json),
        Commands::DefenderExclusions { subcommand } => {
            exit_with(optimize::run_defender_exclusions(subcommand).await)
        }
        other => return Ok(Some(other)),
    };
    handled.map(|()| None)
}

/// Cache, state, daemon and fetched-tool commands: every command the other
/// families hand back.
async fn dispatch_state_command(command: Commands, flags: DispatchFlags) -> Result<(), SoldrError> {
    match command {
        Commands::Ui(args) => exit_with(crate::ui_cmd::run(args)),
        Commands::Save(args) => guarded_exit(save_load::run_save(args)),
        Commands::Hydrate(args) => guarded_exit(save_load::run_load(args)),
        Commands::Sign { command } => crate::forge_sign_in::run(command).await,
        Commands::Status { json } => run_status_command(json, flags.cache_enabled()),
        Commands::Clean => cache::clear_zccache_cache(),
        Commands::Purge => cache::purge_soldr_cache(),
        Commands::Config { command } => crate::config_cmd::run_config_command(command),
        Commands::Logs { command } => run_logs_command(command),
        Commands::Dumps { command } => crate::cook_watchdog_dump::run_dumps_command(command),
        Commands::Cache { json, command } => run_cache_command(json, command).await,
        Commands::Version { json } => run_version_command(json),
        Commands::HostContract { file } => run_host_contract_command(file),
        Commands::Agent { command } => exit_with(crate::host_agent_cmd::run(command).await),
        Commands::Gc {
            dry_run,
            all,
            older_than,
            larger_than,
            json,
            command,
        } => run_gc_cli(dry_run, all, older_than, larger_than, json, command).await,
        Commands::SessionStart {
            id,
            log,
            journal,
            json,
        } => cache::run_session_start_command(id, log, journal, json).await,
        Commands::SessionEnd { id, clear, json } => cache::run_session_end_command(id, clear, json),
        Commands::Daemon { command } => run_daemon_command(command).await,
        Commands::Broker { command } => crate::broker_cmd::run_broker_command(command),
        Commands::Verdict { args } => exit_with(crate::verdict::cli::run(&args).await),
        Commands::External(args) => Box::pin(run_external_command(args, flags)).await,
        // Listed rather than `_` so a new command still fails to compile until
        // it is routed to a family.
        Commands::Build { .. }
        | Commands::Attestation { .. }
        | Commands::Proxy { .. }
        | Commands::Tailnet { .. }
        | Commands::Remote(_)
        | Commands::Pair
        | Commands::Blaze { .. }
        | Commands::Cc(_)
        | Commands::Cxx(_)
        | Commands::Clang(_)
        | Commands::Clangxx(_)
        | Commands::Ld(_)
        | Commands::Link(_)
        | Commands::Wheel(_)
        | Commands::Cargo { .. }
        | Commands::Dylint { .. }
        | Commands::Lint { .. }
        | Commands::Test { .. }
        | Commands::Cook { .. }
        | Commands::Exec { .. }
        | Commands::TestCapacityRunner { .. }
        | Commands::Archive { .. }
        | Commands::Prepare { .. }
        | Commands::BuildFromSource { .. }
        | Commands::Install(_)
        | Commands::Env { .. }
        | Commands::ReplayNextest { .. }
        | Commands::Rustc { .. }
        | Commands::Rustfmt { .. }
        | Commands::ClippyDriver { .. }
        | Commands::Rustdoc { .. }
        | Commands::RustGdb { .. }
        | Commands::RustLldb { .. }
        | Commands::RustAnalyzer { .. }
        | Commands::Rustup { .. }
        | Commands::Toolchain { .. }
        | Commands::Bootstrap { .. }
        | Commands::Doctor { .. }
        | Commands::Optimize(_)
        | Commands::Shims { .. }
        | Commands::DefenderExclusions { .. } => {
            unreachable!("dispatch_build_command / dispatch_toolchain_command handle this command")
        }
    }
}
