use super::model::{
    CiTestPlan, CiTestStageGroup, CompilerExecutionGroup, CookDecision, DylintTargetTrees,
    Invocation, ResourceLimits, Stage, WorkspaceMetadata, PLAN_SCHEMA_VERSION,
};
use crate::clippy_in_dylint::{clippy_pass, ClippyPass};
use crate::core::{SoldrError, TargetTriple};
use std::path::{Path, PathBuf};

#[path = "plan_stages.rs"]
mod stages;
pub(super) use stages::integration_tests_filter_expr;
use stages::*;

const DYLINT_LIBRARY_STAGE: &str = "dylint-library-soldr_dylints";
const DYLINT_TEST_STAGE: &str = "dylint-test-soldr_dylints";

/// Non-compiling static preflight stages that run before policy checks on full
/// (non-`--skip-attested-lint`) plans.
pub(super) const PREFLIGHT_STAGES: [&str; 2] = ["rustfmt", "lint-ci"];

/// Fast manifest/advisory policy stages (`cargo-deny-bans`, `cargo-audit`,
/// `cargo-machete`). They run as preflight before any compiler stage (`clippy`
/// or `nextest-compile`) so advisory or ban failures short-circuit in seconds
/// instead of burning 20-30+ minutes of compiles and tests.
pub(super) const POLICY_STAGES: [&str; 3] = ["cargo-deny-bans", "cargo-audit", "cargo-machete"];

pub(crate) async fn freeze(
    invocation: &Invocation,
    cache_enabled: bool,
) -> Result<CiTestPlan, SoldrError> {
    let cwd = std::env::current_dir()?;
    let root = crate::cook::resolve_manifest_dir(&cwd)?;
    freeze_in(&root, invocation, cache_enabled).await
}

