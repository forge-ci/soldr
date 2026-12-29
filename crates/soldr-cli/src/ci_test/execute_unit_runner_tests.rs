use super::*;
use crate::ci_test::execute::tests::{posix_fixture_available, test_stage};
use std::process::Command;

#[test]
fn build_discovery_stage_strips_libtest_tail_and_no_fail_fast() {
    let mut stage = test_stage("unit-lib-bins");
    stage.command = vec![
        "soldr".into(),
        "cargo".into(),
        "test".into(),
        "--workspace".into(),
        "--lib".into(),
        "--bins".into(),
        "--target".into(),
        "x86_64-unknown-linux-gnu".into(),
        "--no-fail-fast".into(),
        "--".into(),
        "--test-threads=16".into(),
        "--quiet".into(),
        "--skip".into(),
        "slow::".into(),
    ];

    let (discovery, libtest_args, mode) = build_discovery_stage(&stage);
    assert_eq!(
        discovery.command,
        [
            "soldr",
            "cargo",
            "test",
            "--workspace",
            "--lib",
            "--bins",
            "--target",
            "x86_64-unknown-linux-gnu",
            "--no-run",
            "--message-format=json-render-diagnostics",
        ]
    );
    assert_eq!(
        libtest_args,
        ["--test-threads=16", "--quiet", "--skip", "slow::"]
    );
    assert_eq!(mode, UnitOutputMode::Compact);
}

#[test]
fn detect_output_mode_honors_quiet_and_nocapture() {
    assert_eq!(
        detect_output_mode(&["--test-threads=4".into(), "--quiet".into()]),
        UnitOutputMode::Compact
    );
    assert_eq!(
        detect_output_mode(&["--test-threads=4".into()]),
        UnitOutputMode::Verbose
    );
    assert_eq!(
        detect_output_mode(&[
            "--test-threads=4".into(),
            "--quiet".into(),
            "--nocapture".into(),
        ]),
        UnitOutputMode::Verbose
    );
    assert_eq!(
        detect_output_mode(&[
            "--test-threads=4".into(),
            "--quiet".into(),
            "--show-output".into(),
        ]),
        UnitOutputMode::Verbose
    );
}

#[test]
fn compute_parallelism_respects_budget_bounds() {
    assert_eq!(
        compute_parallelism(1, 14),
        UnitParallelism {
            max_parallel_binaries: 1,
            per_binary_test_threads: 1,
        }
    );
    assert_eq!(
        compute_parallelism(4, 14),
        UnitParallelism {
            max_parallel_binaries: 4,
            per_binary_test_threads: 2,
        }
    );
    assert_eq!(
        compute_parallelism(16, 14),
        UnitParallelism {
            max_parallel_binaries: 8,
            per_binary_test_threads: 8,
        }
    );
    assert_eq!(
        compute_parallelism(16, 1),
        UnitParallelism {
            max_parallel_binaries: 1,
            per_binary_test_threads: 16,
        }
    );
}

#[test]
fn rewrite_libtest_threads_only_updates_leading_planned_flag() {
    let args = vec![
        "--test-threads=16".into(),
        "--quiet".into(),
        "--skip".into(),
        "foo::".into(),
        "--test-threads=1".into(),
    ];
    assert_eq!(
        rewrite_libtest_threads(&args, 4),
        [
            "--test-threads=4",
            "--quiet",
            "--skip",
            "foo::",
            "--test-threads=1",
        ]
    );
}

#[test]
fn parse_cargo_test_executables_filters_only_test_profile_binaries() {
    let root = Path::new("/repo");
    let stream = concat!(
        "not json noise\n",
        r#"{"reason":"build-script-executed","package_id":"foo"}"#,
        "\n",
        r#"{"reason":"compiler-artifact","manifest_path":"/repo/crates/soldr-cli/Cargo.toml","target":{"name":"soldr","kind":["bin"]},"profile":{"test":false},"executable":"/repo/target/debug/soldr"}"#,
        "\n",
        r#"{"reason":"compiler-artifact","manifest_path":"/repo/crates/soldr-core/Cargo.toml","target":{"name":"soldr_core","kind":["lib"]},"profile":{"test":true},"executable":null}"#,
        "\n",
        r#"{"reason":"compiler-artifact","manifest_path":"/repo/crates/soldr-cli/Cargo.toml","target":{"name":"soldr_cli","kind":["lib"]},"profile":{"test":true},"executable":"/repo/target/debug/deps/soldr_cli-abc"}"#,
        "\n",
        r#"{"reason":"compiler-artifact","manifest_path":"/repo/crates/soldr-cli/Cargo.toml","target":{"name":"guards","kind":["test"]},"profile":{"test":true},"executable":"/repo/target/debug/deps/guards-def"}"#,
        "\n"
    );

    let parsed = parse_cargo_test_executables(
        stream.as_bytes(),
        UnitStageKind::LibBins,
        root,
        &["--quiet".into()],
        UnitOutputMode::Compact,
    );
    assert_eq!(parsed.len(), 2);
    assert_eq!(parsed[0].target_name, "soldr_cli");
    assert_eq!(parsed[0].target_kind, TargetArtifactKind::Lib);
    assert_eq!(
        parsed[0].manifest_dir,
        PathBuf::from("/repo/crates/soldr-cli")
    );
    assert_eq!(
        parsed[0].executable,
        PathBuf::from("/repo/target/debug/deps/soldr_cli-abc")
    );
    assert_eq!(parsed[1].target_name, "guards");
    assert_eq!(parsed[1].target_kind, TargetArtifactKind::Test);
}

