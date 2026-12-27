use super::*;
use std::collections::BTreeMap;

fn test_stage(name: &str) -> Stage {
    Stage {
        name: name.into(),
        domain: "policy",
        kind: crate::core::CiTestStage::Test,
        command: Vec::new(),
        working_directory: String::new(),
        depends_on: Vec::new(),
        concurrency_group: Some("test"),
        executes_compiler: false,
        metrics: super::super::model::StageMetrics {
            wall_time_ms: None,
            bytes: None,
            zccache_counters: None,
        },
    }
}

fn shell_child(script: &str, fixture_dir: Option<&std::path::Path>) -> Child {
    let mut command = Command::new("sh");
    command.args(["-c", script]);
    if let Some(directory) = fixture_dir {
        command.env_key(crate::core::EnvKey::FixtureDir, directory);
    }
    crate::cargo_front_door::configure_cargo_child_for_timeout(&mut command);
    command
        .env_key(crate::core::EnvKey::SoldrInternalInheritProcessGroup, "1")
        .spawn()
        .expect("spawn process fixture")
}

fn posix_fixture_available() -> bool {
    crate::platform::host::facts::os() != crate::platform::host::facts::HostOs::Windows
}

struct ScriptSpawner<'a> {
    directory: &'a std::path::Path,
    scripts: BTreeMap<String, String>,
}

impl StageSpawner for ScriptSpawner<'_> {
    fn spawn_stage(&self, stage: &Stage) -> Result<Child, SoldrError> {
        let script = self.scripts.get(&stage.name).ok_or_else(|| {
            SoldrError::Other(format!("missing fixture script for {}", stage.name))
        })?;
        if script == "__spawn_error__" {
            return Err(SoldrError::Other(format!(
                "fixture spawn failure for {}",
                stage.name
            )));
        }
        Ok(shell_child(script, Some(self.directory)))
    }

    async fn audit_finding_blocks(&self, _stage: &Stage) -> bool {
        !self.scripts.contains_key(AUDIT_REPORT_ONLY)
    }
}

/// Fixture key marking the soldr#3785 report-only audit decision.
const AUDIT_REPORT_ONLY: &str = "__audit_report_only__";

struct NoopVerifier;

impl DylintBranchVerifier for NoopVerifier {
    fn libraries_complete(&self) -> Result<(), SoldrError> {
        Ok(())
    }

    fn analysis_complete(&self) -> Result<(), SoldrError> {
        Ok(())
    }

    fn ui_tests_complete(&self) -> Result<(), SoldrError> {
        Ok(())
    }
}

fn fixture_branch(ui_tests: &[Stage]) -> DylintBranch<'_> {
    DylintBranch::new(ui_tests.iter().collect()).expect("fixture Dylint branch")
}

fn fixture_compile_branch<'a>(libraries: &'a [Stage], workspace: &'a Stage) -> DylintBranch<'a> {
    DylintBranch::compilation(libraries.iter().collect(), workspace)
        .expect("fixture Dylint compilation branch")
}

#[test]
fn nonzero_stage_code_stops_the_dag() {
    assert_eq!(failure_code(0), None);
    assert_eq!(failure_code(73), Some(73));
}

#[test]
fn tail_dependency_validation_pins_every_stage_to_the_shared_join() {
    let last_ui = "dylint-test-final";
    let dependencies = ["nextest", last_ui];
    let mut stages = [
        test_stage("cargo-deny-bans"),
        test_stage("cargo-audit"),
        test_stage("cargo-machete"),
    ];
    for stage in &mut stages {
        stage.depends_on = dependencies.iter().map(|value| (*value).into()).collect();
    }

    validate_tail_dependencies(&stages, last_ui).expect("shared join is valid");

    stages[1].depends_on = vec!["cargo-deny-bans".into()];
    let error = validate_tail_dependencies(&stages, last_ui)
        .expect_err("the historical serial policy edge must be rejected");
    assert!(error.to_string().contains("cargo-audit"), "{error}");
}

#[test]
fn dylint_tool_path_keeps_the_exact_toolchain_path() {
    let tool_bin = PathBuf::from("managed-dylint-bin");
    let nightly_bin = PathBuf::from("exact-nightly-bin");
    let mut command = Command::new("unused");
    command.env_key(
        crate::core::EnvKey::Path,
        std::env::join_paths([nightly_bin.as_path()]).expect("nightly path"),
    );

    prepend_command_path(&mut command, std::slice::from_ref(&tool_bin)).unwrap();

    let path = command
        .get_envs()
        .find(|(key, _)| *key == std::ffi::OsStr::new("PATH"))
        .and_then(|(_, value)| value)
        .expect("configured path");
    let entries: Vec<_> = std::env::split_paths(path).collect();
    assert_eq!(entries, [tool_bin, nightly_bin]);
}

#[test]
fn stage_children_cannot_checkpoint_the_shared_ci_test_daemon() {
    let mut command = Command::new("unused");
    command.env_key(crate::core::EnvKey::SoldrCacheLifecycle, "command");
    command.env_key(crate::core::EnvKey::SoldrCacheShutdownTimeoutSecs, "30");

    configure_stage_cache_lifecycle(&mut command);

    let lifecycle = command
        .get_envs()
        .find(|(key, _)| {
            *key == std::ffi::OsStr::new(crate::zccache::SOLDR_CACHE_LIFECYCLE_ENV_VAR)
        })
        .and_then(|(_, value)| value);
    assert_eq!(lifecycle, Some(std::ffi::OsStr::new("job")));
    assert!(command.get_envs().any(|(key, value)| {
        key == std::ffi::OsStr::new(crate::zccache::SOLDR_CACHE_SHUTDOWN_TIMEOUT_SECS_ENV_VAR)
            && value.is_none()
    }));
}

#[test]
fn unset_job_limits_are_not_stamped_on_stage_children() {
    let mut command = Command::new("unused");

    apply_stage_resource_limits(&mut command, None, None);

    assert!(!command.get_envs().any(|(key, _)| {
        key == std::ffi::OsStr::new("CARGO_BUILD_JOBS") || key == std::ffi::OsStr::new("SOLDR_JOBS")
    }));
}

#[test]
fn explicit_job_limits_are_stamped_without_normalization() {
    let mut command = Command::new("unused");

    apply_stage_resource_limits(&mut command, Some("02"), Some("7"));

    let env: BTreeMap<_, _> = command
        .get_envs()
        .filter_map(|(key, value)| value.map(|value| (key.to_owned(), value.to_owned())))
        .collect();
    assert_eq!(
        env.get(std::ffi::OsStr::new("CARGO_BUILD_JOBS")),
        Some(&std::ffi::OsString::from("02"))
    );
    assert_eq!(
        env.get(std::ffi::OsStr::new("SOLDR_JOBS")),
        Some(&std::ffi::OsString::from("7"))
    );
}