#[expect(clippy::too_many_lines, reason = "baseline, zackees/ci.yml#229")]
pub(super) async fn freeze_in(
    root: &Path,
    invocation: &Invocation,
    cache_enabled: bool,
) -> Result<CiTestPlan, SoldrError> {
    reject_non_host_target(root)?;
    let host = TargetTriple::host()?.triple();
    let target = invocation
        .requested_target
        .clone()
        .unwrap_or_else(|| host.clone());
    // A matching OS and architecture do not prove ABI compatibility: a musl
    // host need not have the glibc loader for a GNU target, for example.
    // Additional host-executable triples need an explicit verified registry.
    let host_executable = target == host;
    if !host_executable && !invocation.no_run {
        return Err(SoldrError::Other(format!(
            "soldr ci-test: no executor registered for target {target}; use `soldr ci-test --no-run --target {target}` to compile and archive without executing target tests"
        )));
    }
    let stable_toolchain = if let Some(channel) =
        crate::toolchain_floating::resolve_effective_workspace_channel(root)?
    {
        channel
    } else {
        let manifest = crate::core::read_rust_toolchain_manifest(root)?;
        manifest.channel.ok_or_else(|| {
            SoldrError::Other(format!(
                "soldr ci-test: {} has no pinned [toolchain].channel",
                root.join("rust-toolchain.toml").display()
            ))
        })?
    };
    let include_lint_stages = match invocation.stage {
        None => !invocation.skip_attested_lint,
        Some(CiTestStageGroup::Lint) => true,
        Some(_) => false,
    };
    let include_compile_stage = matches!(invocation.stage, None | Some(CiTestStageGroup::Compile));
    let include_policy_stages = matches!(invocation.stage, None | Some(CiTestStageGroup::Policy));
    let nightly = if include_lint_stages {
        Some(resolve_dylint_plan(root, &host, invocation.explain).await?)
    } else {
        None
    };
    let target_root = cargo_target_root(root)?;
    let stable_target =
        super::canonical_profile::stable_target_dir(root, invocation, &target_root, &target)?;
    let archive_file = (invocation.no_run && include_compile_stage).then(|| {
        target_root
            .join("ci-test")
            .join(format!("{target}-tests.tar.zst"))
            .display()
            .to_string()
    });
    let config = cargo_config_paths(root);
    let rustflags = effective_rustflags();
    let wrapper = wrapper_identity(cache_enabled);
    // Absence is load-bearing: ci-test schedules work, but it does not invent a
    // one-thread Cargo/compiler policy. Explicit values are frozen verbatim.
    let cargo_build_jobs = inherited_limit(crate::core::EnvKey::CargoBuildJobs);
    let soldr_jobs = inherited_limit(crate::core::EnvKey::SoldrJobs);
    // soldr#2885: an unset NEXTEST_TEST_THREADS is measured from CPUs and
    // available memory; an explicit value is frozen verbatim, with a warning
    // when the measurement says it cannot fit.
    let test_admission =
        super::test_admission::resolve(&super::test_admission::AdmissionInputs::from_process());
    if let Some(warning) = &test_admission.warning {
        eprintln!("warning: {warning}");
    }
    let nextest_test_threads = test_admission.effective_test_threads.clone();
    let dylint_trees = nightly.as_ref().map(|plan| {
        let key = canonical_channel(&plan.channel, &host);
        let libraries = target_root.join("dylint").join("libraries").join(&key);
        let analysis = target_root.join("dylint").join("target").join(&key);
        let tests = target_root.join("dylint").join("tests").join(&key);
        (key, libraries, analysis, tests)
    });
    // soldr#2936: the census is taken while the plan is frozen, i.e. before a
    // single stage compiles, so a workspace that is about to link 98 test
    // binaries says so up front rather than after the disk is gone. Reading
    // the filesystem (not `cargo metadata`) keeps it in the same idiom as the
    // manifest and `.cargo/config.toml` reads above, and costs no subprocess.
    let test_target_count = super::test_targets::count_workspace_test_targets(root);
    let test_target_warn_threshold = super::test_targets::warn_threshold();
    let scope_args = invocation.scope.cargo_args();
    let mut stages = Vec::new();
    if dylint_trees.is_some() {
        push_preflight_stages(&mut stages, root, invocation);
    }
    if include_policy_stages {
        push_policy_stages(&mut stages, root, invocation);
    }
    if let Some((ref dylint_key, ref dylint_libraries, _, ref dylint_tests)) = dylint_trees {
        push_compiler_lint_stages(
            &mut stages,
            root,
            invocation,
            &target,
            &scope_args,
            dylint_key,
            dylint_libraries,
            dylint_tests,
            include_policy_stages,
        )?;
    }
    let mut nextest_args = workspace_selection(&invocation.scope);
    nextest_args.extend([
        "--lib".into(),
        "--tests".into(),
        "--target".into(),
        target.clone(),
    ]);
    nextest_args.extend(scope_args.clone());
    if include_compile_stage {
        push_nextest_compile_stage(
            &mut stages,
            root,
            &nextest_args,
            include_lint_stages,
            include_policy_stages,
        );
    }
    push_test_execution_stages(
        &mut stages,
        root,
        invocation,
        &target,
        &scope_args,
        &nextest_args,
        &nextest_test_threads,
    );
    if invocation.no_run && include_compile_stage {
        push_nextest_archive_stage(
            &mut stages,
            root,
            invocation,
            &target,
            &scope_args,
            archive_file.as_deref(),
            include_lint_stages,
        );
    }
    let domains = build_compile_domains(
        &stable_toolchain,
        &host,
        &target,
        &stable_target,
        &rustflags,
        &config,
        &wrapper,
        nightly.as_ref(),
        dylint_trees.as_ref(),
        invocation.no_run,
    );
    let mut compiler_execution_groups = build_compiler_execution_groups(
        include_lint_stages,
        include_compile_stage,
        invocation.no_run,
    );
    if invocation.stage == Some(CiTestStageGroup::Tests) {
        compiler_execution_groups.push(group("nextest", "stable", vec!["nextest".into()]));
    }
    let mut subsumed_steps = build_subsumed_steps(invocation, include_lint_stages);
    let scope = super::canonical_profile::apply(root, invocation, &host, &target, &mut stages)?;
    let (lint_config, _) = crate::cargo_metadata_soldr::lint_config_from(root)?;
    if clippy_pass(&lint_config, root) == ClippyPass::InDylint {
        super::clippy_fold::fold_clippy_stage(
            &mut stages,
            &mut compiler_execution_groups,
            &mut subsumed_steps,
        );
    }
    let dylint_target_trees = match &dylint_trees {
        Some((_, libraries, analysis, tests)) => DylintTargetTrees {
            libraries: libraries.display().to_string(),
            analysis: analysis.display().to_string(),
            tests: tests.display().to_string(),
        },
        None => DylintTargetTrees {
            libraries: String::new(),
            analysis: String::new(),
            tests: String::new(),
        },
    };
    Ok(CiTestPlan {
        schema_version: PLAN_SCHEMA_VERSION,
        command: "ci-test",
        stage: invocation.stage,
        workspace_root: root.display().to_string(),
        workspace_metadata: WorkspaceMetadata {
            manifest_path: root.join("Cargo.toml").display().to_string(),
            lockfile_path: root.join("Cargo.lock").display().to_string(),
            cargo_config: config.clone(),
            fingerprint: workspace_metadata_fingerprint(root, &config)?,
        },
        host_triple: crate::core::TargetSpec::from_stored(&host),
        target_triple: crate::core::TargetSpec::from_stored(&target),
        no_run: invocation.no_run,
        skip_attested_lint: invocation.skip_attested_lint,
        archive_file,
        scope,
        domains,
        stages,
        subsumed_steps,
        cook: CookDecision {
            action: "not-run",
            reason: "ci-test observes Cargo freshness and does not insert a dev-profile warm-up",
        },
        resource_limits: ResourceLimits {
            cargo_build_jobs,
            soldr_jobs,
            nextest_test_threads: Some(nextest_test_threads),
        },
        test_admission,
        test_target_count,
        test_target_warn_threshold,
        dylint_target_trees,
        compiler_execution_groups,
        observability: super::model::Observability {
            freshness_authority: "cargo",
            zccache_counters: "reported by the Soldr child build logs where observable",
            stage_wall_time: "reported after each executed stage",
            stage_bytes: "reported where the child exposes byte counters",
        },
    })
}