#[test]
fn parse_libtest_summary_ignores_noisy_chatter_and_ansi() {
    let noisy_stdout = concat!(
        "soldr image-hash: 0123456789abcdef\n",
        "soldr: info: codegen backend=forge\n",
        "thread 'some_should_panic_test' panicked at src/lib.rs:42:5:\n",
        "note: run with `RUST_BACKTRACE=1` environment variable to display a backtrace\n",
        "running 142 tests\n",
        ".....i.....\n",
        "\x1b[32mtest result: ok. 139 passed; 0 failed; 3 ignored; 0 measured; 5 filtered out; finished in 2.34s\x1b[0m\n",
    );
    let summary = parse_libtest_summary(noisy_stdout.as_bytes()).expect("summary parsed");
    assert_eq!(summary.passed, 139);
    assert_eq!(summary.failed, 0);
    assert_eq!(summary.ignored, 3);
    assert_eq!(summary.filtered_out, 5);
}

#[test]
fn format_outcome_report_suppresses_passing_chatter_in_compact_mode_and_dumps_failures() {
    let binary = UnitTestBinary {
        stage: UnitStageKind::LibBins,
        target_name: "soldr_cli".into(),
        target_kind: TargetArtifactKind::Lib,
        executable: PathBuf::from("/tmp/soldr_cli"),
        manifest_dir: PathBuf::from("/repo/crates/soldr-cli"),
        libtest_args: vec!["--quiet".into()],
        output_mode: UnitOutputMode::Compact,
        size_bytes: 1024,
    };

    let pass = UnitBinaryOutcome {
        binary: binary.clone(),
        exit_code: 0,
        elapsed: Duration::from_millis(1230),
        stdout: b"soldr image-hash: noisy\ntest result: ok. 42 passed; 0 failed; 1 ignored; 0 measured; 2 filtered out; finished in 1.20s\n".to_vec(),
        stderr: b"soldr: info: codegen backend=forge\n".to_vec(),
        summary: Some(LibtestSummary {
            passed: 42,
            failed: 0,
            ignored: 1,
            filtered_out: 2,
        }),
    };
    let compact_pass = format_outcome_report(&pass);
    assert_eq!(compact_pass.lines().count(), 1, "{compact_pass}");
    assert!(compact_pass.contains(
        "PASS [unit-lib-bins] soldr_cli (lib): 42 passed; 0 failed; 1 ignored; 2 filtered out"
    ));
    assert!(!compact_pass.contains("image-hash"));
    assert!(!compact_pass.contains("codegen backend"));

    let fail = UnitBinaryOutcome {
        binary,
        exit_code: 101,
        elapsed: Duration::from_millis(500),
        stdout: b"assertion `left == right` failed\n".to_vec(),
        stderr: b"fatal diagnostic on stderr\n".to_vec(),
        summary: None,
    };
    let compact_fail = format_outcome_report(&fail);
    assert!(compact_fail.contains("FAIL [unit-lib-bins] soldr_cli (lib) (exit 101"));
    assert!(compact_fail.contains("assertion `left == right` failed"));
    assert!(compact_fail.contains("fatal diagnostic on stderr"));
}

fn fixture_binary(stage: UnitStageKind, name: &str, exe: PathBuf) -> UnitTestBinary {
    UnitTestBinary {
        stage,
        target_name: name.into(),
        target_kind: if stage == UnitStageKind::Guards {
            TargetArtifactKind::Test
        } else {
            TargetArtifactKind::Lib
        },
        executable: exe,
        manifest_dir: PathBuf::from("."),
        libtest_args: vec!["--quiet".into()],
        output_mode: UnitOutputMode::Compact,
        size_bytes: 100,
    }
}