#[test]
fn nextest_execution_injects_the_cargo_restoring_test_runner() {
    let directory = kernal_api::fs::TemporaryDirectory::new().unwrap();
    let runner = directory.path().join("soldr-ci-test-runner");
    std::fs::write(&runner, b"runner").unwrap();
    let mut command = Command::new("unused");

    configure_nextest_test_cargo_runner(
        &mut command,
        &test_stage("nextest"),
        "x86_64-unknown-linux-gnu",
        Some(&runner),
    )
    .unwrap();

    assert!(command.get_envs().any(|(key, value)| {
        key == std::ffi::OsStr::new("CARGO_TARGET_X86_64_UNKNOWN_LINUX_GNU_RUNNER")
            && value == Some(runner.as_os_str())
    }));
}

#[test]
fn only_nextest_execution_receives_the_memory_admission_controls() {
    let directory = kernal_api::fs::TemporaryDirectory::new().unwrap();
    let admission = super::super::test_pressure::NextestAdmission::new(
        directory.path(),
        super::super::test_admission::resolve(
            &super::super::test_admission::AdmissionInputs::from_process(),
        ),
    );
    let admission_keys = |stage: &str| -> Vec<String> {
        let mut command = Command::new("unused");
        configure_nextest_admission(&mut command, &test_stage(stage), &admission);
        command
            .get_envs()
            .map(|(key, _)| key.to_string_lossy().into_owned())
            .collect()
    };
    let execution = admission_keys("nextest");
    for key in [
        super::super::test_pressure::ADMISSION_DIR_ENV.name(),
        super::super::test_pressure::SUMMARY_ENV.name(),
        super::super::test_pressure::CEILING_ENV.name(),
    ] {
        assert!(
            execution.iter().any(|seen| seen == key),
            "{key}: {execution:?}"
        );
    }
    for stage in ["nextest-compile", "dylint-test-soldr_dylints"] {
        assert!(
            admission_keys(stage).is_empty(),
            "{stage} must not be gated"
        );
    }
}

#[test]
fn cargo_restoring_runner_is_not_injected_into_nextest_compilation() {
    let directory = kernal_api::fs::TemporaryDirectory::new().unwrap();
    let runner = directory.path().join("soldr-ci-test-runner");
    std::fs::write(&runner, b"runner").unwrap();
    let mut command = Command::new("unused");

    configure_nextest_test_cargo_runner(
        &mut command,
        &test_stage("nextest-compile"),
        "x86_64-unknown-linux-gnu",
        Some(&runner),
    )
    .unwrap();

    assert!(!command
        .get_envs()
        .any(|(key, _)| key.to_string_lossy().ends_with("_RUNNER")));
}

#[kernal_api::rt::tokio::test(crate = "kernal_api::rt::tokio")]
async fn parallel_failure_cancels_the_sibling_process_tree() {
    if !posix_fixture_available() {
        // The fixture uses the POSIX shell. Windows process-tree
        // cancellation is covered by soldr-platform's native tests.
        return;
    }

    let failed = test_stage("failed");
    let sibling = test_stage("sibling");
    let started = std::time::Instant::now();
    let mut children = vec![
        (&failed, shell_child("exit 73", None)),
        (&sibling, shell_child("sleep 30", None)),
    ];

    let spawner = ScriptSpawner {
        directory: std::path::Path::new("."),
        scripts: BTreeMap::new(),
    };
    assert_eq!(wait_parallel(&spawner, &mut children).await.unwrap(), 73);
    assert!(
        started.elapsed() < Duration::from_secs(5),
        "the sibling process tree was not canceled promptly"
    );
}

/// RED for soldr#3024: after the Nextest + Dylint join, the independent policy
/// tools must all enter the tail before any one can finish.
#[kernal_api::rt::tokio::test(crate = "kernal_api::rt::tokio")]
async fn policy_tail_really_overlaps() {
    if !posix_fixture_available() {
        return;
    }
    let directory = kernal_api::fs::TemporaryDirectory::new().expect("barrier directory");
    let stages = [
        test_stage("cargo-deny-bans"),
        test_stage("cargo-audit"),
        test_stage("cargo-machete"),
    ];
    let scripts = stages
        .iter()
        .map(|stage| {
            let marker = format!("{}-started", stage.name);
            let peers = stages
                .iter()
                .map(|peer| format!("[ -f \"$FIXTURE_DIR/{}-started\" ]", peer.name))
                .collect::<Vec<_>>()
                .join(" && ");
            (
                stage.name.clone(),
                format!(
                    "touch \"$FIXTURE_DIR/{marker}\"; i=0; while [ \"$i\" -lt 100 ]; do {peers} && exit 0; i=$((i + 1)); sleep 0.02; done; exit 73"
                ),
            )
        })
        .collect();
    let spawner = ScriptSpawner {
        directory: directory.path(),
        scripts,
    };
    let stage_refs = stages.iter().collect::<Vec<_>>();

    assert_eq!(run_stage_group(&spawner, &stage_refs).await.unwrap(), 0);
    for stage in &stages {
        assert!(directory
            .path()
            .join(format!("{}-started", stage.name))
            .is_file());
    }
}

#[kernal_api::rt::tokio::test(crate = "kernal_api::rt::tokio")]
async fn failed_policy_tail_stage_cancels_sibling_process_tree() {
    if !posix_fixture_available() {
        return;
    }
    let directory = kernal_api::fs::TemporaryDirectory::new().expect("cancellation directory");
    let stages = [test_stage("cargo-deny-bans"), test_stage("cargo-audit")];
    let scripts = BTreeMap::from([
        (
            "cargo-deny-bans".into(),
            "touch \"$FIXTURE_DIR/peer-started\"; sleep 30; touch \"$FIXTURE_DIR/peer-finished\"".into(),
        ),
        (
            "cargo-audit".into(),
            "i=0; while [ \"$i\" -lt 100 ]; do [ -f \"$FIXTURE_DIR/peer-started\" ] && exit 73; i=$((i + 1)); sleep 0.02; done; exit 74".into(),
        ),
    ]);
    let spawner = ScriptSpawner {
        directory: directory.path(),
        scripts,
    };
    let stage_refs = stages.iter().collect::<Vec<_>>();
    let started = Instant::now();

    assert_eq!(run_stage_group(&spawner, &stage_refs).await.unwrap(), 73);
    assert!(started.elapsed() < Duration::from_secs(5));
    assert!(!directory.path().join("peer-finished").exists());
}

/// RED for soldr#4134: a `cargo-audit` finding on a PR that owns no
/// dependency manifest is reported, not blocking (soldr#3785), and must not
/// cancel the policy tail's peers.
#[kernal_api::rt::tokio::test(crate = "kernal_api::rt::tokio")]
async fn report_only_audit_finding_does_not_fail_the_policy_tail() {
    if !posix_fixture_available() {
        return;
    }
    let directory = kernal_api::fs::TemporaryDirectory::new().expect("audit directory");
    let stages = [
        test_stage("cargo-deny-bans"),
        test_stage("cargo-audit"),
        test_stage("cargo-machete"),
    ];
    let scripts = BTreeMap::from([
        (
            "cargo-deny-bans".into(),
            "sleep 0.3; touch \"$FIXTURE_DIR/bans-finished\"".into(),
        ),
        ("cargo-audit".into(), "exit 1".into()),
        ("cargo-machete".into(), "exit 0".into()),
        (AUDIT_REPORT_ONLY.into(), String::new()),
    ]);
    let spawner = ScriptSpawner {
        directory: directory.path(),
        scripts,
    };
    let stage_refs = stages.iter().collect::<Vec<_>>();

    assert_eq!(run_stage_group(&spawner, &stage_refs).await.unwrap(), 0);
    assert!(directory.path().join("bans-finished").is_file());
    assert_eq!(run_stage_group(&spawner, &[&stages[1]]).await.unwrap(), 0);
}

