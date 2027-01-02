use crate::dylint_library_cache::DylintCacheScope;
use run_prepare_checks::{finalize_child_cache_plan, prepare_compilers, run_pre_spawn_checks};
// The pre-spawn phases of `run_cargo_front_door` (run.rs): toolchain and
// Dylint resolution, the child cargo command and its environment, the cache
// plan, and the build-like preflight checks.

/// Everything the child cargo run and its completion need.
#[expect(clippy::struct_excessive_bools, reason = "baseline, soldr#5136")]
struct PreparedCargo {
    /// The final cargo arguments, subcommand-tool global args included.
    args: Vec<String>,
    paths: SoldrPaths,
    cargo: PathBuf,
    install_root: Option<PathBuf>,
    cache_plan: CargoCachePlan,
    subcommand_kind: subcommand::CargoSubcommandKind,
    build_like_cargo: bool,
    dylint_entrypoint: bool,
    dylint_dependency_cook: bool,
    dylint_plan: Option<crate::dylint_toolchain::DylintToolchainPlan>,
    cargo_job_budget: Option<job_budget::AppliedCargoJobBudget>,
    capture_cargo_artifacts: bool,
    fresh_units: fresh_units::FreshUnits,
    capture_for_diagnostics: bool,
    /// `--porcelain` / `SOLDR_PORCELAIN`: the machine-readable front-door mode.
    porcelain: bool,
    unrecorded_debug_warning: Option<profile_debug::UnrecordedDebugWarning>,
    // Declared rustfmt-first so they drop in the original order.
    _rustfmt_shim_guard: Option<crate::shim_dir::ShimDirGuard>,
    _dylint_shim_guard: Option<crate::shim_dir::ShimDirGuard>,
    /// Per-key lock on the shared Dylint library store (soldr#4488), held
    /// until the check loads its own copies of the libraries (soldr#5338).
    _dylint_library_handoff: Option<crate::dylint_library_store::LeaseHandoff>,
    /// The library copies a nested Dylint check loads.
    _dylint_published_libraries: Option<crate::dylint_library_store::PublishedLibraries>,
    /// Per-store lock(s) and deferred post-build freshness stamps for a nested
    /// Dylint lint-library build (soldr#5667).
    dylint_nested_library_build: Option<crate::dylint_library_store::NestedLibraryBuildGuard>,
}

async fn prepare_tool_bootstrap_and_args(
    paths: &SoldrPaths,
    args: &[String],
    early_bootstrap: Option<SubcommandToolBootstrap>,
    dylint: DylintCacheScope,
) -> Result<
    (
        SubcommandToolBootstrap,
        Vec<String>,
        Option<crate::dylint_library_store::NestedLibraryBuildGuard>,
    ),
    SoldrError,
> {
    let mut bootstrap = match early_bootstrap {
        Some(bootstrap) => bootstrap,
        None => ensure_known_subcommand_tool(args, paths).await?,
    };
    host_tooling::inject(args, paths, &mut bootstrap).await;
    let merged = if bootstrap.cargo_args.is_empty() {
        args.to_vec()
    } else {
        insert_cargo_global_args(args, &bootstrap.cargo_args)
    };
    let (final_args, nested_library_build) = (!dylint.dependency_cook)
        .then(|| {
            crate::dylint_library_store::prepare_nested_library_build(paths, &merged, dylint.active)
        })
        .flatten()
        .map_or((merged, None), |(rewritten, guard)| (rewritten, Some(guard)));
    Ok((bootstrap, final_args, nested_library_build))
}

/// The toolchain the child cargo runs under.
struct ResolvedCargoToolchain {
    build_like_cargo: bool,
    paths: SoldrPaths,
    dylint: DylintExecution,
    cargo: PathBuf,
    rustc: PathBuf,
    cargo_bin_dir: PathBuf,
}