/// The policy preflight stages share one upstream barrier (`rustfmt` +
/// `lint-ci` on full plans; root `[]` on `--skip-attested-lint` plans).
/// Keeping this edge list shared with the executor contract prevents the
/// frozen graph and its schedule from silently drifting apart.
pub(super) fn policy_preflight_dependencies(skip_attested_lint: bool) -> &'static [&'static str] {
    if skip_attested_lint {
        &[]
    } else {
        &PREFLIGHT_STAGES
    }
}

#[expect(
    clippy::too_many_arguments,
    reason = "stage builder mirrors frozen plan fields"
)]
fn push_compiler_lint_stages(
    stages: &mut Vec<Stage>,
    root: &Path,
    invocation: &Invocation,
    target: &str,
    scope_args: &[String],
    dylint_key: &str,
    dylint_libraries: &Path,
    dylint_tests: &Path,
    include_policy_stages: bool,
) -> Result<(), SoldrError> {
    let mut clippy = vec!["clippy".into()];
    clippy.extend(workspace_selection(&invocation.scope));
    clippy.extend(["--all-targets".into(), "--target".into(), target.into()]);
    clippy.extend(scope_args.iter().cloned());
    clippy.extend(["--".into(), "-D".into(), "warnings".into()]);
    let clippy_deps: &[&str] = if include_policy_stages {
        &POLICY_STAGES
    } else {
        &PREFLIGHT_STAGES
    };
    stages.push(stage(
        "clippy",
        "stable",
        COMPILER,
        cargo_command(&clippy, &[]),
        clippy_deps,
        root,
    ));
    let lint_root = root.join("dylints/soldr_dylints");
    stages.push(stage(
        DYLINT_LIBRARY_STAGE,
        "dylint-libraries",
        COMPILER,
        cargo_command(
            &[
                "build",
                "--manifest-path",
                "Cargo.toml",
                "--target-dir",
                dylint_libraries.to_string_lossy().as_ref(),
                "--profile",
                "release",
            ],
            &[],
        ),
        &["clippy"],
        &lint_root,
    ));
    let library = dylint_libraries.join("release").join(
        crate::dylint_library_uplift::suffixed_library_filename("soldr_dylints", dylint_key),
    );
    let mut dylint = vec![
        "dylint".into(),
        "--no-build".into(),
        "--lib-path".into(),
        library.display().to_string(),
        "--".into(),
    ];
    dylint.extend(workspace_selection(&invocation.scope));
    dylint.extend(dylint_target_args(root)?);
    dylint.extend(scope_args.iter().cloned());
    stages.push(stage(
        "dylint-workspace",
        "dylint-analysis",
        COMPILER,
        cargo_command(&dylint, &[]),
        &[DYLINT_LIBRARY_STAGE],
        root,
    ));
    if !invocation.no_run {
        stages.push(stage(
            DYLINT_TEST_STAGE,
            "dylint-ui-tests",
            COMPILER,
            cargo_command(
                &[
                    "test",
                    "--manifest-path",
                    "Cargo.toml",
                    "--target-dir",
                    dylint_tests.to_string_lossy().as_ref(),
                ],
                &[],
            ),
            &["dylint-workspace"],
            &lint_root,
        ));
    }
    Ok(())
}