#[kernal_api::rt::tokio::test(crate = "kernal_api::rt::tokio")]
async fn blocking_audit_finding_still_fails_a_lone_stage() {
    if !posix_fixture_available() {
        return;
    }
    let directory = kernal_api::fs::TemporaryDirectory::new().expect("audit directory");
    let stage = test_stage("cargo-audit");
    let spawner = ScriptSpawner {
        directory: directory.path(),
        scripts: BTreeMap::from([("cargo-audit".into(), "exit 1".into())]),
    };
    assert_eq!(run_stage_group(&spawner, &[&stage]).await.unwrap(), 1);
}

/// RED for soldr#3024: compiler-bearing stable and nightly branches may run
/// concurrently because the daemon's shared/exclusive admission sees both of
/// them. (This is the compile-only archive path; the full run also overlaps
/// Nextest execution with Dylint analysis -- see soldr#3446's test below.)
#[test]
fn nextest_compilation_and_dylint_compilation_really_overlap() {
    if !posix_fixture_available() {
        return;
    }
    let directory = kernal_api::fs::TemporaryDirectory::new().expect("barrier directory");
    let nextest_compile = test_stage("nextest-compile");
    let libraries = [test_stage("dylint-library-one")];
    let workspace = test_stage("dylint-workspace");
    let scripts = BTreeMap::from([
        (
            "nextest-compile".into(),
            "touch \"$FIXTURE_DIR/nextest-compile-started\"; i=0; while [ \"$i\" -lt 100 ]; do [ -f \"$FIXTURE_DIR/dylint-compile-started\" ] && exit 0; i=$((i + 1)); sleep 0.02; done; exit 73".into(),
        ),
        (
            "dylint-library-one".into(),
            "touch \"$FIXTURE_DIR/dylint-compile-started\"; i=0; while [ \"$i\" -lt 100 ]; do [ -f \"$FIXTURE_DIR/nextest-compile-started\" ] && exit 0; i=$((i + 1)); sleep 0.02; done; exit 74".into(),
        ),
        ("dylint-workspace".into(), "exit 0".into()),
    ]);
    let spawner = ScriptSpawner {
        directory: directory.path(),
        scripts,
    };

    let code = supervise_parallel_stage_and_dylint(
        &spawner,
        &nextest_compile,
        fixture_compile_branch(&libraries, &workspace),
        &NoopVerifier,
    )
    .expect("parallel compilation supervisor");

    assert_eq!(code, 0);
    assert!(directory.path().join("nextest-compile-started").is_file());
    assert!(directory.path().join("dylint-compile-started").is_file());
}

#[test]
fn nextest_execution_and_dylint_ui_really_start_before_either_branch_can_finish() {
    if !posix_fixture_available() {
        return;
    }
    let directory = kernal_api::fs::TemporaryDirectory::new().expect("barrier directory");
    let nextest = test_stage("nextest");
    let ui_tests = [test_stage("dylint-test-one")];
    let scripts = BTreeMap::from([
        (
            "nextest".into(),
            "touch \"$FIXTURE_DIR/nextest-started\"; i=0; while [ \"$i\" -lt 100 ]; do [ -f \"$FIXTURE_DIR/dylint-started\" ] && exit 0; i=$((i + 1)); sleep 0.02; done; exit 73".into(),
        ),
        (
            "dylint-test-one".into(),
            "touch \"$FIXTURE_DIR/dylint-started\"; i=0; while [ \"$i\" -lt 100 ]; do [ -f \"$FIXTURE_DIR/nextest-started\" ] && exit 0; i=$((i + 1)); sleep 0.02; done; exit 74".into(),
        ),
    ]);
    let spawner = ScriptSpawner {
        directory: directory.path(),
        scripts,
    };

    let code = supervise_parallel_stage_and_dylint(
        &spawner,
        &nextest,
        fixture_branch(&ui_tests),
        &NoopVerifier,
    )
    .expect("parallel branch supervisor");

    assert_eq!(code, 0);
    assert!(directory.path().join("nextest-started").is_file());
    assert!(directory.path().join("dylint-started").is_file());
}

#[test]
fn nextest_failure_lets_the_dylint_branch_finish_and_reports_it() {
    // soldr#3100: a red Nextest run no longer cancels the Dylint branch; the
    // branch runs every remaining stage and the Nextest code is returned.
    if !posix_fixture_available() {
        return;
    }
    let directory = kernal_api::fs::TemporaryDirectory::new().expect("join directory");
    let nextest = test_stage("nextest");
    let ui_tests = [test_stage("dylint-test-one"), test_stage("dylint-test-two")];
    let scripts = BTreeMap::from([
        ("nextest".into(), "exit 73".into()),
        (
            "dylint-test-one".into(),
            "sleep 0.3; touch \"$FIXTURE_DIR/dylint-one-done\"".into(),
        ),
        (
            "dylint-test-two".into(),
            "touch \"$FIXTURE_DIR/dylint-two-done\"".into(),
        ),
    ]);
    let spawner = ScriptSpawner {
        directory: directory.path(),
        scripts,
    };
    let code = supervise_parallel_stage_and_dylint(
        &spawner,
        &nextest,
        fixture_branch(&ui_tests),
        &NoopVerifier,
    )
    .expect("Nextest failure result");
    assert_eq!(code, 73);
    assert!(directory.path().join("dylint-one-done").is_file());
    assert!(directory.path().join("dylint-two-done").is_file());
}
#[test]
fn dylint_failure_stops_its_branch_but_lets_nextest_finish() {
    // soldr#3100: a failed lint stage ends the Dylint branch (later stages
    // depend on it) without cancelling Nextest; the lint's code is returned
    // once Nextest has finished.
    if !posix_fixture_available() {
        return;
    }
    let directory = kernal_api::fs::TemporaryDirectory::new().expect("join directory");
    let nextest = test_stage("nextest");
    let ui_tests = [test_stage("dylint-test-one"), test_stage("dylint-test-two")];
    let scripts = BTreeMap::from([
        (
            "nextest".into(),
            "sleep 0.5; touch \"$FIXTURE_DIR/nextest-done\"".into(),
        ),
        ("dylint-test-one".into(), "exit 74".into()),
        (
            "dylint-test-two".into(),
            "touch \"$FIXTURE_DIR/should-not-start\"".into(),
        ),
    ]);
    let spawner = ScriptSpawner {
        directory: directory.path(),
        scripts,
    };
    let code = supervise_parallel_stage_and_dylint(
        &spawner,
        &nextest,
        fixture_branch(&ui_tests),
        &NoopVerifier,
    )
    .expect("Dylint failure result");
    assert_eq!(code, 74);
    assert!(directory.path().join("nextest-done").is_file());
    assert!(!directory.path().join("should-not-start").exists());
}