async fn prepare_child_cargo(
    setup: &FrontDoorSetup,
    normalized: &NormalizedArgs,
    cache_enabled: bool,
    profile: &mut crate::startup_profile::WrapperProfile,
) -> Result<(PreparedCargo, std::process::Command), SoldrError> {
    let explicit = normalized.explicit_toolchain.as_deref();
    let ResolvedCargoToolchain {
        build_like_cargo,
        paths,
        dylint,
        cargo,
        rustc,
        cargo_bin_dir,
    } = resolve_cargo_toolchain(&normalized.args, explicit, profile).await?;
    let existing_path = crate::core::EnvKey::Path.get_os();
    let subcommand_kind = subcommand::classify_subcommand_kind(&normalized.args);
    let cache_plan_prefetch = cache_plan::CargoCachePlanPrefetch::start(
        cache_enabled,
        subcommand_kind,
        &paths,
        &normalized.args,
    );
    let (dylint_requested, dylint_entrypoint, dylint_plan, early_bootstrap, library_key_lease) =
        dylint.into_parts();
    let scope = DylintCacheScope::new(dylint_plan.is_some(), normalized.dylint_dependency_cook);
    let (tool_bootstrap, args, nested_library_build) =
        prepare_tool_bootstrap_and_args(&paths, &normalized.args, early_bootstrap, scope).await?;
    let fresh_units = fresh_units::FreshUnits::for_front_door(&args, cache_enabled);
    let mut built = build_child_cargo_command(&ChildCargoSpec {
        fresh_units: fresh_units.mode(),
        args: &args,
        cargo: &cargo,
        rustc: &rustc,
        trust_inherited_soldr_env: setup.trust_inherited_soldr_env,
        build_like_cargo,
        test_admission: TestAdmission::for_subcommand(cache_enabled, subcommand_kind),
        explicit_toolchain: explicit,
        dylint_plan: dylint_plan.as_ref(),
        dylint_dependency_cook: normalized.dylint_dependency_cook,
        transitive_env_overrides: &tool_bootstrap.env,
    })?;
    run_pre_path_hooks(&args, &paths, &rustc, explicit, build_like_cargo, profile).await;
    let child_path = apply_child_path_and_target(
        &mut built.command,
        ChildPathSpec {
            args: &args,
            paths: &paths,
            cargo: &cargo,
            cargo_bin_dir,
            extra_bin_dirs: tool_bootstrap.bin_dirs,
            existing_path,
            dylint_active: dylint_plan.is_some(),
            dylint_requested,
            cache_enabled_for_cargo: cache_enabled,
            build_like_cargo,
        },
    )
    .await?;
    let cache_plan = finalize_child_cache_plan(
        &mut built.command,
        cache_plan_prefetch,
        cache_enabled,
        child_path.native_cache_target.as_deref(),
        scope,
        &paths,
        profile,
    )
    .await?;
    if subcommand_kind.attaches_to_daemon() {
        let codegen = (build_like_cargo && !dylint_requested && dylint_plan.is_none())
            .then_some(rustc.as_path());
        prepare_compilers(
            &mut built.command,
            &paths,
            &args,
            codegen,
            &cache_plan,
            dylint_plan.is_some(),
            profile,
        )
        .await?;
    }
    assemble_prepared_cargo(
        args,
        normalized,
        paths,
        cargo,
        built,
        cache_plan,
        subcommand_kind,
        build_like_cargo,
        dylint_entrypoint,
        dylint_plan,
        fresh_units,
        child_path,
        library_key_lease,
        nested_library_build,
        profile,
    )
}

#[expect(clippy::too_many_arguments, reason = "internal assembly tail for prepare_child_cargo")]
fn assemble_prepared_cargo(
    args: Vec<String>,
    normalized: &NormalizedArgs,
    paths: SoldrPaths,
    cargo: PathBuf,
    built: BuiltChildCargo,
    cache_plan: CargoCachePlan,
    subcommand_kind: subcommand::CargoSubcommandKind,
    build_like_cargo: bool,
    dylint_entrypoint: bool,
    dylint_plan: Option<crate::dylint_toolchain::DylintToolchainPlan>,
    fresh_units: fresh_units::FreshUnits,
    child_path: ChildPathOutcome,
    library_key_lease: Option<crate::dylint_library_store::LibraryStoreKeyLease>,
    dylint_nested_library_build: Option<crate::dylint_library_store::NestedLibraryBuildGuard>,
    profile: &mut crate::startup_profile::WrapperProfile,
) -> Result<(PreparedCargo, std::process::Command), SoldrError> {
    let BuiltChildCargo {
        mut command,
        cargo_job_budget,
        capture_cargo_artifacts,
    } = built;
    run_pre_spawn_checks(
        &command,
        &cache_plan,
        &args,
        &cargo,
        build_like_cargo,
        profile,
    )?;
    let published_libraries =
        crate::dylint_library_store::take_over(&paths, &args, &mut command);
    let library_handoff = library_key_lease
        .map(|lease| crate::dylint_library_store::LeaseHandoff::start(lease, &mut command));
    let capture_for_diagnostics = strip_diagnostics::should_capture(
        build_like_cargo,
        std::io::IsTerminal::is_terminal(&std::io::stderr()),
        zthreads_fallback::environment_mentions_zthreads(),
    );
    let install_root = install_notice::resolve_root(&args, &command);
    Ok((
        PreparedCargo {
            args,
            paths,
            cargo,
            install_root,
            cache_plan,
            subcommand_kind,
            build_like_cargo,
            dylint_entrypoint,
            dylint_dependency_cook: normalized.dylint_dependency_cook,
            dylint_plan,
            cargo_job_budget,
            capture_cargo_artifacts,
            fresh_units,
            capture_for_diagnostics,
            porcelain: porcelain::enabled(),
            unrecorded_debug_warning: child_path.unrecorded_debug_warning,
            _rustfmt_shim_guard: child_path.rustfmt_shim_guard,
            _dylint_shim_guard: child_path.dylint_shim_guard,
            _dylint_library_handoff: library_handoff,
            _dylint_published_libraries: published_libraries,
            dylint_nested_library_build,
        },
        command,
    ))
}

