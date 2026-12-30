//! Stage builders and unit/integration partition filters for `soldr ci-test` (soldr#5688).

use super::super::model::{
    CiTestStageGroup, CompileDomain, CompilerExecutionGroup, Invocation, Stage, SubsumedStep,
};
use super::{
    cargo_command, fmt_scope, group, policy_preflight_dependencies, stage, workspace_selection,
    COMPILER, DYLINT_LIBRARY_STAGE, DYLINT_TEST_STAGE, POLICY, TEST,
};
use std::path::{Path, PathBuf};

/// Heavy or process-isolated library tests that keep Nextest's per-test
/// process isolation and timeout budgets (`.config/nextest.toml`, soldr#5688):
/// - real-rustc / SQLite-contention `soldr-daemon` and `remote_build` tests,
/// - global watchdog / daemon maintenance tests,
/// - `soldr-cli` tests that mutate process-global `cwd` (`CwdGuard`) or `PATH`.
///
/// `--stage unit-tests` skips these via libtest `--skip`, and
/// `--stage integration-tests` explicitly includes them via Nextest `-E` so
/// `unit-tests` ∪ `integration-tests` covers 100% of workspace tests.
pub(crate) const HEAVY_LIB_TEST_FILTERS: &[&str] = &[
    "daemon::session_endpoint::tests::session_endpoint_serves_real_compile_via_mux",
    "daemon::session_serve::tests::session_compile_e2e_real_rustc_through_the_bridge",
    "daemon::session_serve::tests::session_client_disconnect_mid_compile_aborts_without_reply",
    "daemon::target_touch_batcher::",
    "daemon::maintenance::tests::",
    "platform::wait::tests::wait_recv_for_registers_and_unregisters_in_lock_watchdog",
    "remote_build::slots::tests::concurrent_cold_slot_acquires_never_fail_with_sqlite_busy",
    "shim_materialize::tests::place_file_order::cross_mount_shims_pass_env_args_and_exit_status_to_the_tool",
    "archive_cmd::tests::",
    "blessed_build::openssl_override::tests::",
    "cargo_front_door::dylint_library_cache_route_tests::",
    "cargo_front_door::dylint_link_ensure_tests::",
    "cargo_front_door::dylint_link_validation_tests::",
    "cargo_front_door::dylint_rustup_home_child_tests::",
    "cargo_front_door::linker_project_config_tests::",
    "dylint_cook_tree::tests::",
    "dylint_driver::tests::",
    "dylint_toolchain::tests::",
    "cwd_guard_tests::",
    "linker_shim::rustc_lld::tests::",
    "multicall::",
    "prepare_cmd::tests::",
    "prepare_env_contract_tests::",
    "prepare_github_env::tests::",
    "toolchain_readiness::tests::",
];

/// Timing-sensitive subprocess modules inside `crates/soldr-cli/tests/guards`
/// that stay in `--stage integration-tests` under Nextest isolation.
pub(crate) const PROCESS_ISOLATED_GUARDS_TEST_FILTERS: &[&str] = &["cli_lint::"];

/// Libtest `--skip <filter>` arguments excluding [`HEAVY_LIB_TEST_FILTERS`]
/// from the fast in-process `--lib --bins` tier.
pub(super) fn unit_lib_bins_skip_args() -> Vec<String> {
    let mut args = Vec::with_capacity(HEAVY_LIB_TEST_FILTERS.len() * 2);
    for filter in HEAVY_LIB_TEST_FILTERS {
        args.push("--skip".into());
        args.push((*filter).into());
    }
    args
}

/// Libtest `--skip <filter>` arguments excluding
/// [`PROCESS_ISOLATED_GUARDS_TEST_FILTERS`] from `unit-guards`.
pub(super) fn unit_guards_skip_args() -> Vec<String> {
    let mut args = Vec::with_capacity(PROCESS_ISOLATED_GUARDS_TEST_FILTERS.len() * 2);
    for filter in PROCESS_ISOLATED_GUARDS_TEST_FILTERS {
        args.push("--skip".into());
        args.push((*filter).into());
    }
    args
}

fn nextest_filter_terms(filters: &[&str]) -> String {
    filters
        .iter()
        // libtest --skip is a substring match. Anchoring the counterpart
        // drops nested names such as dylint_toolchain_readiness::tests::*.
        .map(|filter| format!("test(~{filter})"))
        .collect::<Vec<_>>()
        .join(" | ")
}