#[test]
fn the_first_failure_wins_when_both_branches_fail() {
    if !posix_fixture_available() {
        return;
    }
    let directory = kernal_api::fs::TemporaryDirectory::new().expect("join directory");
    let nextest = test_stage("nextest");
    let ui_tests = [test_stage("dylint-test-one")];
    let scripts = BTreeMap::from([
        ("nextest".into(), "sleep 0.4; exit 73".into()),
        ("dylint-test-one".into(), "exit 74".into()),
    ]);
    let spawner = ScriptSpawner {
        directory: directory.path(),
        scripts,
    };
    let code = supervise_parallel_stage_and_dylint(
        &spawner,
        &nextest,
        fixture_branch(&ui_tests),
        &NoopVerifier,
    )
    .expect("both failed");
    assert_eq!(code, 74);
}
#[test]
fn branch_join_waits_for_both_terminal_stages() {
    if !posix_fixture_available() {
        return;
    }
    let directory = kernal_api::fs::TemporaryDirectory::new().expect("join directory");
    let nextest = test_stage("nextest");
    let ui_tests = [test_stage("dylint-test-one")];
    let scripts = BTreeMap::from([
        (
            "nextest".into(),
            "sleep 0.8; touch \"$FIXTURE_DIR/nextest-done\"".into(),
        ),
        (
            "dylint-test-one".into(),
            "touch \"$FIXTURE_DIR/dylint-done\"".into(),
        ),
    ]);
    let spawner = ScriptSpawner {
        directory: directory.path(),
        scripts,
    };
    let started = Instant::now();

    let code = supervise_parallel_stage_and_dylint(
        &spawner,
        &nextest,
        fixture_branch(&ui_tests),
        &NoopVerifier,
    )
    .expect("branch join");

    assert_eq!(code, 0);
    assert!(started.elapsed() >= Duration::from_millis(700));
    assert!(directory.path().join("nextest-done").is_file());
    assert!(directory.path().join("dylint-done").is_file());
}

#[test]
fn second_branch_spawn_failure_cancels_the_first_branch() {
    if !posix_fixture_available() {
        return;
    }
    let directory = kernal_api::fs::TemporaryDirectory::new().expect("spawn directory");
    let nextest = test_stage("nextest");
    let ui_tests = [test_stage("dylint-test-one")];
    let scripts = BTreeMap::from([
        ("nextest".into(), "sleep 30".into()),
        ("dylint-test-one".into(), "__spawn_error__".into()),
    ]);
    let spawner = ScriptSpawner {
        directory: directory.path(),
        scripts,
    };
    let started = Instant::now();

    let error = supervise_parallel_stage_and_dylint(
        &spawner,
        &nextest,
        fixture_branch(&ui_tests),
        &NoopVerifier,
    )
    .expect_err("fixture spawn must fail");

    assert!(error.to_string().contains("fixture spawn failure"));
    assert!(started.elapsed() < Duration::from_secs(5));
}

fn fixture_full_branch<'a>(
    libraries: &'a [Stage],
    workspace: &'a Stage,
    ui_tests: &'a [Stage],
) -> DylintBranch<'a> {
    let mut branch = fixture_compile_branch(libraries, workspace);
    branch.ui_tests = ui_tests.iter().collect();
    branch
}

fn walk_branch(mut branch: DylintBranch<'_>) -> Vec<String> {
    let mut order = Vec::new();
    let mut current = branch.current();
    while let Some(stage) = current {
        order.push(stage.name.clone());
        current = branch.advance(&NoopVerifier).expect("advance");
    }
    order
}

/// soldr#3460: the UI-test dependency cooks run after the libraries and
/// before workspace analysis -- inside the Dylint branch, so they overlap
/// Nextest compilation but never Nextest execution.
#[test]
fn dylint_branch_cooks_between_the_libraries_and_the_analysis() {
    let libraries = [
        test_stage("dylint-library-one"),
        test_stage("dylint-library-two"),
    ];
    let cooks = [test_stage("dylint-cook-one"), test_stage("dylint-cook-two")];
    let workspace = test_stage("dylint-workspace");
    let ui_tests = [test_stage("dylint-test-one")];

    let mut branch = fixture_full_branch(&libraries, &workspace, &ui_tests);
    branch.set_cooks(cooks.iter().collect());
    assert_eq!(
        walk_branch(branch),
        [
            "dylint-library-one",
            "dylint-library-two",
            "dylint-cook-one",
            "dylint-cook-two",
            "dylint-workspace",
            "dylint-test-one"
        ]
    );

    // soldr#2349's library-marker skip lands on the first cook, not past it.
    let mut skipped = fixture_full_branch(&libraries, &workspace, &ui_tests);
    skipped.phase = DylintPhase::Workspace;
    skipped.set_cooks(cooks.iter().collect());
    assert_eq!(
        walk_branch(skipped),
        [
            "dylint-cook-one",
            "dylint-cook-two",
            "dylint-workspace",
            "dylint-test-one"
        ]
    );

    // The compile-only path has no cooks and goes straight to analysis.
    assert_eq!(
        walk_branch(fixture_compile_branch(&libraries, &workspace)),
        [
            "dylint-library-one",
            "dylint-library-two",
            "dylint-workspace"
        ]
    );
}

/// Records the peer chain's hook calls in order, and can refuse a stage.
#[derive(Default)]
struct RecordingHooks {
    events: Vec<String>,
    refuse: Option<&'static str>,
}

impl PeerStageHooks for RecordingHooks {
    fn before_spawn(&mut self, stage: &Stage) -> Result<(), SoldrError> {
        self.events.push(format!("before {}", stage.name));
        if self.refuse == Some(stage.name.as_str()) {
            return Err(SoldrError::Other(format!("hook refused {}", stage.name)));
        }
        Ok(())
    }

    fn after_exit(&mut self, stage: &Stage) {
        self.events.push(format!("after {}", stage.name));
    }
}