/// A Dylint library build may use the nightly already prepared by its parent
/// when the library manifest asks for nothing beyond that prepared toolchain.
fn prepared_library_toolchain_covers_manifest(
    args: &[String],
    explicit_toolchain: Option<&str>,
) -> bool {
    if explicit_toolchain.is_some()
        || !crate::dylint_library_cache::is_nested_library_build(args)
        || !crate::dylint_toolchain::prepared_scope_is_inherited()
    {
        return false;
    }
    let Ok(cwd) = std::env::current_dir() else {
        return false;
    };
    let Ok(manifest) = crate::core::read_rust_toolchain_manifest_from_ancestors(&cwd) else {
        return false;
    };
    let Ok(channel) = crate::core::EnvKey::SoldrDylintToolchain.var() else {
        return false;
    };
    prepared_nightly_covers_library_manifest(&channel, &manifest)
}

fn prepared_nightly_covers_library_manifest(
    channel: &str,
    manifest: &crate::core::RustToolchainManifest,
) -> bool {
    let canonical = crate::dylint_libraries::canonical_channel(channel);
    crate::dylint_toolchain::is_fully_qualified_nightly(channel)
        && manifest
            .channel
            .as_deref()
            .is_some_and(|requested| requested == channel || requested == canonical)
        && manifest
            .profile
            .as_deref()
            .is_none_or(|profile| profile == "minimal")
        && manifest.targets.as_deref().is_none_or(<[_]>::is_empty)
        && manifest.soldr.is_none()
        && manifest
            .components
            .as_deref()
            .unwrap_or_default()
            .iter()
            .all(|component| {
                crate::dylint_toolchain::REQUIRED_COMPONENTS.contains(&component.as_str())
            })
}

/// The cargo/rustc pair (and the Dylint scope that may pick their channel).
async fn resolve_cargo_toolchain(
    args: &[String],
    explicit_toolchain: Option<&str>,
    profile: &mut crate::startup_profile::WrapperProfile,
) -> Result<ResolvedCargoToolchain, SoldrError> {
    let build_like_cargo = cargo_args_are_cacheable(args);
    if build_like_cargo {
        let repo_root = profile_debug::cargo_invocation_repo_path(args);
        line_endings::maybe_emit_crlf_warning(&repo_root).await;
    }
    profile.mark("crlf_warning");

    // soldr#2334: the bare `soldr cargo build --target <foreign>`
    // passthrough is contractually verbatim (CLAUDE.md two-build-paths),
    // so it does NOT route C dependencies through the managed target
    // toolchain — cc-built deps compile as host objects and the final
    // link fails with a wall of undefined references. When that shape is
    // detected with no routed/caller toolchain in scope, say so once and
    // name the blessed route instead of letting the link failure explain
    // itself badly.
    maybe_hint_foreign_target_passthrough(args);

    if crate::toolchain_dir_name::absolute_toolchain_path(explicit_toolchain).is_some()
        || !prepared_library_toolchain_covers_manifest(args, explicit_toolchain)
    {
        crate::toolchain::ensure_cargo_toolchain(explicit_toolchain)?;
    }
    profile.mark("ensure_cargo_toolchain");
    let paths = SoldrPaths::new()?;
    paths.ensure_dirs()?;
    let dylint = prepare_dylint_scope(args, explicit_toolchain, &paths).await?;
    profile.mark("prepare_dylint_scope");
    let effective_toolchain = match &dylint {
        DylintExecution::Entrypoint { plan, .. } | DylintExecution::NestedInherited { plan, .. } => {
            Some(plan.channel.as_str())
        }
        DylintExecution::Inactive => explicit_toolchain,
    };
    let cargo = resolve_toolchain_binary_for_channel("cargo", effective_toolchain)?;
    let rustc = resolve_toolchain_binary_for_channel("rustc", effective_toolchain)?;
    crate::startup_trace::phase(crate::startup_trace::phase::CARGO_FRONT_DOOR_TOOLCHAIN_RESOLVED);
    // Deliberately uncached for the ambient default (`binaries.rs`), so this
    // is up to two `rustup which` subprocesses on every invocation.
    profile.mark("resolve_toolchain_binaries");
    let cargo_bin_dir = cargo
        .parent()
        .ok_or_else(|| SoldrError::Other("failed to resolve cargo bin directory".into()))?
        .to_path_buf();
    Ok(ResolvedCargoToolchain {
        build_like_cargo,
        paths,
        dylint,
        cargo,
        rustc,
        cargo_bin_dir,
    })
}