/// Exact Nextest `-E` filter expression for `--stage integration-tests`,
/// covering all non-`guards` integration test binaries plus the exact
/// process-isolated `guards` and library tests skipped by `--stage unit-tests`.
pub(in crate::ci_test) fn integration_tests_filter_expr(include_guards: bool) -> String {
    let heavy_clause = nextest_filter_terms(HEAVY_LIB_TEST_FILTERS);
    if include_guards {
        let guards_clause = nextest_filter_terms(PROCESS_ISOLATED_GUARDS_TEST_FILTERS);
        format!(
            "(kind(test) & !binary(guards)) | (binary(guards) & ({guards_clause})) | ((kind(lib) | kind(bin)) & ({heavy_clause}))"
        )
    } else {
        format!("kind(test) | ((kind(lib) | kind(bin)) & ({heavy_clause}))")
    }
}

pub(super) fn push_preflight_stages(stages: &mut Vec<Stage>, root: &Path, invocation: &Invocation) {
    let mut fmt = vec!["fmt".into()];
    if invocation.scope.packages.is_empty() {
        fmt.push("--all".into());
    }
    fmt.extend(fmt_scope(&invocation.scope));
    fmt.extend(["--".into(), "--check".into()]);
    stages.push(stage(
        "rustfmt",
        "stable",
        super::PREFLIGHT,
        cargo_command(&fmt, &[]),
        &[],
        root,
    ));
    stages.push(stage(
        "lint-ci",
        "policy",
        super::PREFLIGHT,
        vec!["soldr".into(), "lint".into(), "--ci-only".into()],
        &[],
        root,
    ));
}

pub(super) fn push_nextest_compile_stage(
    stages: &mut Vec<Stage>,
    root: &Path,
    nextest_args: &[String],
    include_lint_stages: bool,
    include_policy_stages: bool,
) {
    let mut nextest_compile = vec!["nextest".into(), "run".into(), "--no-run".into()];
    nextest_compile.extend(nextest_args.iter().cloned());
    let deps: &[&str] = if include_lint_stages {
        &["clippy"]
    } else if include_policy_stages {
        &super::POLICY_STAGES
    } else {
        &[]
    };
    stages.push(stage(
        "nextest-compile",
        "stable",
        COMPILER,
        cargo_command(&nextest_compile, &[]),
        deps,
        root,
    ));
}