#[derive(Clone, Copy)]
struct StageExecution {
    kind: crate::core::CiTestStage,
    concurrency_group: Option<&'static str>,
    executes_compiler: bool,
}

const PREFLIGHT: StageExecution = StageExecution {
    kind: crate::core::CiTestStage::NonCompiling,
    concurrency_group: Some("preflight"),
    executes_compiler: false,
};
const COMPILER: StageExecution = StageExecution {
    kind: crate::core::CiTestStage::Compiler,
    concurrency_group: None,
    executes_compiler: true,
};
const TEST: StageExecution = StageExecution {
    kind: crate::core::CiTestStage::Test,
    concurrency_group: None,
    executes_compiler: false,
};
const POLICY: StageExecution = StageExecution {
    kind: crate::core::CiTestStage::Policy,
    concurrency_group: Some("policy"),
    executes_compiler: false,
};

fn stage(
    name: &str,
    domain: &'static str,
    execution: StageExecution,
    command: Vec<String>,
    depends_on: &[&str],
    root: &Path,
) -> Stage {
    Stage {
        name: name.into(),
        domain,
        kind: execution.kind,
        command,
        working_directory: root.display().to_string(),
        depends_on: depends_on.iter().map(|value| (*value).into()).collect(),
        concurrency_group: execution.concurrency_group,
        executes_compiler: execution.executes_compiler,
        metrics: super::model::StageMetrics {
            wall_time_ms: None,
            bytes: None,
            zccache_counters: None,
        },
    }
}

fn group(id: &'static str, domain: &'static str, stages: Vec<String>) -> CompilerExecutionGroup {
    CompilerExecutionGroup {
        id,
        domain,
        stages,
        fresh_dirty: "Cargo-reported at execution time",
    }
}

fn cargo_command(fixed: &[impl AsRef<str>], scope: &[String]) -> Vec<String> {
    let mut command = vec!["soldr".into(), "cargo".into()];
    command.extend(fixed.iter().map(|value| value.as_ref().into()));
    command.extend(scope.iter().cloned());
    command
}

fn fmt_scope(scope: &super::model::Scope) -> Vec<String> {
    let mut args = Vec::new();
    for package in &scope.packages {
        args.extend(["--package".into(), package.clone()]);
    }
    args
}