async fn prepare_dylint_scope(
    args: &[String],
    explicit_toolchain: Option<&str>,
    paths: &SoldrPaths,
) -> Result<DylintExecution, SoldrError> {
    let dylint_requested = first_cargo_subcommand(args) == Some("dylint");
    let dylint_targets = crate::dylint_target::requested_targets_for_cargo(args)?;
    let dylint_scope_already_active = crate::dylint_toolchain::active_scope_channel().is_some();
    if !dylint_requested && !dylint_scope_already_active {
        return Ok(DylintExecution::Inactive);
    }
    let workspace_root = std::env::current_dir().unwrap_or_else(|_| std::path::PathBuf::from("."));
    if dylint_requested && !dylint_scope_already_active {
        crate::dylint_toolchain::clear_success_marker()?;
        let early_bootstrap = ensure_known_subcommand_tool(args, paths).await?;
        let plan =
            crate::dylint_toolchain::resolve_plan(explicit_toolchain, &workspace_root).await?;
        let store_channel = plan.channel.clone();
        // Ensure the nightly toolchain is installed under the rustup lock
        // before probing the prebuilt driver so concurrent cold workers never
        // observe missing rustc and evict a healthy driver (soldr#5435, #5667).
        let plan = crate::dylint_toolchain::prepare_resolved(plan)?;
        crate::dylint_driver::ensure_prebuilt_driver(&plan, paths).await?;
        let target_dir = crate::core::cargo_target_dir::resolve_cargo_target_dir(
            &crate::core::cargo_target_dir::CargoTargetDirInputs::from_process(
                &workspace_root,
                args,
            ),
        );
        let library_key_lease = crate::dylint_library_store::share_library_build(
            paths,
            &workspace_root,
            target_dir.as_deref(),
            &store_channel,
            args,
        );
        crate::dylint_target::ensure_targets(&plan.channel, &dylint_targets)?;
        return Ok(DylintExecution::Entrypoint {
            plan,
            early_bootstrap,
            library_key_lease,
        });
    }
    let plan = crate::dylint_toolchain::prepare(explicit_toolchain, &workspace_root).await?;
    crate::dylint_target::ensure_targets(&plan.channel, &dylint_targets)?;
    Ok(DylintExecution::NestedInherited {
        requested: dylint_requested,
        plan,
    })
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum TestAdmission {
    Enabled,
    Disabled,
}

impl TestAdmission {
    fn for_subcommand(cache_enabled: bool, kind: subcommand::CargoSubcommandKind) -> Self {
        if !kind.attaches_to_daemon() {
            return Self::Disabled;
        }
        Self::from_cache(cache_enabled)
    }

    fn from_cache(cache_enabled: bool) -> Self {
        let wrapper_disabled = crate::core::EnvKey::RustcWrapper
            .get_os()
            .is_some_and(|s| s.is_empty());
        if cache_enabled && !wrapper_disabled {
            Self::Enabled
        } else {
            Self::Disabled
        }
    }

    const fn is_enabled(self) -> bool {
        matches!(self, Self::Enabled)
    }
}

/// The inputs that shape the child cargo command and its environment.
struct ChildCargoSpec<'a> {
    args: &'a [String],
    cargo: &'a Path,
    rustc: &'a Path,
    trust_inherited_soldr_env: bool,
    build_like_cargo: bool,
    test_admission: TestAdmission,
    explicit_toolchain: Option<&'a str>,
    dylint_plan: Option<&'a crate::dylint_toolchain::DylintToolchainPlan>,
    dylint_dependency_cook: bool,
    transitive_env_overrides: &'a [(String, String)],
    fresh_units: fresh_units::FreshUnitsMode,
}

struct BuiltChildCargo {
    command: std::process::Command,
    cargo_job_budget: Option<job_budget::AppliedCargoJobBudget>,
    capture_cargo_artifacts: bool,
}