/// soldr#3446 RED: Nextest execution must start as soon as `nextest-compile`
/// succeeds, while Dylint's workspace analysis is still running. The
/// workspace fixture only exits once it sees Nextest execution start, so the
/// pre-#3446 executor -- which joined analysis before starting Nextest --
/// fails it with 74.
#[test]
fn nextest_execution_starts_while_dylint_workspace_analysis_runs() {
    if !posix_fixture_available() {
        return;
    }
    let directory = kernal_api::fs::TemporaryDirectory::new().expect("barrier directory");
    let nextest_compile = test_stage("nextest-compile");
    let nextest = test_stage("nextest");
    let libraries = [test_stage("dylint-library-one")];
    let workspace = test_stage("dylint-workspace");
    let ui_tests = [test_stage("dylint-test-one")];
    let scripts = BTreeMap::from([
        ("nextest-compile".into(), "exit 0".into()),
        (
            "nextest".into(),
            "touch \"$FIXTURE_DIR/nextest-started\"".into(),
        ),
        ("dylint-library-one".into(), "exit 0".into()),
        (
            "dylint-workspace".into(),
            "i=0; while [ \"$i\" -lt 150 ]; do [ -f \"$FIXTURE_DIR/nextest-started\" ] && exit 0; i=$((i + 1)); sleep 0.02; done; exit 74".into(),
        ),
        (
            "dylint-test-one".into(),
            "touch \"$FIXTURE_DIR/ui-test-ran\"".into(),
        ),
    ]);
    let spawner = ScriptSpawner {
        directory: directory.path(),
        scripts,
    };
    let mut hooks = RecordingHooks::default();
    let mut branch = fixture_full_branch(&libraries, &workspace, &ui_tests);

    let code = supervise_peer_chain_and_dylint(
        &spawner,
        &[&nextest_compile, &nextest],
        &mut hooks,
        &mut branch,
        &NoopVerifier,
    )
    .expect("peer chain supervisor");

    assert_eq!(code, 0);
    assert!(directory.path().join("ui-test-ran").is_file());
    assert!(branch.libraries_built);
    assert_eq!(
        hooks.events,
        [
            "before nextest-compile",
            "after nextest-compile",
            "before nextest",
            "after nextest"
        ]
    );
}

#[test]
fn nextest_compile_failure_skips_execution_but_finishes_the_dylint_branch() {
    if !posix_fixture_available() {
        return;
    }
    let directory = kernal_api::fs::TemporaryDirectory::new().expect("join directory");
    let nextest_compile = test_stage("nextest-compile");
    let nextest = test_stage("nextest");
    let libraries = [test_stage("dylint-library-one")];
    let workspace = test_stage("dylint-workspace");
    let ui_tests = [test_stage("dylint-test-one")];
    let scripts = BTreeMap::from([
        ("nextest-compile".into(), "exit 73".into()),
        (
            "nextest".into(),
            "touch \"$FIXTURE_DIR/nextest-should-not-run\"".into(),
        ),
        ("dylint-library-one".into(), "sleep 0.2".into()),
        ("dylint-workspace".into(), "exit 0".into()),
        (
            "dylint-test-one".into(),
            "touch \"$FIXTURE_DIR/ui-test-ran\"".into(),
        ),
    ]);
    let spawner = ScriptSpawner {
        directory: directory.path(),
        scripts,
    };
    let mut hooks = RecordingHooks::default();
    let mut branch = fixture_full_branch(&libraries, &workspace, &ui_tests);

    let code = supervise_peer_chain_and_dylint(
        &spawner,
        &[&nextest_compile, &nextest],
        &mut hooks,
        &mut branch,
        &NoopVerifier,
    )
    .expect("compile failure result");

    assert_eq!(code, 73);
    assert!(!directory.path().join("nextest-should-not-run").exists());
    assert!(directory.path().join("ui-test-ran").is_file());
    assert_eq!(
        hooks.events,
        ["before nextest-compile", "after nextest-compile"]
    );
}

/// A failed Dylint library leaves `libraries_built` false, so the library
/// marker is never recorded for a library set that did not build.
#[test]
fn a_failed_dylint_library_is_not_recorded_as_built() {
    if !posix_fixture_available() {
        return;
    }
    let directory = kernal_api::fs::TemporaryDirectory::new().expect("join directory");
    let nextest_compile = test_stage("nextest-compile");
    let nextest = test_stage("nextest");
    let libraries = [test_stage("dylint-library-one")];
    let workspace = test_stage("dylint-workspace");
    let ui_tests = [test_stage("dylint-test-one")];
    let scripts = BTreeMap::from([
        ("nextest-compile".into(), "exit 0".into()),
        ("nextest".into(), "exit 0".into()),
        ("dylint-library-one".into(), "exit 74".into()),
        (
            "dylint-workspace".into(),
            "touch \"$FIXTURE_DIR/workspace-should-not-run\"".into(),
        ),
        ("dylint-test-one".into(), "exit 0".into()),
    ]);
    let spawner = ScriptSpawner {
        directory: directory.path(),
        scripts,
    };
    let mut branch = fixture_full_branch(&libraries, &workspace, &ui_tests);

    let code = supervise_peer_chain_and_dylint(
        &spawner,
        &[&nextest_compile, &nextest],
        &mut RecordingHooks::default(),
        &mut branch,
        &NoopVerifier,
    )
    .expect("library failure result");

    assert_eq!(code, 74);
    assert!(!branch.libraries_built);
    assert!(!directory.path().join("workspace-should-not-run").exists());
}

/// Every stage whose `before_spawn` ran gets its `after_exit`, even when the
/// run ends in an error: a refused hook and a spawn failure alike. This is
/// what keeps the resident lease and memory monitor from leaking.
#[test]
fn every_started_peer_hook_is_closed_on_error_paths() {
    if !posix_fixture_available() {
        return;
    }
    let directory = kernal_api::fs::TemporaryDirectory::new().expect("spawn directory");
    let nextest_compile = test_stage("nextest-compile");
    let nextest = test_stage("nextest");
    let libraries = [test_stage("dylint-library-one")];
    let workspace = test_stage("dylint-workspace");
    let ui_tests = [test_stage("dylint-test-one")];
    for (nextest_script, refuse) in [("__spawn_error__", None), ("exit 0", Some("nextest"))] {
        let scripts = BTreeMap::from([
            ("nextest-compile".into(), "exit 0".into()),
            ("nextest".into(), nextest_script.into()),
            ("dylint-library-one".into(), "sleep 30".into()),
            ("dylint-workspace".into(), "exit 0".into()),
            ("dylint-test-one".into(), "exit 0".into()),
        ]);
        let spawner = ScriptSpawner {
            directory: directory.path(),
            scripts,
        };
        let mut hooks = RecordingHooks {
            refuse,
            ..RecordingHooks::default()
        };
        let mut branch = fixture_full_branch(&libraries, &workspace, &ui_tests);
        let started = Instant::now();

        supervise_peer_chain_and_dylint(
            &spawner,
            &[&nextest_compile, &nextest],
            &mut hooks,
            &mut branch,
            &NoopVerifier,
        )
        .expect_err("the nextest stage cannot start");

        assert!(
            started.elapsed() < Duration::from_secs(5),
            "Dylint was cancelled"
        );
        assert_eq!(
            hooks.events,
            [
                "before nextest-compile",
                "after nextest-compile",
                "before nextest",
                "after nextest"
            ]
        );
    }
}

/// Lease controller fixture for `NextestExecutionHooks`.
#[derive(Default)]
struct CountingLease {
    acquired: std::cell::Cell<u32>,
    released: std::cell::RefCell<Vec<Option<u32>>>,
}

impl nextest_resident_lease::ResidentLeaseController for &CountingLease {
    type Lease = u32;

    fn acquire(&self) -> Option<u32> {
        self.acquired.set(self.acquired.get() + 1);
        Some(7)
    }

    fn release(&self, lease: Option<u32>) {
        self.released.borrow_mut().push(lease);
    }
}