pub(super) fn push_test_execution_stages(
    stages: &mut Vec<Stage>,
    root: &Path,
    invocation: &Invocation,
    target: &str,
    scope_args: &[String],
    nextest_args: &[String],
    nextest_test_threads: &str,
) {
    match invocation.stage {
        None if !invocation.no_run => {
            let mut nextest = vec!["nextest".into(), "run".into(), "--no-fail-fast".into()];
            nextest.extend(nextest_args.iter().cloned());
            nextest.extend(["--test-threads".into(), nextest_test_threads.into()]);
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
        Some(CiTestStageGroup::Tests) => {
            // Nextest builds the selected binaries and runs all partitions in one process.
            let mut args = vec![
                "nextest".into(),
                "run".into(),
                "--profile".into(),
                invocation.nextest_profile.profile_name().into(),
                "--no-fail-fast".into(),
                "--test-threads".into(),
                nextest_test_threads.into(),
            ];
            args.extend(nextest_args.iter().cloned());
            args.extend(invocation.scope.nextest_filter_args());
            stages.push(stage(
                "nextest",
                "stable",
                super::StageExecution {
                    executes_compiler: true,
                    ..TEST
                },
                cargo_command(&args, &[]),
                &[],
                root,
            ));
        }
        Some(CiTestStageGroup::UnitTests) => {
            push_unit_test_stages(
                stages,
                root,
                invocation,
                target,
                scope_args,
                nextest_test_threads,
            );
        }
        Some(CiTestStageGroup::IntegrationTests) => {
            let profile = invocation.nextest_profile.profile_name();
            let filter =
                integration_tests_filter_expr(invocation.scope.include_guards_target(root));
            let mut nextest = vec![
                "nextest".into(),
                "run".into(),
                "--profile".into(),
                profile.into(),
                "--no-fail-fast".into(),
            ];
            nextest.extend(nextest_args.iter().cloned());
            nextest.extend([
                "--test-threads".into(),
                nextest_test_threads.into(),
                "--no-tests=pass".into(),
                "-E".into(),
                filter,
            ]);
            nextest.extend(invocation.scope.nextest_filter_args());
            stages.push(stage(
                "nextest",
                "stable",
                TEST,
                cargo_command(&nextest, &[]),
                &[],
                root,
            ));
        }
        _ => {}
    }
}

pub(super) fn push_nextest_archive_stage(
    stages: &mut Vec<Stage>,
    root: &Path,
    invocation: &Invocation,
    target: &str,
    scope_args: &[String],
    archive_file: Option<&str>,
    include_lint_stages: bool,
) {
    let mut archive = vec!["nextest".into(), "archive".into()];
    archive.extend(workspace_selection(&invocation.scope));
    archive.extend(["--lib".into(), "--tests".into()]);
    archive.extend(["--target".into(), target.into()]);
    archive.extend(scope_args.iter().cloned());
    if let Some(path) = archive_file {
        archive.extend([
            "--archive-file".into(),
            path.into(),
            "--archive-format".into(),
            "tar-zst".into(),
        ]);
    }
    let archive_deps: &[&str] = if include_lint_stages {
        &["nextest-compile", "dylint-workspace"]
    } else {
        &["nextest-compile"]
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

pub(super) fn push_policy_stages(stages: &mut Vec<Stage>, root: &Path, invocation: &Invocation) {
    let dependencies: &[&str] = if invocation.stage == Some(CiTestStageGroup::Policy) {
        &[]
    } else {
        policy_preflight_dependencies(invocation.skip_attested_lint)
    };
    let mut machete_args = vec!["machete"];
    if root.join("_vender").exists() {
        machete_args.extend(["--skip", "./_vender"]);
    }
    for (name, args) in [
        (
            "cargo-deny-bans",
            vec!["deny", "check", "-D", "warnings", "bans"],
        ),
        ("cargo-audit", vec!["audit", "--deny", "unsound"]),
        ("cargo-machete", machete_args),
    ] {
        stages.push(stage(
            name,
            "policy",
            POLICY,
            cargo_command(&args, &[]),
            dependencies,
            root,
        ));
    }
}

#[expect(
    clippy::too_many_arguments,
    reason = "domain table builder mirrors frozen plan fields"
)]
pub(super) fn build_compile_domains(
    stable_toolchain: &str,
    host: &str,
    target: &str,
    stable_target: &Path,
    rustflags: &Option<String>,
    config: &[String],
    wrapper: &str,
    nightly: Option<&crate::dylint_toolchain::DylintToolchainPlan>,
    dylint_trees: Option<&(String, PathBuf, PathBuf, PathBuf)>,
    no_run: bool,
) -> Vec<CompileDomain> {
    let mut domains = vec![CompileDomain {
        id: "stable",
        family: "stable",
        toolchain: stable_toolchain.into(),
        compiler_release: None,
        compiler_commit: None,
        target_triple: crate::core::TargetSpec::from_stored(target),
        target_directory: stable_target.display().to_string(),
        profile: "test",
        rustflags: rustflags.clone(),
        cargo_config: config.to_vec(),
        wrapper_identity: wrapper.into(),
    }];
    if let (Some(nightly), Some((_, dylint_libraries, dylint_analysis, dylint_tests))) =
        (nightly, dylint_trees)
    {
        domains.extend([
            CompileDomain {
                id: "dylint-libraries",
                family: "dylint-nightly",
                toolchain: nightly.channel.clone(),
                compiler_release: Some(nightly.compiler_release.clone()),
                compiler_commit: Some(nightly.compiler_commit.clone()),
                target_triple: crate::core::TargetSpec::from_stored(host),
                target_directory: dylint_libraries.display().to_string(),
                profile: "release",
                rustflags: rustflags.clone(),
                cargo_config: config.to_vec(),
                wrapper_identity: wrapper.into(),
            },
            CompileDomain {
                id: "dylint-analysis",
                family: "dylint-nightly",
                toolchain: nightly.channel.clone(),
                compiler_release: Some(nightly.compiler_release.clone()),
                compiler_commit: Some(nightly.compiler_commit.clone()),
                target_triple: crate::core::TargetSpec::from_stored(host),
                target_directory: dylint_analysis.display().to_string(),
                profile: "dev/check",
                rustflags: rustflags.clone(),
                cargo_config: config.to_vec(),
                wrapper_identity: wrapper.into(),
            },
        ]);
        if !no_run {
            domains.push(CompileDomain {
                id: "dylint-ui-tests",
                family: "dylint-nightly",
                toolchain: nightly.channel.clone(),
                compiler_release: Some(nightly.compiler_release.clone()),
                compiler_commit: Some(nightly.compiler_commit.clone()),
                target_triple: crate::core::TargetSpec::from_stored(host),
                target_directory: dylint_tests.display().to_string(),
                profile: "test",
                rustflags: rustflags.clone(),
                cargo_config: config.to_vec(),
                wrapper_identity: wrapper.into(),
            });
        }
    }
    domains
}

pub(super) fn build_compiler_execution_groups(
    include_lint_stages: bool,
    include_compile_stage: bool,
    no_run: bool,
) -> Vec<CompilerExecutionGroup> {
    let mut groups = Vec::new();
    if include_lint_stages {
        groups.extend([
            group("stable-clippy", "stable", vec!["clippy".into()]),
            group(
                "dylint-libraries",
                "dylint-libraries",
                vec![DYLINT_LIBRARY_STAGE.into()],
            ),
            group(
                "dylint-workspace",
                "dylint-analysis",
                vec!["dylint-workspace".into()],
            ),
        ]);
        if !no_run {
            groups.push(group(
                "dylint-ui-tests",
                "dylint-ui-tests",
                vec![DYLINT_TEST_STAGE.into()],
            ));
        }
    }
    if include_compile_stage {
        groups.push(group(
            "nextest-compile",
            "stable",
            vec!["nextest-compile".into()],
        ));
        if no_run {
            groups.push(group(
                "nextest-archive",
                "stable",
                vec!["nextest-archive".into()],
            ));
        }
    }
    groups
}

pub(super) fn build_subsumed_steps(
    invocation: &Invocation,
    include_lint_stages: bool,
) -> Vec<SubsumedStep> {
    if include_lint_stages {
        vec![SubsumedStep {
            name: "cargo check",
            subsumed_by: "clippy",
            reason: "clippy covers the selected workspace/all-targets target scope",
        }]
    } else if invocation.stage.is_none() && invocation.skip_attested_lint {
        vec![SubsumedStep {
            name: "rustfmt, lint-ci, clippy, dylint",
            subsumed_by: "attested-lint",
            reason: "already verified by owner attestation or hosted Lint (--skip-attested-lint)",
        }]
    } else {
        Vec::new()
    }
}

fn push_unit_test_stages(
    stages: &mut Vec<Stage>,
    root: &Path,
    invocation: &Invocation,
    target: &str,
    scope_args: &[String],
    nextest_test_threads: &str,
) {
    let compact_ci = invocation.nextest_profile.is_ci();
    let mut unit_lib_bins = vec!["test".into()];
    unit_lib_bins.extend(workspace_selection(&invocation.scope));
    unit_lib_bins.extend([
        "--lib".into(),
        "--bins".into(),
        "--target".into(),
        target.into(),
    ]);
    unit_lib_bins.extend(scope_args.iter().cloned());
    unit_lib_bins.push("--no-fail-fast".into());
    unit_lib_bins.push("--".into());
    unit_lib_bins.push(format!("--test-threads={nextest_test_threads}"));
    if compact_ci {
        unit_lib_bins.push("--quiet".into());
    }
    unit_lib_bins.extend(unit_lib_bins_skip_args());
    unit_lib_bins.extend(invocation.scope.test_names.iter().cloned());
    unit_lib_bins.extend(invocation.scope.passthrough.iter().cloned());
    stages.push(stage(
        "unit-lib-bins",
        "stable",
        TEST,
        cargo_command(&unit_lib_bins, &[]),
        &[],
        root,
    ));

    if invocation.scope.include_guards_target(root) {
        let mut unit_guards = vec![
            "test".into(),
            "--package".into(),
            "soldr-cli".into(),
            "--test".into(),
            "guards".into(),
            "--target".into(),
            target.into(),
        ];
        unit_guards.extend(invocation.scope.feature_args());
        unit_guards.push("--no-fail-fast".into());
        unit_guards.push("--".into());
        unit_guards.push(format!("--test-threads={nextest_test_threads}"));
        if compact_ci {
            unit_guards.push("--quiet".into());
        }
        unit_guards.extend(unit_guards_skip_args());
        unit_guards.extend(invocation.scope.test_names.iter().cloned());
        unit_guards.extend(invocation.scope.passthrough.iter().cloned());
        stages.push(stage(
            "unit-guards",
            "stable",
            TEST,
            cargo_command(&unit_guards, &[]),
            &[],
            root,
        ));
    }
}