fn build_child_cargo_command(spec: &ChildCargoSpec<'_>) -> Result<BuiltChildCargo, SoldrError> {
    reject_banned_zccache_disable()?;
    let args = spec.args;
    // Compute env-var overrides keyed off the subcommand + its
    // --target argument. Today this fixes ring's build.rs on
    // `cargo xwin build --target *-pc-windows-msvc` by routing cc-rs
    // to `clang-cl` instead of the GNU-flavoured `clang`. See
    // `compute_subcommand_env_overrides` for the full rule set.
    let subcommand_env_overrides = compute_subcommand_env_overrides(args);

    let start_dir = std::env::current_dir().ok();
    let cargo_home = crate::binaries::resolved_build_cargo_home(start_dir.as_deref());
    let runner = if spec.test_admission.is_enabled() {
        crate::test_capacity_runner::config_option(cargo_home.as_deref(), args)?
    } else {
        None
    };
    let runner_args = runner.map(|value| ["--config".to_string(), value]);
    let args_with_runner = runner_args
        .as_ref()
        .map(|options| insert_cargo_global_args(args, options));
    let effective_args = args_with_runner.as_deref().unwrap_or(args);
    let cleaned_args = crate::target_alias::args_without_glibc_floor(effective_args);
    let final_args = fresh_units::with_injected_format(spec.fresh_units, &cleaned_args);
    // soldr#2996/#2997: packed-DWARF embedding (soldr#1775) opts into Cargo's
    // JSON artifact stream only when explicitly enabled. Compute the flag here
    // so the complete child argv is finalized before rendering PassthroughCommand.
    let capture_cargo_artifacts = spec.build_like_cargo
        && !cargo_args_have_message_format(args)
        && fresh_units::embeds_packed_dwarf();
    let rendered_args = build_child_cargo_args(&final_args, capture_cargo_artifacts);
    let mut command = crate::core::tools::passthrough::PassthroughCommand::from_program(
        crate::core::tools::passthrough::PassthroughKind::CargoFrontDoor,
        spec.cargo,
    )?
    .render_os_strings(crate::core::ChildEnvPolicy::Passthrough, &rendered_args);
    crate::binaries::apply_resolved_toolchain_homes(&mut command, spec.cargo);
    if subcommand::first_cargo_subcommand(args) == Some("install")
        && crate::binaries::home_origin_for_binary_opt(spec.cargo)
            == Some(crate::binaries::HomeOrigin::Managed)
    {
        // Keep the managed install destination for existing users.
        crate::binaries::apply_managed_cargo_home_if_available(&mut command);
    }
    suppress_windows_console_window(&mut command);
    // These Soldr control variables are consumed by this front-door
    // process. Letting Cargo inherit them leaks daemon lifecycle or retry
    // policy into build scripts and test binaries that may spawn nested Soldr.
    scrub_soldr_cache_lifecycle_env_for_child_cargo(&mut command);
    command.env_remove_key(crate::core::EnvKey::SoldrInternalZthreadsFallbackAttempted);
    if !spec.trust_inherited_soldr_env {
        scrub_inherited_soldr_workspace_env_for_child_cargo(&mut command);
    }
    // soldr cargo is the top of the invocation tree, so any inherited
    // MAKEFLAGS/CARGO_MAKEFLAGS points at jobserver fds that aren't open in
    // our process. Stripping them lets cargo start a fresh jobserver instead
    // of printing the "failed to connect to jobserver" warning (see #283).
    command.env_remove_key(crate::core::EnvKey::Makeflags);
    command.env_remove_key(crate::core::EnvKey::CargoMakeflags);
    quiet_library_backtraces_for_child_cargo(&mut command);
    command.env_key(crate::core::EnvKey::Rustc, spec.rustc);
    // soldr#2878: Cargo performs fingerprinting and directory scans before a
    // rustc request can reach the daemon's compiler admission gate. Capture
    // cgroup/memory observations for a precise failure diagnostic, but leave
    // Cargo's default jobserver policy and every explicit override untouched.
    let cargo_job_budget = spec
        .build_like_cargo
        .then(|| job_budget::apply(args, &mut command));

    // Automatically bound `soldr cargo nextest run` when neither the caller's
    // environment nor argv pins test concurrency, preventing OOM on hosted
    // runners and runaway fan-out on high-CPU soft-quota hosts.
    let _ = nextest_admission::apply(args, &mut command);

    // soldr#4014: codegen units are selected per build intent rather than
    // pinned in the manifest. Shipping builds get one unit; everything else
    // keeps Cargo's default unless `SOLDR_CODEGEN_UNITS` opts in.
    let _ = codegen_units::apply(&mut command, args);

    apply_child_cargo_toolchain_env(&mut command, spec);
    if spec.test_admission.is_enabled() {
        crate::test_capacity_runner::configure_rustdoc(&mut command, args)?;
    }
    if spec.dylint_plan.is_some() {
        if !spec.dylint_dependency_cook {
            crate::dylint_library_cache::propagate_building_libraries_env(&mut command, args, true);
            if crate::dylint_library_cache::is_nested_library_build_with_scope(args, true) {
                crate::dylint_library_cache::scrub_target_toolchain_env_for_library_build(
                    &mut command,
                );
            }
        }
        if let Ok(paths) = SoldrPaths::new() {
            let caller_home = crate::core::toolchain_homes::ToolchainEnv::from_process().cargo_home;
            crate::dylint_library_cache::apply_homes(
                &mut command,
                spec.cargo,
                &paths,
                caller_home.as_deref(),
            );
        }
    }

    // Apply subcommand-derived env overrides (e.g. CC_<triple>=clang-cl
    // for `cargo xwin build --target *-pc-windows-msvc`). Honor a
    // caller-set value — don't clobber if the user already exported
    // their own CC / CXX / AR.
    for (key, value) in &subcommand_env_overrides {
        let key = crate::core::EnvName::from_plan(key)?;
        if key.get_os().is_none() {
            key.set_on(&mut command, value);
        }
    }
    // Apply transitive-bootstrap env overrides (e.g. SDKROOT for explicit
    // legacy `cargo zigbuild --target *-apple-darwin`). These come from
    // `ensure_known_subcommand_tool` which calls into ensure_apple_sdk
    // / ensure_zig / etc. The functions themselves already gate on
    // `var_os` being unset before pushing, so just apply them.
    for (key, value) in spec.transitive_env_overrides {
        crate::core::EnvName::from_plan(key)?.set_on(&mut command, value);
    }

    emit_zig_cross_linker_preflight(&command, args)?;
    Ok(BuiltChildCargo {
        command,
        cargo_job_budget,
        capture_cargo_artifacts,
    })
}