/// The production hooks lease and monitor only the `nextest` stage, and
/// release exactly what they acquired when it exits.
#[test]
fn nextest_execution_hooks_scope_the_lease_and_monitor_to_the_nextest_stage() {
    let base = kernal_api::fs::TemporaryDirectory::new().expect("admission base");
    let mut inputs = super::super::test_admission::AdmissionInputs::from_process();
    inputs.explicit = None;
    inputs.logical_cpus = 4;
    let admission = super::super::test_pressure::NextestAdmission::new(
        base.path(),
        super::super::test_admission::resolve(&inputs),
    );
    let lease = CountingLease::default();
    let mut hooks = NextestExecutionHooks {
        admission: &admission,
        lease_controller: &lease,
        lease: None,
        pressure: None,
    };

    let compile = test_stage("nextest-compile");
    hooks.before_spawn(&compile).expect("compile hook");
    assert_eq!(lease.acquired.get(), 0);
    assert!(hooks.pressure.is_none());
    hooks.after_exit(&compile);
    assert!(lease.released.borrow().is_empty());

    let nextest = test_stage("nextest");
    hooks.before_spawn(&nextest).expect("nextest hook");
    assert_eq!(lease.acquired.get(), 1);
    assert!(hooks.pressure.is_some());
    assert!(admission.dir().is_dir());
    hooks.after_exit(&nextest);
    assert_eq!(*lease.released.borrow(), [Some(7)]);
    assert!(hooks.pressure.is_none());

    // A second exit report must not double-release.
    hooks.after_exit(&nextest);
    assert_eq!(lease.released.borrow().len(), 1);
}

#[test]
fn report_summary_groups_repeated_normalized_identities() {
    let directory = kernal_api::fs::TemporaryDirectory::new().expect("report directory");
    let path = directory.path().join("events.jsonl");
    std::fs::write(
        &path,
        concat!(
            "{\"identity\":{\"digest\":\"same\"}}\n",
            "{\"identity\":{\"digest\":\"other\"}}\n",
            "{\"identity\":{\"digest\":\"same\"}}\n"
        ),
    )
    .expect("write report");
    let report = summarize_compiler_report(&path).expect("read report");
    assert_eq!(report.compiler_executions, 3);
    assert_eq!(report.unique_identities, 2);
    assert_eq!(report.duplicate_executions, 1);
    assert_eq!(report.duplicates[0].identity.digest, "same");
    assert_eq!(report.duplicates[0].executions, 2);
}

#[test]
fn report_summary_tracks_stages_and_cache_outcomes_in_json_and_warnings() {
    let directory = kernal_api::fs::TemporaryDirectory::new().expect("report directory");
    let path = directory.path().join("events.jsonl");
    std::fs::write(
        &path,
        concat!(
            "{\"stage\":\"dylint-library\",\"cache_outcome\":2,\"identity\":{\"digest\":\"probe\",\"compiler\":\"rustc\",\"crate_name\":\"rustix\"}}\n",
            "{\"stage\":\"dylint-cook\",\"cache_outcome\":1,\"identity\":{\"digest\":\"probe\",\"compiler\":\"rustc\",\"crate_name\":\"rustix\"}}\n",
            "{\"stage\":\"nextest-compile\",\"cache_outcome\":1,\"identity\":{\"digest\":\"unique\",\"compiler\":\"/usr/bin/cc\",\"source\":\"src/a.c\"}}\n",
            "{\"stage\":\"clippy\",\"cache_outcome\":3,\"identity\":{\"digest\":\"probe\",\"compiler\":\"rustc\",\"crate_name\":\"rustix\"}}\n"
        ),
    )
    .expect("write report");

    let report = summarize_compiler_report(&path).expect("read report");
    assert_eq!(report.compiler_executions, 4);
    assert_eq!(report.unique_identities, 2);
    assert_eq!(report.duplicate_executions, 2);
    assert_eq!(report.cache_outcomes.hits, 2);
    assert_eq!(report.cache_outcomes.misses, 1);
    assert_eq!(report.cache_outcomes.errors, 1);
    assert_eq!(report.cache_outcomes.unknown, 0);

    let duplicate = &report.duplicates[0];
    assert_eq!(duplicate.identity.digest, "probe");
    assert_eq!(duplicate.executions, 3);
    assert_eq!(
        duplicate.stages,
        vec!["dylint-library", "dylint-cook", "clippy"]
    );
    assert_eq!(duplicate.cache_outcomes.hits, 1);
    assert_eq!(duplicate.cache_outcomes.misses, 1);
    assert_eq!(duplicate.cache_outcomes.errors, 1);
    assert_eq!(duplicate.stage_cache_outcomes["dylint-library"].misses, 1);
    assert_eq!(duplicate.stage_cache_outcomes["dylint-cook"].hits, 1);
    assert_eq!(duplicate.stage_cache_outcomes["clippy"].errors, 1);

    let warning = format_duplicate_warning(duplicate);
    assert!(
        warning.contains("duplicate compiler identity probe executed 3 times"),
        "{warning}"
    );
    assert!(
        warning.contains("cache: hits=1, misses=1, errors=1"),
        "{warning}"
    );
    assert!(
        warning.contains("dylint-cook(hits=1, misses=0)"),
        "{warning}"
    );
    assert!(
        warning.contains("dylint-library(hits=0, misses=1)"),
        "{warning}"
    );
    assert!(
        warning.contains("clippy(hits=0, misses=0, errors=1)"),
        "{warning}"
    );

    let summary_path = directory.path().join("events.summary.json");
    write_compiler_run_report(&summary_path, &report).expect("write summary");
    let parsed: serde_json::Value =
        serde_json::from_str(&std::fs::read_to_string(&summary_path).expect("read summary"))
            .expect("valid summary json");
    assert_eq!(parsed["duplicates"][0]["cache_outcomes"]["hits"], 1);
    assert_eq!(parsed["duplicates"][0]["cache_outcomes"]["misses"], 1);
    assert_eq!(
        parsed["duplicates"][0]["stage_cache_outcomes"]["dylint-cook"]["hits"],
        1
    );
}

#[test]
fn material_artifacts_skip_bookkeeping_and_list_real_files_in_order() {
    let root = kernal_api::fs::TemporaryDirectory::new().expect("tempdir");
    let target = root.path().join("target");
    std::fs::create_dir_all(target.join("debug/deps")).expect("dirs");
    std::fs::write(target.join(".rustc_info.json"), "{}").expect("write");
    std::fs::write(target.join("CACHEDIR.TAG"), "tag").expect("write");
    std::fs::write(target.join("debug/.cargo-lock"), "").expect("write");
    std::fs::write(target.join(".soldr-fallback-output-scrub-v1"), "").expect("write");
    std::fs::write(target.join(".soldr-fallback-output-scrub-v1.lock"), "").expect("write");
    assert!(
        super::super::dylint_target_guard::material_artifacts(&target, 40)
            .expect("scan")
            .is_empty()
    );
    assert!(super::super::dylint_target_guard::material_artifacts(
        root.path().join("absent").as_path(),
        40
    )
    .expect("absent is empty")
    .is_empty());

    std::fs::write(target.join("debug/deps/libfoo.rlib"), "rlib!").expect("write");
    std::fs::write(target.join("debug/build.log"), "xx").expect("write");
    let found = super::super::dylint_target_guard::material_artifacts(&target, 40).expect("scan");
    let names: Vec<String> = found
        .iter()
        .map(|(path, bytes)| {
            format!(
                "{}={bytes}",
                path.strip_prefix(&target).expect("under target").display()
            )
        })
        .collect();
    assert_eq!(names, ["debug/build.log=2", "debug/deps/libfoo.rlib=5"]);
    assert_eq!(
        super::super::dylint_target_guard::material_artifacts(&target, 1)
            .expect("scan")
            .len(),
        1
    );
}