/// Cargo target selectors for the workspace Dylint stage (soldr#4776): the
/// `[workspace.metadata.soldr.lint].dylint_targets` that `soldr lint` and
/// `./push` read, so every Dylint entry point checks the same targets;
/// `--all-targets` when the key is unset.
fn dylint_target_args(root: &Path) -> Result<Vec<String>, SoldrError> {
    let (config, _) = crate::cargo_metadata_soldr::lint_config_from(root)?;
    Ok(match config.dylint_targets {
        Some(targets) => targets
            .iter()
            .map(|target| target.cargo_flag().to_string())
            .collect(),
        None => vec!["--all-targets".into()],
    })
}

fn workspace_selection(scope: &super::model::Scope) -> Vec<String> {
    if scope.packages.is_empty() {
        vec!["--workspace".into()]
    } else {
        Vec::new()
    }
}

/// soldr#3203: the shared resolver, run as Cargo would be from `root`.
fn cargo_target_root(root: &Path) -> Result<PathBuf, SoldrError> {
    let inputs = crate::core::cargo_target_dir::CargoTargetDirInputs::from_process(root, &[]);
    Ok(
        crate::core::cargo_target_dir::resolve_cargo_target_dir(&inputs)
            .unwrap_or_else(|| root.join("target")),
    )
}

fn cargo_config_paths(root: &Path) -> Vec<String> {
    [".cargo/config.toml", ".cargo/config"]
        .into_iter()
        .map(|name| root.join(name))
        .filter(|path| path.is_file())
        .map(|path| path.display().to_string())
        .collect()
}

fn effective_rustflags() -> Option<String> {
    [
        crate::core::EnvKey::CargoEncodedRustflags,
        crate::core::EnvKey::Rustflags,
    ]
    .into_iter()
    .find_map(|name| name.var().ok().filter(|value| !value.is_empty()))
}

fn wrapper_identity(cache_enabled: bool) -> String {
    if !cache_enabled {
        return "disabled".into();
    }
    crate::core::EnvKey::SoldrRustcWrapper
        .var()
        .ok()
        .filter(|value| !value.is_empty())
        .unwrap_or_else(|| "soldr-managed-zccache".into())
}

/// Resolve the nightly from the library declared in workspace metadata.
async fn resolve_dylint_plan(
    root: &Path,
    host: &str,
    explain_only: bool,
) -> Result<crate::dylint_toolchain::DylintToolchainPlan, SoldrError> {
    let (channel, libraries) = match crate::dylint_libraries::toolchain_state(root)? {
        crate::dylint_libraries::LibraryToolchainState::NoLibraries => {
            return Err(SoldrError::Other(format!(
                "soldr ci-test: {} declares no Dylint libraries under \
                 workspace.metadata.dylint.libraries",
                root.join("Cargo.toml").display()
            )));
        }
        crate::dylint_libraries::LibraryToolchainState::InheritRoot { libraries } => {
            let channel = crate::dylint_libraries::inherited_root_channel(root, &libraries)?;
            (channel, libraries)
        }
        crate::dylint_libraries::LibraryToolchainState::Pinned { channel, libraries } => {
            (channel, libraries)
        }
    };
    let library_count = libraries.len();
    // ci-test is deliberately stricter than the `soldr dylint` front door.
    // There, an explicit `+toolchain` or SOLDR_DYLINT_TOOLCHAIN is a developer
    // poking at one lint and is honoured. Here the plan is a frozen,
    // reproducible DAG whose three Dylint compile domains are keyed on the one
    // nightly the lint libraries themselves declare, so an override naming a
    // different nightly would silently key the target trees to a compiler the
    // libraries were not built for. That is a plan-integrity failure, not a
    // preference — so it is refused before the plan is frozen.
    for key in [
        crate::core::EnvKey::SoldrDylintToolchain,
        crate::core::EnvKey::SoldrDylintConfiguredToolchain,
    ] {
        let Some(override_channel) = non_empty_env(key) else {
            continue;
        };
        let key = key.name();
        if canonical_channel(&override_channel, host) != canonical_channel(&channel, host) {
            return Err(SoldrError::Other(format!(
                "soldr ci-test: configured Dylint toolchain {override_channel} ({key}) conflicts with the {library_count} lint libraries resolved to {channel}"
            )));
        }
    }
    let plan = if explain_only {
        crate::dylint_toolchain::resolve_plan_offline(Some(&channel), root).await?
    } else {
        crate::dylint_toolchain::resolve_plan(Some(&channel), root).await?
    };
    if canonical_channel(&plan.channel, host) != canonical_channel(&channel, host) {
        return Err(SoldrError::Other(format!(
            "soldr ci-test: configured Dylint toolchain {} conflicts with the {library_count} lint libraries resolved to {channel}",
            plan.channel
        )));
    }
    Ok(plan)
}