fn build_child_cargo_args(
    final_args: &[String],
    capture_cargo_artifacts: bool,
) -> Vec<std::ffi::OsString> {
    let mirror_config = crate::core::EnvKey::ForgeCargoMirrorConfig
        .get_os()
        .filter(|path| !path.is_empty());
    let mut rendered = build_child_cargo_args_with_mirror(final_args, mirror_config.as_deref());
    if capture_cargo_artifacts {
        // Cargo's JSON stream is line-oriented and preserves rendered
        // diagnostics in the message payload. It lets us build an exact
        // package-aware closure while teeing the bytes unchanged downstream.
        rendered.push(std::ffi::OsString::from("--message-format=json"));
    }
    rendered
}

fn build_child_cargo_args_with_mirror(
    final_args: &[String],
    mirror_config: Option<&std::ffi::OsStr>,
) -> Vec<std::ffi::OsString> {
    let mut out = Vec::with_capacity(final_args.len() + 3);
    let Some(config) = mirror_config.filter(|path| !path.is_empty()) else {
        out.extend(final_args.iter().map(std::ffi::OsString::from));
        return out;
    };
    let sub_idx = subcommand::first_cargo_subcommand_index(final_args);
    // Nextest starts its own Cargo build. It needs the config on its
    // build command, since Cargo does not pass its globals to plugins.
    if let Some(nextest_verb_idx) = sub_idx
        .filter(|&index| final_args[index] == "nextest")
        .and_then(|index| first_nextest_verb_index(final_args, index))
        .filter(|&index| {
            matches!(
                final_args.get(index).map(String::as_str),
                Some("archive" | "list" | "run")
            )
        })
    {
        let (leading, trailing) = final_args.split_at(nextest_verb_idx + 1);
        out.extend(leading.iter().map(std::ffi::OsString::from));
        out.push(std::ffi::OsString::from("--config"));
        out.push(config.to_os_string());
        out.extend(trailing.iter().map(std::ffi::OsString::from));
        return out;
    }
    if let Some(sub) = sub_idx {
        // `cargo xwin build` accepts `--config` after `build`, matching
        // `cli_dispatch::insert_cargo_config_args`.
        if final_args[sub] == "xwin" && final_args.get(sub + 1).is_some_and(|arg| arg == "build") {
            let (leading, trailing) = final_args.split_at(sub + 2);
            out.extend(leading.iter().map(std::ffi::OsString::from));
            out.push(std::ffi::OsString::from("--config"));
            out.push(config.to_os_string());
            out.extend(trailing.iter().map(std::ffi::OsString::from));
            return out;
        }
        // Cargo's Clap parser defines `--config` as `global = true`: when
        // `--config` appears BOTH before and after a subcommand (for example
        // `cargo --config <mirror> test --config target.<triple>.lzma...`),
        // Cargo silently drops every pre-subcommand `--config`! That made
        // `build`/`clippy`/`test` ignore `FORGE_CARGO_MIRROR_CONFIG` while
        // `nextest run` honored it, splitting registry sources
        // (`index.crates.io` vs `forge-local`) and triggering a full 4m
        // workspace recompile between `--stage compile` and `--stage
        // unit-tests` (soldr#5688). Keep all `--config` flags together on the
        // post-subcommand side (with `<mirror>` first so caller overrides win).
        if !matches!(final_args[sub].as_str(), "nextest" | "dylint")
            && config_args::has_config_arg_before_separator(&final_args[sub + 1..])
        {
            let (leading_non_config, leading_configs) =
                config_args::extract_config_args(&final_args[..sub]);
            let already_present =
                config_args::has_config_value_before_separator(&final_args[sub..], config);
            out.extend(leading_non_config.into_iter().map(std::ffi::OsString::from));
            out.push(std::ffi::OsString::from(&final_args[sub]));
            if !already_present {
                out.push(std::ffi::OsString::from("--config"));
                out.push(config.to_os_string());
            }
            out.extend(leading_configs.into_iter().map(std::ffi::OsString::from));
            out.extend(final_args[sub + 1..].iter().map(std::ffi::OsString::from));
            return out;
        }
    }
    out.push(std::ffi::OsString::from("--config"));
    out.push(config.to_os_string());
    out.extend(final_args.iter().map(std::ffi::OsString::from));
    out
}