/// The build-dir layout (pinned nightly) has no `debug/deps`; dependency
/// artifacts live under `debug/build`. Both must count as a populated tree.
#[test]
fn tree_populated_sees_either_cargo_layout() {
    let temp = kernal_api::fs::TemporaryDirectory::new().expect("tempdir");
    let debug = temp.path().join("debug");
    assert!(!super::tree_populated(&debug.join("deps")));
    std::fs::create_dir_all(debug.join("build/dep/0123456789abcdef/out")).expect("build tree");
    assert!(super::tree_populated(&debug.join("build")));
    assert!(!super::tree_populated(&debug.join("deps")));
}

fn fixture_plan_with_dylint_trees(
    workspace_root: &std::path::Path,
    libraries: &std::path::Path,
    analysis: &std::path::Path,
    tests: &std::path::Path,
) -> CiTestPlan {
    use super::super::model::*;
    CiTestPlan {
        schema_version: PLAN_SCHEMA_VERSION,
        command: "ci-test",
        workspace_root: workspace_root.display().to_string(),
        workspace_metadata: WorkspaceMetadata {
            manifest_path: workspace_root.join("Cargo.toml").display().to_string(),
            lockfile_path: workspace_root.join("Cargo.lock").display().to_string(),
            cargo_config: Vec::new(),
            fingerprint: "fixture".into(),
        },
        host_triple: crate::core::TargetTriple::X86_64_UNKNOWN_LINUX_GNU.into(),
        target_triple: crate::core::TargetTriple::X86_64_UNKNOWN_LINUX_GNU.into(),
        no_run: false,
        skip_attested_lint: false,
        archive_file: None,
        scope: PlanScope::default(),
        domains: Vec::new(),
        stages: Vec::new(),
        subsumed_steps: Vec::new(),
        cook: CookDecision {
            action: "skip",
            reason: "fixture",
        },
        resource_limits: ResourceLimits {
            cargo_build_jobs: None,
            soldr_jobs: None,
            nextest_test_threads: Some("2".into()),
        },
        test_admission: super::super::test_admission::resolve(
            &super::super::test_admission::AdmissionInputs::from_process(),
        ),
        test_target_count: 0,
        test_target_warn_threshold: 100,
        dylint_target_trees: DylintTargetTrees {
            libraries: libraries.display().to_string(),
            analysis: analysis.display().to_string(),
            tests: tests.display().to_string(),
        },
        compiler_execution_groups: Vec::new(),
        observability: Observability {
            freshness_authority: "cargo",
            zccache_counters: "fixture",
            stage_wall_time: "fixture",
            stage_bytes: "fixture",
        },
    }
}

/// soldr#5393: when `dylint-workspace` takes a passing verdict hit, cargo-dylint
/// never runs so `target/dylint/target/<nightly>` stays empty. The verifier must
/// allow that genuine verdict replay so `dylint-test-*` and `nextest` finish.
#[test]
fn verdict_replayed_dylint_workspace_allows_empty_analysis_tree_and_finishes_dag() {
    if !posix_fixture_available() {
        return;
    }
    let directory = kernal_api::fs::TemporaryDirectory::new().expect("fixture dir");
    let workspace_root = directory.path().join("workspace");
    let libraries_dir = directory.path().join("dylint/libraries");
    let analysis_dir = directory.path().join("dylint/analysis");
    let tests_dir = directory.path().join("dylint/tests");
    let report_path = directory.path().join("compiler-events.jsonl");
    std::fs::create_dir_all(workspace_root.join("dylints")).expect("dylints dir");
    std::fs::create_dir_all(&libraries_dir).expect("libraries dir");
    std::fs::write(libraries_dir.join("liblint.so"), b"lint").expect("library artifact");
    std::fs::create_dir_all(tests_dir.join("debug/deps")).expect("tests deps dir");
    std::fs::write(tests_dir.join("debug/deps/libdep.rlib"), b"dep").expect("test dep");

    let plan =
        fixture_plan_with_dylint_trees(&workspace_root, &libraries_dir, &analysis_dir, &tests_dir);
    let marker = crate::verdict::gate::ci_test_replay_marker_path(&report_path, "dylint-workspace");

    let nextest_compile = test_stage("nextest-compile");
    let nextest = test_stage("nextest");
    let libraries = [test_stage("dylint-library-one")];
    let workspace = test_stage("dylint-workspace");
    let ui_tests = [test_stage("dylint-test-one")];
    let scripts = BTreeMap::from([
        ("nextest-compile".into(), "exit 0".into()),
        (
            "nextest".into(),
            "sleep 0.2; touch \"$FIXTURE_DIR/nextest-done\"".into(),
        ),
        ("dylint-library-one".into(), "exit 0".into()),
        (
            "dylint-workspace".into(),
            format!("printf 'dylint\\ndeadbeef\\n' > \"{}\"", marker.display()),
        ),
        (
            "dylint-test-one".into(),
            "touch \"$FIXTURE_DIR/ui-test-ran\"".into(),
        ),
    ]);
    let spawner = ScriptSpawner {
        directory: directory.path(),
        scripts,
    };
    let mut branch = fixture_full_branch(&libraries, &workspace, &ui_tests);
    let verifier = PlanDylintVerifier {
        plan: &plan,
        report_path: &report_path,
    };

    let code = supervise_peer_chain_and_dylint(
        &spawner,
        &[&nextest_compile, &nextest],
        &mut NoPeerHooks,
        &mut branch,
        &verifier,
    )
    .expect("verdict-replayed dylint-workspace must not fail on an empty analysis tree");

    assert_eq!(code, 0);
    assert!(
        directory.path().join("ui-test-ran").is_file(),
        "dylint-test-one must still run after a verdict-replayed dylint-workspace"
    );
    assert!(
        directory.path().join("nextest-done").is_file(),
        "nextest must finish without being canceled"
    );
    assert!(
        !tree_populated(&analysis_dir),
        "fixture must keep analysis_dir empty to exercise the verdict-replay path"
    );
}

