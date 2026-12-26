use super::model::{
    CiTestPlan, CompileDomain, CompilerExecutionGroup, CookDecision, DylintTargetTrees, Invocation,
    ResourceLimits, Stage, SubsumedStep, WorkspaceMetadata, PLAN_SCHEMA_VERSION,
};
use crate::core::{SoldrError, TargetTriple};
use std::path::{Path, PathBuf};

const DYLINT_LIBRARY_STAGE: &str = "dylint-library-soldr_dylints";
const DYLINT_COOK_STAGE: &str = "dylint-cook-soldr_dylints";
const DYLINT_TEST_STAGE: &str = "dylint-test-soldr_dylints";

pub(crate) async fn freeze(
    invocation: &Invocation,
    cache_enabled: bool,
) -> Result<CiTestPlan, SoldrError> {
    let cwd = std::env::current_dir()?;
    let root = crate::cook::resolve_manifest_dir(&cwd)?;
    freeze_in(&root, invocation, cache_enabled).await
}

#[expect(clippy::too_many_lines, reason = "baseline, zackees/ci.yml#229")]
async fn freeze_in(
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
    let manifest = crate::core::read_rust_toolchain_manifest(root)?;
    let stable_toolchain = manifest.channel.ok_or_else(|| {
        SoldrError::Other(format!(
            "soldr ci-test: {} has no pinned [toolchain].channel",
            root.join("rust-toolchain.toml").display()
        ))
    })?;
    let nightly = if invocation.skip_attested_lint {
        None
    } else {
        Some(resolve_dylint_plan(root, &host).await?)
    };
    let target_root = cargo_target_root(root)?;
    let stable_target =
        super::canonical_profile::stable_target_dir(root, invocation, &target_root, &target)?;
    let archive_file = invocation.no_run.then(|| {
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
    if let Some((ref dylint_key, ref dylint_libraries, _, ref dylint_tests)) = dylint_trees {
        let mut fmt = vec!["fmt".into()];
        if invocation.scope.packages.is_empty() {
            fmt.push("--all".into());
        }
        fmt.extend(fmt_scope(&invocation.scope));
        fmt.extend(["--".into(), "--check".into()]);
        stages.push(stage(
            "rustfmt",
            "stable",
            PREFLIGHT,
            cargo_command(&fmt, &[]),
            &[],
            root,
        ));
        stages.push(stage(
            "lint-ci",
            "policy",
            PREFLIGHT,
            vec!["soldr".into(), "lint".into()],
            &[],
            root,
        ));
        let mut clippy = vec!["clippy".into()];
        clippy.extend(workspace_selection(&invocation.scope));
        clippy.extend(["--all-targets".into(), "--target".into(), target.clone()]);
        clippy.extend(scope_args.clone());
        clippy.extend(["--".into(), "-D".into(), "warnings".into()]);
        stages.push(stage(
            "clippy",
            "stable",
            COMPILER,
            cargo_command(&clippy, &[]),
            &["rustfmt", "lint-ci"],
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
        // Pre-compile the UI tests' dependencies before Nextest runs (soldr#3460).
        let workspace_dependency = if invocation.no_run {
            DYLINT_LIBRARY_STAGE
        } else {
            stages.push(stage(
                DYLINT_COOK_STAGE,
                "dylint-ui-tests",
                COMPILER,
                dylint_tests_cook_command(&target_root),
                &[DYLINT_LIBRARY_STAGE],
                &lint_root,
            ));
            DYLINT_COOK_STAGE
        };
        // Dylint 6.6 discovers packages in a hashed directory. Point it at
        // the exact library our separate, nightly-keyed build just produced.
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
        dylint.extend(scope_args.clone());
        stages.push(stage(
            "dylint-workspace",
            "dylint-analysis",
            COMPILER,
            cargo_command(&dylint, &[]),
            &[workspace_dependency],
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
    }
    let mut nextest_args = workspace_selection(&invocation.scope);
    nextest_args.extend([
        "--lib".into(),
        "--tests".into(),
        "--target".into(),
        target.clone(),
    ]);
    nextest_args.extend(scope_args.clone());
    // Compile the selected test binaries before executing or archiving them.
    // soldr#5437: do not pass `--test-threads` to `--no-run` (nextest warns
    // `ignoring --test-threads because --no-run was specified`).
    let mut nextest_compile = vec!["nextest".into(), "run".into(), "--no-run".into()];
    nextest_compile.extend(nextest_args.clone());
    let nextest_compile_deps: &[&str] = if invocation.skip_attested_lint {
        &[]
    } else {
        &["clippy"]
    };
    stages.push(stage(
        "nextest-compile",
        "stable",
        COMPILER,
        cargo_command(&nextest_compile, &[]),
        nextest_compile_deps,
        root,
    ));
    // soldr#3100: one red test must not hide the rest of the suite. Nextest's
    // default fail-fast stopped scheduling after the first failure, so a red
    // run reported only the tests executed until then. The run stage keeps
    // going; it still exits non-zero when any test failed. `--no-run` makes
    // `--no-fail-fast` and `--test-threads` meaningless on the compile stage,
    // so they belong only on the run stage.
    if !invocation.no_run {
        let mut nextest = vec!["nextest".into(), "run".into(), "--no-fail-fast".into()];
        nextest.extend(nextest_args);
        nextest.extend(["--test-threads".into(), nextest_test_threads.clone()]);
        nextest.extend(invocation.scope.nextest_filter_args());
        stages.push(stage(
            "nextest",
            "stable",
            TEST,
            cargo_command(&nextest, &[]),
            &["nextest-compile"],
            root,
        ));
    }
    let tail_dependencies = tail_join_dependencies(DYLINT_TEST_STAGE);
    if invocation.no_run {
        let mut archive = vec!["nextest".into(), "archive".into()];
        archive.extend(workspace_selection(&invocation.scope));
        archive.extend(["--lib".into(), "--tests".into()]);
        archive.extend(["--target".into(), target.clone()]);
        archive.extend(scope_args.clone());
        archive.extend([
            "--archive-file".into(),
            archive_file.clone().expect("no-run has archive path"),
            "--archive-format".into(),
            "tar-zst".into(),
        ]);
        let archive_deps: &[&str] = if invocation.skip_attested_lint {
            &["nextest-compile"]
        } else {
            &["nextest-compile", "dylint-workspace"]
        };
        stages.push(stage(
            "nextest-archive",
            "stable",
            COMPILER,
            cargo_command(&archive, &[]),
            archive_deps,
            root,
        ));
    }
    for (name, args) in [
        (
            "cargo-deny-bans",
            vec!["deny", "check", "-D", "warnings", "bans"],
        ),
        ("cargo-audit", vec!["audit", "--deny", "unsound"]),
        // The vendored zccache workspace runs its own dependency checks upstream.
        (
            "cargo-machete",
            vec!["machete", "--skip", "./_vender/zccache"],
        ),
    ] {
        let dependencies: &[&str] = if invocation.no_run {
            &["nextest-archive"]
        } else if invocation.skip_attested_lint {
            &["nextest"]
        } else {
            &tail_dependencies
        };
        stages.push(stage(
            name,
            "policy",
            POLICY,
            cargo_command(&args, &[]),
            dependencies,
            root,
        ));
    }
    let mut domains = vec![CompileDomain {
        id: "stable",
        family: "stable",
        toolchain: stable_toolchain.clone(),
        compiler_release: None,
        compiler_commit: None,
        target_triple: crate::core::TargetSpec::from_stored(&target),
        target_directory: stable_target.display().to_string(),
        profile: "test",
        rustflags: rustflags.clone(),
        cargo_config: config.clone(),
        wrapper_identity: wrapper.clone(),
    }];
    if let (Some(nightly), Some((_, dylint_libraries, dylint_analysis, dylint_tests))) =
        (&nightly, &dylint_trees)
    {
        domains.extend([
            CompileDomain {
                id: "dylint-libraries",
                family: "dylint-nightly",
                toolchain: nightly.channel.clone(),
                compiler_release: Some(nightly.compiler_release.clone()),
                compiler_commit: Some(nightly.compiler_commit.clone()),
                target_triple: crate::core::TargetSpec::from_stored(&host),
                target_directory: dylint_libraries.display().to_string(),
                profile: "release",
                rustflags: rustflags.clone(),
                cargo_config: config.clone(),
                wrapper_identity: wrapper.clone(),
            },
            CompileDomain {
                id: "dylint-analysis",
                family: "dylint-nightly",
                toolchain: nightly.channel.clone(),
                compiler_release: Some(nightly.compiler_release.clone()),
                compiler_commit: Some(nightly.compiler_commit.clone()),
                target_triple: crate::core::TargetSpec::from_stored(&host),
                target_directory: dylint_analysis.display().to_string(),
                profile: "dev/check",
                rustflags: rustflags.clone(),
                cargo_config: config.clone(),
                wrapper_identity: wrapper.clone(),
            },
        ]);
        if !invocation.no_run {
            domains.push(CompileDomain {
                id: "dylint-ui-tests",
                family: "dylint-nightly",
                toolchain: nightly.channel.clone(),
                compiler_release: Some(nightly.compiler_release.clone()),
                compiler_commit: Some(nightly.compiler_commit.clone()),
                target_triple: crate::core::TargetSpec::from_stored(&host),
                target_directory: dylint_tests.display().to_string(),
                profile: "test",
                rustflags: rustflags.clone(),
                cargo_config: config.clone(),
                wrapper_identity: wrapper.clone(),
            });
        }
    }
    let mut compiler_execution_groups = Vec::new();
    if !invocation.skip_attested_lint {
        compiler_execution_groups.extend([
            group("stable-clippy", "stable", vec!["clippy".into()]),
            group(
                "dylint-libraries",
                "dylint-libraries",
                vec![DYLINT_LIBRARY_STAGE.into()],
            ),
        ]);
        if !invocation.no_run {
            compiler_execution_groups.push(group(
                "dylint-ui-test-cook",
                "dylint-ui-tests",
                vec![DYLINT_COOK_STAGE.into()],
            ));
        }
        compiler_execution_groups.push(group(
            "dylint-workspace",
            "dylint-analysis",
            vec!["dylint-workspace".into()],
        ));
        if !invocation.no_run {
            compiler_execution_groups.push(group(
                "dylint-ui-tests",
                "dylint-ui-tests",
                vec![DYLINT_TEST_STAGE.into()],
            ));
        }
    }
    compiler_execution_groups.push(group(
        "nextest-compile",
        "stable",
        vec!["nextest-compile".into()],
    ));
    if invocation.no_run {
        compiler_execution_groups.push(group(
            "nextest-archive",
            "stable",
            vec!["nextest-archive".into()],
        ));
    }
    let subsumed_steps = if invocation.skip_attested_lint {
        vec![SubsumedStep {
            name: "rustfmt, lint-ci, clippy, dylint",
            subsumed_by: "attested-lint",
            reason: "already verified by owner attestation or hosted Lint (--skip-attested-lint)",
        }]
    } else {
        vec![SubsumedStep {
            name: "cargo check",
            subsumed_by: "clippy",
            reason: "clippy covers the selected workspace/all-targets target scope",
        }]
    };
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
        scope: super::canonical_profile::apply(root, invocation, &host, &target, &mut stages)?,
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

/// The post-validation tail has one join and four independent consumers.
/// Keeping this edge list shared with the executor prevents the frozen graph
/// and its optimized schedule from silently drifting apart.
pub(super) fn tail_join_dependencies(last_dylint_ui_test: &str) -> [&str; 2] {
    ["nextest", last_dylint_ui_test]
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

/// `soldr dylint cook --tree tests` for one lint crate, run from that crate's
/// directory. `--target-root` points at the repository's target root because
/// `dylints/<lint>/target` must stay empty
/// (`.github/scripts/verify_dylint_target_dirs.py`); the cook derives the same
/// nightly-keyed `dylint/tests/<key>` tree the UI-test stages build into.
fn dylint_tests_cook_command(target_root: &Path) -> Vec<String> {
    vec![
        "soldr".into(),
        "dylint".into(),
        "cook".into(),
        "--tree".into(),
        "tests".into(),
        "--tests".into(),
        "--target-root".into(),
        target_root.display().to_string(),
        "--json".into(),
    ]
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
        return "disabled (--no-cache)".into();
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
    let plan = crate::dylint_toolchain::resolve_plan(Some(&channel), root).await?;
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
mod tests {
    use super::*;

    #[test]
    fn canonical_channel_adds_the_host_once() {
        assert_eq!(
            canonical_channel("nightly-2026-05-28", "x86_64-unknown-linux-gnu"),
            "nightly-2026-05-28-x86_64-unknown-linux-gnu"
        );
        assert_eq!(
            canonical_channel(
                "nightly-2026-05-28-x86_64-unknown-linux-gnu",
                "x86_64-unknown-linux-gnu"
            ),
            "nightly-2026-05-28-x86_64-unknown-linux-gnu"
        );
    }

    #[test]
    fn post_validation_tail_has_one_shared_join() {
        assert_eq!(
            tail_join_dependencies("dylint-test-final"),
            ["nextest", "dylint-test-final"]
        );
    }

    /// soldr#4776: the ci-test Dylint stage checks the targets the manifest
    /// declares, the same key `soldr lint` and `./push` read.
    #[test]
    fn dylint_stage_targets_follow_the_manifest() {
        // The nextest wrapper gives each test a private TMPDIR.
        let dir = std::env::temp_dir().join(format!("dylint-scope-{}", std::process::id()));
        std::fs::create_dir_all(&dir).expect("temp dir");
        let manifest = dir.join("Cargo.toml");
        std::fs::write(&manifest, "[workspace]\nmembers = []\n").expect("write manifest");
        assert_eq!(
            dylint_target_args(&dir).expect("default scope"),
            ["--all-targets"]
        );
        std::fs::write(
            &manifest,
            "[workspace]\nmembers = []\n\n[workspace.metadata.soldr.lint]\n\
             dylint_targets = [\"lib\", \"bins\"]\n",
        )
        .expect("write manifest");
        assert_eq!(
            dylint_target_args(&dir).expect("declared scope"),
            ["--lib", "--bins"]
        );
    }

    #[test]
    fn this_workspace_dylints_only_libraries_and_binaries() {
        let dir = std::env::temp_dir().join(format!("dylint-workspace-{}", std::process::id()));
        std::fs::create_dir_all(&dir).expect("temp dir");
        std::fs::write(
            dir.join("Cargo.toml"),
            include_str!("../../../../Cargo.toml"),
        )
        .expect("write workspace manifest");
        let args = dylint_target_args(&dir).expect("workspace scope");
        let _ = std::fs::remove_dir_all(&dir);
        assert_eq!(args, ["--lib", "--bins"]);
    }

    #[test]
    fn skip_attested_lint_plan_promotes_nextest_compile_to_root_and_preserves_policy_tail() {
        let dir = kernal_api::fs::TemporaryDirectory::new().expect("temp workspace");
        std::fs::write(dir.path().join("Cargo.toml"), "[workspace]\nmembers = []\n")
            .expect("write Cargo.toml");
        std::fs::write(dir.path().join("Cargo.lock"), "version = 4\n").expect("write Cargo.lock");
        std::fs::write(
            dir.path().join("rust-toolchain.toml"),
            "[toolchain]\nchannel = \"1.100.1\"\n",
        )
        .expect("write rust-toolchain.toml");

        let runtime = kernal_api::rt::tokio::runtime::Runtime::new().expect("tokio runtime");
        let invocation = Invocation {
            explain: true,
            format: super::super::model::OutputFormat::Json,
            scope: super::super::model::Scope::default(),
            requested_target: None,
            no_run: false,
            skip_attested_lint: true,
        };
        let plan = runtime
            .block_on(freeze_in(dir.path(), &invocation, true))
            .expect("freeze --skip-attested-lint plan");
        super::super::executor_contract::validate_executor_contract(&plan)
            .expect("executor contract accepts --skip-attested-lint plan");
        let names: Vec<&str> = plan.stages.iter().map(|s| s.name.as_str()).collect();
        assert_eq!(
            names,
            [
                "nextest-compile",
                "nextest",
                "cargo-deny-bans",
                "cargo-audit",
                "cargo-machete",
            ]
        );
        assert!(plan.stages[0].depends_on.is_empty());
        assert_eq!(plan.stages[1].depends_on, ["nextest-compile"]);
        for policy in &plan.stages[2..] {
            assert_eq!(policy.depends_on, ["nextest"]);
        }
        assert_eq!(
            plan.domains.iter().map(|d| d.id).collect::<Vec<_>>(),
            ["stable"]
        );

        let no_run_invocation = Invocation {
            no_run: true,
            ..invocation
        };
        let no_run_plan = runtime
            .block_on(freeze_in(dir.path(), &no_run_invocation, true))
            .expect("freeze --no-run --skip-attested-lint plan");
        super::super::executor_contract::validate_executor_contract(&no_run_plan)
            .expect("executor contract accepts --no-run --skip-attested-lint plan");
        let names: Vec<&str> = no_run_plan.stages.iter().map(|s| s.name.as_str()).collect();
        assert_eq!(
            names,
            [
                "nextest-compile",
                "nextest-archive",
                "cargo-deny-bans",
                "cargo-audit",
                "cargo-machete",
            ]
        );
        assert!(no_run_plan.stages[0].depends_on.is_empty());
        assert_eq!(no_run_plan.stages[1].depends_on, ["nextest-compile"]);
        for policy in &no_run_plan.stages[2..] {
            assert_eq!(policy.depends_on, ["nextest-archive"]);
        }
    }
}