/// The child cargo's toolchain pin and the Dylint plan's environment.
fn apply_child_cargo_toolchain_env(command: &mut std::process::Command, spec: &ChildCargoSpec<'_>) {
    // Issue #836 (sub of #835): pin the rust toolchain explicitly via
    // RUSTUP_TOOLCHAIN so rustup does NOT consult `rust-toolchain.toml`
    // on the cargo side and try to install the manifest's declared
    // `components = [...]` automatically.
    //
    // Why this matters in CI: many runner images (the GitHub-hosted
    // ubuntu-* lineage especially) ship a pre-existing `bin/cargo-fmt`
    // that conflicts with rustup's `rustfmt-preview` component install,
    // producing the well-known
    //
    //     error: failed to install component:
    //       'rustfmt-preview-x86_64-unknown-linux-gnu',
    //       detected conflict: 'bin/cargo-fmt'
    //
    // which kills the build before cargo even starts compiling. The
    // soldr bootstrap is supposed to short-circuit this — soldr itself
    // already knows the manifest channel (via
    // `read_rust_toolchain_manifest`), so passing it explicitly to
    // rustup with `RUSTUP_TOOLCHAIN` skips the manifest read on the
    // child cargo, and with it the entire auto-component-install path.
    //
    // Honor an explicit caller-set RUSTUP_TOOLCHAIN (don't clobber).
    // For users who genuinely need rustfmt / clippy at build time,
    // `soldr cargo fmt` / `clippy` still self-install via
    // `component_install::maybe_install_component_for_subcommand`.
    if let Some(toolchain) = spec.explicit_toolchain {
        command.env_key(crate::core::EnvKey::RustupToolchain, toolchain);
    } else if crate::core::toolchain_homes::ToolchainEnv::from_process()
        .rustup_toolchain
        .is_none()
    {
        crate::toolchain_dir_name::export_manifest_channel(command);
    }
    if let Some(plan) = spec.dylint_plan {
        plan.apply_to_command(command);
    }
    // soldr#3394: tools that read RUSTUP_TOOLCHAIN literally (the Dylint
    // driver's sysroot) need the installed directory name under a managed home.
    crate::toolchain_dir_name::apply_installed_toolchain_dir_name(command);
    if spec.dylint_dependency_cook {
        command.env_remove_key(crate::core::EnvKey::RustcWorkspaceWrapper);
        crate::core::env::remove_inherited_where(command, |name, _| {
            name.to_string_lossy().starts_with("DYLINT_")
                || crate::core::EnvKey::ZccacheDylintCacheInputHash.matches(name)
        });
    }
}

/// Component auto-install, the cook-index hydrate and the startup GC
/// warning: best-effort hooks that run before the child PATH is built.
async fn run_pre_path_hooks(
    args: &[String],
    paths: &SoldrPaths,
    rustc: &Path,
    explicit_toolchain: Option<&str>,
    build_like_cargo: bool,
    profile: &mut crate::startup_profile::WrapperProfile,
) {
    // A path toolchain is preinstalled, including any components it needs.
    if crate::toolchain_dir_name::absolute_toolchain_path(explicit_toolchain).is_none() {
        component_install::maybe_install_component_for_subcommand(args, paths);
    }

    // Cross-repo cook-index pre-flight hydrate (soldr#578). Best-effort —
    // failures stay silent so a missing daemon, missing Cargo.lock, mismatched
    // sha, or extract error never breaks the build. Only fires for build-like
    // cargo commands (`cargo metadata`, `cargo search`, etc. don't need target/).
    if build_like_cargo {
        cook_hydrate::maybe_hydrate(args, paths, rustc).await;
    }
    // Nothing here is memoized: a recursive walk hashing every Cargo.toml,
    // plus `rustc -V`, `git config --get remote.origin.url` and
    // `git branch --show-current` subprocesses, plus a daemon CookLookup.
    profile.mark("cook_hydrate");

    if build_like_cargo {
        cook_sibling_seed::maybe_auto_seed_from_sibling(args).await;
    }
    profile.mark("cook_sibling_seed");

    if build_like_cargo {
        // Cargo front door only: keep startup/low-disk warnings off unrelated
        // commands and out of the rustc-wrapper hot path.
        gc::emit_startup_target_warning_if_due();
    }
    profile.mark("gc_startup_warning");
}

/// The inputs to the child's PATH, target and linker setup.
#[expect(clippy::struct_excessive_bools, reason = "baseline, soldr#5136")]
struct ChildPathSpec<'a> {
    args: &'a [String],
    paths: &'a SoldrPaths,
    cargo: &'a Path,
    cargo_bin_dir: PathBuf,
    extra_bin_dirs: Vec<PathBuf>,
    existing_path: Option<OsString>,
    dylint_active: bool,
    dylint_requested: bool,
    cache_enabled_for_cargo: bool,
    build_like_cargo: bool,
}

/// The shim dirs the child's PATH points into (kept alive for the run) and
/// the target the native cache keys on.
struct ChildPathOutcome {
    dylint_shim_guard: Option<crate::shim_dir::ShimDirGuard>,
    rustfmt_shim_guard: Option<crate::shim_dir::ShimDirGuard>,
    native_cache_target: Option<String>,
    unrecorded_debug_warning: Option<profile_debug::UnrecordedDebugWarning>,
}