/// soldr#5393 invariant: if `dylint-workspace` actually ran (no verdict replay
/// marker, or a replay recorded for another tool) and exited 0 without
/// populating `dylint_target_trees.analysis`, `analysis_complete()` must still
/// fail closed.
#[test]
fn non_replayed_dylint_workspace_with_empty_analysis_tree_still_fails_closed() {
    if !posix_fixture_available() {
        return;
    }
    for (case, write_wrong_tool_marker) in [("no-marker", false), ("wrong-tool-marker", true)] {
        let directory = kernal_api::fs::TemporaryDirectory::new().expect("fixture dir");
        let workspace_root = directory.path().join("workspace");
        let libraries_dir = directory.path().join("dylint/libraries");
        let analysis_dir = directory.path().join("dylint/analysis");
        let tests_dir = directory.path().join("dylint/tests");
        let report_path = directory.path().join("compiler-events.jsonl");
        std::fs::create_dir_all(workspace_root.join("dylints")).expect("dylints dir");
        std::fs::create_dir_all(&libraries_dir).expect("libraries dir");
        std::fs::write(libraries_dir.join("liblint.so"), b"lint").expect("library artifact");
        std::fs::create_dir_all(tests_dir.join("debug/deps")).expect("tests deps dir");
        std::fs::write(tests_dir.join("debug/deps/libdep.rlib"), b"dep").expect("test dep");

        let plan = fixture_plan_with_dylint_trees(
            &workspace_root,
            &libraries_dir,
            &analysis_dir,
            &tests_dir,
        );
        let marker =
            crate::verdict::gate::ci_test_replay_marker_path(&report_path, "dylint-workspace");
        let workspace_script = if write_wrong_tool_marker {
            format!("printf 'check\\ndeadbeef\\n' > \"{}\"", marker.display())
        } else {
            "exit 0".into()
        };
        let nextest_compile = test_stage("nextest-compile");
        let nextest = test_stage("nextest");
        let libraries = [test_stage("dylint-library-one")];
        let workspace = test_stage("dylint-workspace");
        let ui_tests = [test_stage("dylint-test-one")];
        let scripts = BTreeMap::from([
            ("nextest-compile".into(), "exit 0".into()),
            ("nextest".into(), "sleep 30".into()),
            ("dylint-library-one".into(), "exit 0".into()),
            ("dylint-workspace".into(), workspace_script),
            ("dylint-test-one".into(), "exit 0".into()),
        ]);
        let spawner = ScriptSpawner {
            directory: directory.path(),
            scripts,
        };
        let mut branch = fixture_full_branch(&libraries, &workspace, &ui_tests);
        let verifier = PlanDylintVerifier {
            plan: &plan,
            report_path: &report_path,
        };

        let error = match supervise_peer_chain_and_dylint(
            &spawner,
            &[&nextest_compile, &nextest],
            &mut NoPeerHooks,
            &mut branch,
            &verifier,
        ) {
            Ok(code) => panic!(
                "{case}: non-replayed dylint-workspace with empty analysis tree must fail closed (got exit {code})"
            ),
            Err(error) => error,
        };

        assert!(
            error
                .to_string()
                .contains("Dylint analysis target tree was not populated"),
            "{case}: unexpected error: {error}"
        );
    }
}

fn stage_with_deps(name: &str, deps: &[&str], executes_compiler: bool) -> Stage {
    let mut stage = test_stage(name);
    stage.depends_on = deps.iter().map(|value| (*value).into()).collect();
    stage.executes_compiler = executes_compiler;
    stage
}

#[test]
fn skip_attested_lint_contract_accepts_root_nextest_compile_and_rejects_lint_stages() {
    let directory = kernal_api::fs::TemporaryDirectory::new().expect("fixture dir");
    let mut plan = fixture_plan_with_dylint_trees(
        directory.path(),
        directory.path(),
        directory.path(),
        directory.path(),
    );
    plan.skip_attested_lint = true;
    plan.stages = vec![
        stage_with_deps("nextest-compile", &[], true),
        stage_with_deps("nextest", &["nextest-compile"], false),
        stage_with_deps("cargo-deny-bans", &["nextest"], false),
        stage_with_deps("cargo-audit", &["nextest"], false),
        stage_with_deps("cargo-machete", &["nextest"], false),
    ];
    validate_executor_contract(&plan).expect("valid --skip-attested-lint DAG");

    // Compile-only (--no-run) wires nextest-archive directly after root nextest-compile.
    let mut no_run_plan = fixture_plan_with_dylint_trees(
        directory.path(),
        directory.path(),
        directory.path(),
        directory.path(),
    );
    no_run_plan.skip_attested_lint = true;
    no_run_plan.no_run = true;
    no_run_plan.stages = vec![
        stage_with_deps("nextest-compile", &[], true),
        stage_with_deps("nextest-archive", &["nextest-compile"], true),
        stage_with_deps("cargo-deny-bans", &["nextest-archive"], false),
        stage_with_deps("cargo-audit", &["nextest-archive"], false),
        stage_with_deps("cargo-machete", &["nextest-archive"], false),
    ];
    validate_executor_contract(&no_run_plan).expect("valid --no-run --skip-attested-lint DAG");

    // Reject a lingering lint stage when skip_attested_lint is true.
    let mut with_clippy = fixture_plan_with_dylint_trees(
        directory.path(),
        directory.path(),
        directory.path(),
        directory.path(),
    );
    with_clippy.skip_attested_lint = true;
    with_clippy.stages = vec![
        stage_with_deps("clippy", &[], true),
        stage_with_deps("nextest-compile", &["clippy"], true),
        stage_with_deps("nextest", &["nextest-compile"], false),
        stage_with_deps("cargo-deny-bans", &["nextest"], false),
        stage_with_deps("cargo-audit", &["nextest"], false),
        stage_with_deps("cargo-machete", &["nextest"], false),
    ];
    let err = validate_executor_contract(&with_clippy)
        .expect_err("lingering clippy stage must be rejected");
    assert!(err.to_string().contains("inventory drift"), "{err}");

    // Reject non-root nextest-compile when skip_attested_lint is true.
    plan.stages[0].depends_on = vec!["clippy".into()];
    let err =
        validate_executor_contract(&plan).expect_err("non-root nextest-compile must be rejected");
    assert!(err.to_string().contains("nextest-compile"), "{err}");
}

#[kernal_api::rt::tokio::test(crate = "kernal_api::rt::tokio")]
async fn run_stage_with_hooks_brackets_nextest_and_closes_on_error() {
    if !posix_fixture_available() {
        return;
    }
    let directory = kernal_api::fs::TemporaryDirectory::new().expect("fixture dir");
    let nextest = test_stage("nextest");

    // Success path
    let spawner = ScriptSpawner {
        directory: directory.path(),
        scripts: BTreeMap::from([("nextest".into(), "exit 0".into())]),
    };
    let mut hooks = RecordingHooks::default();
    assert_eq!(
        run_stage_with_hooks(&spawner, &nextest, &mut hooks)
            .await
            .expect("ok"),
        0
    );
    assert_eq!(hooks.events, ["before nextest", "after nextest"]);

    // Spawn error and refused hook both close the hook cleanly.
    for (script, refuse) in [("__spawn_error__", None), ("exit 0", Some("nextest"))] {
        let spawner = ScriptSpawner {
            directory: directory.path(),
            scripts: BTreeMap::from([("nextest".into(), script.into())]),
        };
        let mut hooks = RecordingHooks {
            refuse,
            ..RecordingHooks::default()
        };
        run_stage_with_hooks(&spawner, &nextest, &mut hooks)
            .await
            .expect_err("stage start should fail");
        assert_eq!(hooks.events, ["before nextest", "after nextest"]);
    }
}