fn non_empty_env(name: crate::core::EnvKey) -> Option<String> {
    name.var().ok().filter(|value| !value.is_empty())
}

fn inherited_limit(name: crate::core::EnvKey) -> Option<String> {
    // Keep even an empty/invalid explicit value. Cargo/the daemon owns
    // validation; treating it as absent would silently change caller intent.
    name.var().ok()
}

fn workspace_metadata_fingerprint(root: &Path, config: &[String]) -> Result<String, SoldrError> {
    let mut hasher = kernal_api::hash::Blake3Hasher::new();
    hasher.update(b"soldr-ci-test-workspace-metadata-v1\0");
    for path in std::iter::once(root.join("Cargo.toml"))
        .chain(std::iter::once(root.join("Cargo.lock")))
        .chain(config.iter().map(PathBuf::from))
    {
        hasher.update(path.display().to_string().as_bytes());
        hasher.update(&[0]);
        match std::fs::read(&path) {
            Ok(contents) => {
                hasher.update(&contents);
            }
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
                hasher.update(b"<missing>");
            }
            Err(error) => {
                return Err(SoldrError::Other(format!(
                    "soldr ci-test: cannot read workspace metadata {}: {error}",
                    path.display()
                )));
            }
        }
        hasher.update(&[0]);
    }
    Ok(hasher.finalize().to_hex())
}

/// The key every Dylint target tree is named by: the host-qualified toolchain
/// cargo-dylint uses for `dylint/target/<toolchain>`. Shared with
/// `dylint_cook_tree::CookTree::channel_segment` so each cook lands in the
/// directory its stage reads (soldr#3042, soldr#3049).
pub(crate) fn canonical_channel(channel: &str, host: &str) -> String {
    if channel.ends_with(host) {
        channel.into()
    } else {
        format!("{channel}-{host}")
    }
}

fn reject_non_host_target(root: &Path) -> Result<(), SoldrError> {
    if let Some(value) = crate::core::EnvKey::CargoBuildTarget
        .get_os()
        .filter(|value| !value.is_empty())
    {
        return Err(SoldrError::Other(format!(
            "soldr ci-test: CARGO_BUILD_TARGET={} creates a non-host compile domain; unset it or use `soldr cargo ...` explicitly",
            PathBuf::from(value).display()
        )));
    }
    for name in [".cargo/config.toml", ".cargo/config"] {
        let path = root.join(name);
        let Ok(contents) = std::fs::read_to_string(&path) else {
            continue;
        };
        let parsed: toml::Value = toml::from_str(&contents).map_err(|error| {
            SoldrError::Other(format!(
                "soldr ci-test: failed to parse {}: {error}",
                path.display()
            ))
        })?;
        if let Some(target) = parsed
            .get("build")
            .and_then(|build| build.get("target"))
            .and_then(toml::Value::as_str)
        {
            return Err(SoldrError::Other(format!(
                "soldr ci-test: {} sets build.target={target:?}, which creates a non-host compile domain; use `soldr cargo ...` explicitly",
                path.display()
            )));
        }
    }
    Ok(())
}

#[cfg(test)]
#[path = "plan_tests.rs"]
mod tests;