/// Whether the C compiler scoped to `target` (`CC_<triple>`) goes through the
/// compile cache. cc-rs prefers it over the wrapped generic `CC`, so without
/// this every C compile of `soldr build --target` runs again on a warm cache.
///
/// On a Windows host only Darwin targets do: caching the managed MinGW
/// compiler took hours there (soldr#1409).
fn target_compiler_is_cached(target: &str, host: crate::platform::host::facts::HostOs) -> bool {
    host != crate::platform::host::facts::HostOs::Windows
        || crate::core::TargetTriple::from_triple(target)
            .is_ok_and(crate::core::TargetTriple::is_darwin)
}

async fn apply_child_path_and_target(
    command: &mut std::process::Command,
    spec: ChildPathSpec<'_>,
) -> Result<ChildPathOutcome, SoldrError> {
    let args = spec.args;
    let parsed = soldr_core::cargo_args::ParsedCargoInvocation::parse(args);
    let pyo3_build = parsed
        .subcommand
        .as_ref()
        .is_some_and(soldr_core::cargo_args::CargoSubcommand::builds_pyo3);
    let dylint_shim_guard = if spec.dylint_active && crate::shim_dir::should_install_shims() {
        Some(crate::shim_dir::build_dylint_shim_dir()?)
    } else {
        None
    };
    let mut path_dirs: Vec<std::path::PathBuf> = Vec::with_capacity(2 + spec.extra_bin_dirs.len());
    if let Some(guard) = &dylint_shim_guard {
        path_dirs.push(guard.path.clone());
        command.env_key(crate::core::EnvKey::SoldrChildShimsActive, "1");
    }
    // soldr#3452: a nested `cargo` must still see RUSTUP_TOOLCHAIN.
    path_dirs.extend(crate::cargo_toolchain_shim::shim_dir_for(
        command, spec.paths, spec.cargo,
    )?);
    path_dirs.push(spec.cargo_bin_dir);
    path_dirs.extend(spec.extra_bin_dirs);
    command.env_key(
        crate::core::EnvKey::Path,
        disk::prepend_paths(&path_dirs, spec.existing_path.as_deref())?,
    );
    let rustfmt_shim_guard =
        maybe_apply_rustfmt_zccache_shim(command, args, spec.cache_enabled_for_cargo);
    let explicit_target = target::default_cargo_build_target(args, spec.dylint_requested)?;
    if let Some(target) = explicit_target.as_deref() {
        command.env_key(crate::core::EnvKey::CargoBuildTarget, target);
    }
    let known_cargo_target = target::known_cargo_build_target(args, explicit_target.as_deref());
    // Applies the profile-debug default to `command`, and returns a warning
    // the daemon could not record yet (soldr#3740).
    let unrecorded_debug_warning = if spec.build_like_cargo {
        profile_debug::maybe_apply_cargo_profile_debug_default(
            command,
            args,
            spec.paths,
            known_cargo_target.as_deref(),
        )?
    } else {
        None
    };
    // soldr#1610/#1614: every cargo-backed build surface consumes the
    // same target-aware PyO3 plan. The resolver is conservative: it only
    // injects PYO3_NO_PYTHON for a proven cross ABI3 extension, never for
    // embedding/non-ABI3 builds, and never downloads Python assets merely
    // because PyO3 appears in metadata.
    // Caller-provided PyO3 settings already determine the child environment.
    // Wheel and environment reporting still resolve the dependency graph for their plans.
    if pyo3_build && !crate::pyo3_detect::caller_configures_pyo3() {
        let workspace_root =
            std::env::current_dir().unwrap_or_else(|_| std::path::PathBuf::from("."));
        // soldr#3794: an up-to-date lockfile without `pyo3` makes the
        // `cargo metadata` probe pointless; the resolved cargo is the one
        // for the effective channel, not the ambient default.
        let hints = crate::pyo3_detect::CargoProbeHints {
            cargo: Some(spec.cargo),
            lock_proves_no_pyo3: lockfile_proof::lockfile_lacks_package(
                args,
                &workspace_root,
                "pyo3",
            ),
        };
        let mut pyo3_plan = crate::pyo3_detect::resolve_for_cargo_invocation(
            &workspace_root,
            args,
            known_cargo_target.as_deref(),
            hints,
        );
        pyo3_plan.materialize_compatibility(spec.paths).await?;
        pyo3_plan.emit_diagnostic();
        pyo3_plan.apply_to_command(command)?;
    }
    let native_cache_target = known_cargo_target
        .filter(|target| target_compiler_is_cached(target, crate::platform::host::facts::os()));

    let targets: Vec<_> = subcommand::cargo_args_targets(args).collect();
    if targets.len() > 1 {
        for triple in targets {
            target::apply_linker_override(
                command,
                args,
                Some(triple),
                spec.paths,
                spec.dylint_active,
            )
            .await?;
        }
    } else {
        target::apply_linker_override(
            command,
            args,
            explicit_target.as_deref(),
            spec.paths,
            spec.dylint_active,
        )
        .await?;
    }
    Ok(ChildPathOutcome {
        dylint_shim_guard,
        rustfmt_shim_guard,
        native_cache_target,
        unrecorded_debug_warning,
    })
}