#[kernal_api::rt::tokio::test(crate = "kernal_api::rt::tokio")]
async fn unit_lib_bins_and_unit_guards_run_concurrently_and_keep_no_fail_fast() {
    if !posix_fixture_available() {
        return;
    }
    let dir = kernal_api::fs::TemporaryDirectory::new().expect("tempdir");
    let dir_path = dir.path().to_path_buf();

    let binaries = vec![
        fixture_binary(UnitStageKind::LibBins, "alpha", PathBuf::from("alpha")),
        fixture_binary(UnitStageKind::Guards, "guards", PathBuf::from("guards")),
        fixture_binary(UnitStageKind::LibBins, "failing", PathBuf::from("failing")),
    ];

    let fixture_root = dir_path.clone();
    let (code, totals) = run_binaries_parallel(binaries, 3, move |binary| {
        let script = match binary.target_name.as_str() {
            "alpha" => {
                "touch \"$FIXTURE_DIR/alpha-started\"; i=0; while [ \"$i\" -lt 100 ]; do [ -f \"$FIXTURE_DIR/guards-started\" ] && echo 'test result: ok. 10 passed; 0 failed; 0 ignored; 0 measured; 0 filtered out; finished in 0.01s' && exit 0; i=$((i + 1)); sleep 0.02; done; exit 73"
            }
            "guards" => {
                "touch \"$FIXTURE_DIR/guards-started\"; i=0; while [ \"$i\" -lt 100 ]; do [ -f \"$FIXTURE_DIR/alpha-started\" ] && echo 'test result: ok. 5 passed; 0 failed; 0 ignored; 0 measured; 0 filtered out; finished in 0.01s' && exit 0; i=$((i + 1)); sleep 0.02; done; exit 74"
            }
            "failing" => {
                "echo 'failing stdout'; echo 'failing stderr' >&2; echo 'test result: FAILED. 1 passed; 1 failed; 0 ignored; 0 measured; 0 filtered out; finished in 0.01s'; exit 101"
            }
            _ => "exit 0",
        };
        let mut cmd = Command::new("/bin/sh");
        cmd.args(["-c", script])
            .env_key(EnvKey::FixtureDir, &fixture_root)
            .stdout(Stdio::piped())
            .stderr(Stdio::piped());
        let mut child = cmd.spawn().expect("spawn fixture");
        collect_child_output(&binary, &mut child, Instant::now())
    })
    .await
    .expect("parallel run completes");

    assert_eq!(code, 101, "failing binary exit code must be surfaced");
    assert_eq!(totals.binaries_total, 3);
    assert_eq!(totals.binaries_passed, 2);
    assert_eq!(totals.binaries_failed, 1);
    assert_eq!(totals.passed, 16);
    assert_eq!(totals.failed, 1);
    assert!(dir_path.join("alpha-started").is_file());
    assert!(dir_path.join("guards-started").is_file());
}

#[test]
fn build_unit_binary_command_removes_inherit_process_group_env() {
    let binary = fixture_binary(
        UnitStageKind::LibBins,
        "soldr_cli",
        PathBuf::from("soldr_cli"),
    );
    let ctx = BinaryExecContext {
        runner_prefix: Vec::new(),
        admission_env: Vec::new(),
        capacity_root: "/tmp/cap".into(),
        per_binary_threads: 4,
    };
    let command =
        build_unit_binary_command(&binary, &ctx, &["--quiet".into()]).expect("build command");
    let inherit_entry = command
        .get_envs()
        .find(|(k, _)| EnvKey::SoldrInternalInheritProcessGroup.matches(k));
    assert_eq!(
        inherit_entry,
        Some((
            std::ffi::OsStr::new(EnvKey::SoldrInternalInheritProcessGroup.name()),
            None,
        )),
        "unit test binaries must have SOLDR_INTERNAL_INHERIT_PROCESS_GROUP explicitly removed"
    );
}

#[test]
fn build_unit_binary_command_scrubs_reentrancy_provenance_and_keeps_guard_mode() {
    let binary = fixture_binary(
        UnitStageKind::LibBins,
        "soldr_core",
        PathBuf::from("soldr_core"),
    );
    let ctx = BinaryExecContext {
        runner_prefix: Vec::new(),
        admission_env: Vec::new(),
        capacity_root: "/tmp/cap".into(),
        per_binary_threads: 4,
    };
    let command =
        build_unit_binary_command(&binary, &ctx, &["--quiet".into()]).expect("build command");
    for key in [EnvKey::InSoldrPid, EnvKey::InSoldrRole] {
        let entry = command.get_envs().find(|(k, _)| key.matches(k));
        assert_eq!(
            entry,
            Some((std::ffi::OsStr::new(key.name()), None)),
            "unit test binaries must explicitly scrub outer {} provenance",
            key.name()
        );
    }
    assert!(
        !command
            .get_envs()
            .any(|(k, _)| EnvKey::SoldrReentrancyGuard.matches(k)),
        "SOLDR_REENTRANCY_GUARD enforcement mode must remain untouched for child tests"
    );
}
