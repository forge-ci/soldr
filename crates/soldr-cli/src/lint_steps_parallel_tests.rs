use super::*;

#[kernal_api::rt::tokio::test(crate = "kernal_api::rt::tokio")]
async fn ready_checks_run_while_another_targets_preparation_is_pending() {
    let dir = kernal_api::fs::TemporaryDirectory::new().unwrap();
    let executable = std::env::current_exe().unwrap();
    let steps = [
        ("slow", Some("slow")),
        ("host", None),
        ("fast", Some("fast")),
    ]
    .map(|(label, target)| {
        let mut args = vec!["clippy".into()];
        if let Some(target) = target {
            args.extend(["--target".into(), target.into()]);
        }
        PlannedStep::Cargo {
            label: label.into(),
            args,
        }
    });
    let wave: Vec<_> = steps.iter().collect();
    let ctx = WaveLaunchContext {
        soldr: &executable,
        base_target_dir: dir.path(),
        policy: crate::front_door_policy::FrontDoorPolicy::default(),
        concurrency: 1,
        max_cross_targets: 2,
        max_dylint_steps: 2,
        per_lane_cargo_build_jobs: None,
        prune_ephemeral_targets: false,
        verbose_progress: false,
    };
    let (started, mut launches) = kernal_api::rt::tokio::sync::mpsc::unbounded_channel();
    let slow = kernal_api::rt::tokio::spawn(async move {
        let timeout = Duration::from_secs(10);
        assert_eq!(
            kernal_api::rt::tokio::time::timeout(timeout, launches.recv())
                .await
                .ok()
                .flatten(),
            Some(1)
        );
        assert_eq!(
            kernal_api::rt::tokio::time::timeout(timeout, launches.recv())
                .await
                .ok()
                .flatten(),
            Some(2)
        );
        Err("fake SDK preparation failed".into())
    });
    let mut preparations = HashMap::from([
        ("slow".into(), Preparation::Running(slow)),
        ("fast".into(), Preparation::Done(Ok(()))),
    ]);
    let mut mode = WaveMode::Standard(crate::front_door_policy::ProgressVerbosity::Quiet);
    let outcome = run_ready_steps(
        &wave,
        &ctx,
        vec![
            (0, vec!["slow".into()]),
            (1, Vec::new()),
            (2, vec!["fast".into()]),
        ],
        &mut preparations,
        &mut mode,
        |index, step, _ctx, _mode| {
            let output_file = kernal_api::fs::TemporaryFile::anonymous().unwrap();
            let mut command = Command::new(&executable);
            command
                .args(["--list", "ready_checks_run"])
                .stdout(output_file.try_clone().unwrap())
                .stderr(Stdio::null());
            let child = spawn_guarded(&mut command).unwrap();
            started.send(index).unwrap();
            Ok(RunningStep {
                index,
                label: step.label().into(),
                command_line: describe_command(&command),
                args: Vec::new(),
                child,
                output_file,
                started: Instant::now(),
                ephemeral_target_dir: disjoint_target_dir_for_step(step, _ctx.base_target_dir),
            })
        },
    )
    .await
    .unwrap();
    assert_eq!(outcome.failed_result_index, Some(0));
    assert_eq!(outcome.results.len(), 3);
    assert_eq!(
        outcome.results[0].output,
        b"lint: SDK preparation failed for slow: fake SDK preparation failed\n"
    );
    assert_eq!(outcome.results[1].outcome.exit_code, 0);
    assert_eq!(outcome.results[2].outcome.exit_code, 0);
}

#[test]
fn only_clippy_and_dylint_cargo_steps_are_parallelizable() {
    let fmt = PlannedStep::Cargo {
        label: "fmt".into(),
        args: vec!["fmt".into(), "--all".into(), "--".into(), "--check".into()],
    };
    let clippy = PlannedStep::Cargo {
        label: "clippy".into(),
        args: vec!["clippy".into(), "--workspace".into()],
    };
    let dylint = PlannedStep::Cargo {
        label: "dylint".into(),
        args: vec!["dylint".into(), "--all".into()],
    };
    assert!(!is_parallelizable_step(&fmt));
    assert!(is_parallelizable_step(&clippy));
    assert!(is_parallelizable_step(&dylint));
}

#[test]
fn a_full_dylint_allowance_holds_back_dylint_but_not_clippy() {
    let dir = kernal_api::fs::TemporaryDirectory::new().unwrap();
    let executable = std::env::current_exe().unwrap();
    let steps = [
        cargo_step("host", &["dylint", "--all"]),
        cargo_step(
            "dylint",
            &["dylint", "--all", "--", "--target", "aarch64-apple-darwin"],
        ),
        cargo_step("clippy", &["clippy", "--target", "aarch64-apple-darwin"]),
    ];
    let wave: Vec<_> = steps.iter().collect();
    let mut ctx = WaveLaunchContext {
        soldr: &executable,
        base_target_dir: dir.path(),
        policy: crate::front_door_policy::FrontDoorPolicy::default(),
        concurrency: 3,
        max_cross_targets: 3,
        max_dylint_steps: 1,
        per_lane_cargo_build_jobs: None,
        prune_ephemeral_targets: false,
        verbose_progress: false,
    };
    let mut command = Command::new(&executable);
    command
        .args(["--list", "a_full_dylint_allowance"])
        .stdout(Stdio::null());
    let mut active = vec![RunningStep {
        index: 0,
        label: "host".into(),
        command_line: String::new(),
        args: Vec::new(),
        child: spawn_guarded(&mut command).unwrap(),
        output_file: kernal_api::fs::TemporaryFile::anonymous().unwrap(),
        started: Instant::now(),
        ephemeral_target_dir: None,
    }];
    assert!(!can_launch_step(wave[1], &wave, &active, &ctx));
    assert!(can_launch_step(wave[2], &wave, &active, &ctx));
    ctx.max_dylint_steps = 2;
    assert!(can_launch_step(wave[1], &wave, &active, &ctx));
    active[0].child.wait().unwrap();
}

/// soldr#5950: host Clippy and host Dylint lock different trees and must still
/// overlap. Two steps that lock the same directory must not, in any mode.
#[test]
fn only_steps_locking_the_same_directory_wait_for_each_other() {
    let dir = kernal_api::fs::TemporaryDirectory::new().unwrap();
    let executable = std::env::current_exe().unwrap();
    let shared = [
        "clippy",
        "--target-dir",
        "/custom",
        "--target",
        "aarch64-apple-darwin",
    ];
    let steps = [
        cargo_step("clippy", &["clippy", "--workspace"]),
        cargo_step("dylint", &["dylint", "--all"]),
        cargo_step("clippy --target-dir", &shared),
    ];
    let wave: Vec<_> = steps.iter().collect();
    let ctx = WaveLaunchContext {
        soldr: &executable,
        base_target_dir: dir.path(),
        policy: crate::front_door_policy::FrontDoorPolicy::default(),
        concurrency: 3,
        max_cross_targets: 3,
        max_dylint_steps: 2,
        per_lane_cargo_build_jobs: None,
        prune_ephemeral_targets: false,
        verbose_progress: false,
    };
    let mut command = Command::new(&executable);
    command
        .args(["--list", "only_steps_locking_the_same_directory"])
        .stdout(Stdio::null());
    let mut active = vec![RunningStep {
        index: 0,
        label: "clippy".into(),
        command_line: String::new(),
        args: Vec::new(),
        child: spawn_guarded(&mut command).unwrap(),
        output_file: kernal_api::fs::TemporaryFile::anonymous().unwrap(),
        started: Instant::now(),
        ephemeral_target_dir: None,
    }];
    assert!(can_launch_step(wave[1], &wave, &active, &ctx));
    assert!(!can_launch_step(wave[2], &wave, &active, &ctx));
    active[0].child.wait().unwrap();
}

#[test]
fn disjoint_target_dir_isolates_only_cross_targets_without_explicit_target_dir() {
    let base = PathBuf::from("/workspace/target");
    assert_eq!(
        disjoint_target_dir(&base, &["clippy".into(), "--workspace".into()]),
        None
    );
    assert_eq!(
        disjoint_target_dir(&base, &["dylint".into(), "--all".into()]),
        None
    );
    assert_eq!(
        disjoint_target_dir(
            &base,
            &[
                "clippy".into(),
                "--target".into(),
                "x86_64-pc-windows-msvc".into(),
            ]
        ),
        Some(base.join("lint-targets/clippy-x86_64-pc-windows-msvc"))
    );
    assert_eq!(
        disjoint_target_dir(
            &base,
            &[
                "dylint".into(),
                "--all".into(),
                "--".into(),
                "--target".into(),
                "aarch64-apple-darwin".into(),
            ]
        ),
        Some(base.join("lint-targets/dylint-aarch64-apple-darwin"))
    );
    assert_eq!(
        disjoint_target_dir(
            &base,
            &[
                "clippy".into(),
                "--target".into(),
                "x86_64-pc-windows-msvc".into(),
                "--target-dir".into(),
                "/custom".into(),
            ]
        ),
        None
    );
}

#[test]
fn standard_wave_step_does_not_inject_per_step_build_jobs() {
    // soldr#4778: `spawn_wave_step` relies on `soldr-daemon` IPC admission
    // instead of slicing `CARGO_BUILD_JOBS` per worker.
    let cmd = cargo_step_command(
        Path::new("soldr"),
        &["clippy".into(), "--workspace".into()],
        crate::front_door_policy::FrontDoorPolicy::default(),
    );
    let has_jobs = cmd
        .get_envs()
        .any(|(key, _)| key == std::ffi::OsStr::new("CARGO_BUILD_JOBS"));
    assert!(!has_jobs);
}

#[test]
fn find_base_target_dir_prefers_workspace_root_manifest() {
    let tmp = kernal_api::fs::TemporaryDirectory::new().expect("tmpdir");
    let nested = tmp.path().join("crates/member");
    std::fs::create_dir_all(&nested).expect("mkdir");
    std::fs::write(tmp.path().join("Cargo.toml"), "[workspace]\nmembers = []\n")
        .expect("root manifest");
    std::fs::write(
        nested.join("Cargo.toml"),
        "[package]\nname = \"member\"\nversion = \"0.1.0\"\n",
    )
    .expect("member manifest");
    assert_eq!(
        find_base_target_dir_from(&nested, None),
        tmp.path().join("target")
    );
}

fn cargo_step(label: &str, args: &[&str]) -> PlannedStep {
    PlannedStep::Cargo {
        label: label.into(),
        args: args.iter().map(|arg| (*arg).to_string()).collect(),
    }
}

#[test]
fn attestation_locks_follow_the_target_dir_not_the_compiler() {
    let base = Path::new("/w/target");
    let lock = |args: &[&str]| target_lock(&cargo_step("s", args), base);
    let linux = lock(&["clippy", "--target", "x86_64-unknown-linux-gnu"]);
    let windows = lock(&["clippy", "--target", "x86_64-pc-windows-msvc"]);
    assert_ne!(
        linux, windows,
        "cross-target Clippy steps lock disjoint dirs"
    );
    assert_eq!(
        linux,
        Some(base.join("lint-targets/clippy-x86_64-unknown-linux-gnu"))
    );
    assert_eq!(lock(&["clippy", "--workspace"]), Some(base.to_path_buf()));
    assert_eq!(lock(&["dylint", "--all"]), Some(base.join("dylint")));
    assert_eq!(lock(&["fmt", "--all"]), None);
    assert_eq!(
        lock(&["clippy", "--workspace"]),
        lock(&["clippy", "--all-targets"]),
        "two host Clippy steps share <base> and stay serialized"
    );
}

/// Blocks until its stdin closes; the attestation scheduling test uses it as
/// a step that stays alive until the test releases it.
#[test]
#[ignore = "helper process for attestation_runs_cross_target_steps_concurrently"]
fn lint_wave_stdin_blocker() {
    use std::io::Read as _;
    let _ = std::io::stdin().read_to_end(&mut Vec::new());
}

/// soldr#4777: attestation used to serialize every Clippy step behind one
/// "stable tree" label, so two cross-target Clippy steps never overlapped even
/// though they lock disjoint target dirs. Step 0 blocks until step 1 launches;
/// a serial scheduler only launches step 1 after the 10 s safety release.
#[kernal_api::rt::tokio::test(crate = "kernal_api::rt::tokio")]
async fn attestation_runs_cross_target_steps_concurrently() {
    let dir = kernal_api::fs::TemporaryDirectory::new().unwrap();
    let executable = std::env::current_exe().unwrap();
    let steps = [
        cargo_step("linux", &["clippy", "--target", "x86_64-unknown-linux-gnu"]),
        cargo_step("windows", &["clippy", "--target", "x86_64-pc-windows-msvc"]),
    ];
    let wave: Vec<_> = steps.iter().collect();
    let ctx = WaveLaunchContext {
        soldr: &executable,
        base_target_dir: dir.path(),
        policy: crate::front_door_policy::FrontDoorPolicy::default(),
        concurrency: 2,
        max_cross_targets: 2,
        max_dylint_steps: 2,
        per_lane_cargo_build_jobs: None,
        prune_ephemeral_targets: false,
        verbose_progress: false,
    };
    let blocker = std::sync::Arc::new(std::sync::Mutex::new(None));
    let safety = std::sync::Arc::clone(&blocker);
    let started = Instant::now();
    std::thread::spawn(move || {
        std::thread::sleep(Duration::from_secs(10));
        safety.lock().unwrap_or_else(|e| e.into_inner()).take();
    });
    let mut children = [0, 1].map(|_| AttestationChild {
        command: Command::new(&executable),
        key_file: kernal_api::fs::TemporaryFile::new_in(dir.path()).unwrap(),
    });
    let mut mode = WaveMode::Attestation(&mut children);
    let mut second_launch = None;
    let outcome = run_ready_steps(
        &wave,
        &ctx,
        vec![(0, Vec::new()), (1, Vec::new())],
        &mut HashMap::new(),
        &mut mode,
        |index, step, _ctx, _mode| {
            let output_file = kernal_api::fs::TemporaryFile::anonymous().unwrap();
            let mut command = Command::new(&executable);
            command
                .args([
                    "--ignored",
                    "--exact",
                    "lint_steps_parallel::tests::lint_wave_stdin_blocker",
                ])
                .stdin(Stdio::piped())
                .stdout(output_file.try_clone().unwrap())
                .stderr(Stdio::null());
            let mut child = spawn_guarded(&mut command).unwrap();
            let stdin = child.stdin.take();
            if index == 0 {
                *blocker.lock().unwrap_or_else(|e| e.into_inner()) = stdin;
            } else {
                second_launch = Some(started.elapsed());
                blocker.lock().unwrap_or_else(|e| e.into_inner()).take();
            }
            Ok(RunningStep {
                index,
                label: step.label().into(),
                command_line: describe_command(&command),
                args: Vec::new(),
                child,
                output_file,
                started: Instant::now(),
                ephemeral_target_dir: disjoint_target_dir_for_step(step, _ctx.base_target_dir),
            })
        },
    )
    .await
    .unwrap();
    assert_eq!(outcome.results.len(), 2);
    let second = second_launch.expect("second step launched");
    assert!(
        second < Duration::from_secs(8),
        "cross-target attestation steps were serialized: step 1 launched after {second:?}"
    );
}

#[test]
#[ignore = "helper process for run_ready_steps_prunes_ephemeral_target_dirs_on_pass_and_fail"]
fn lint_wave_exit_fail() {
    panic!("intentional helper failure");
}

#[test]
fn prune_lint_targets_defaults_on_in_ci_and_honors_override() {
    assert!(!should_prune_lint_targets(None, None));
    assert!(should_prune_lint_targets(None, Some("true")));
    assert!(should_prune_lint_targets(None, Some("1")));
    assert!(!should_prune_lint_targets(Some("0"), Some("true")));
    assert!(!should_prune_lint_targets(Some("false"), Some("true")));
    assert!(should_prune_lint_targets(Some("1"), None));
    assert!(should_prune_lint_targets(Some("true"), None));
}

#[test]
fn max_cross_targets_bounds_by_ci_disk_and_override() {
    assert_eq!(compute_max_cross_targets(10, Some(50 * GIB), true, None), 2);
    assert_eq!(
        compute_max_cross_targets(10, Some(50 * GIB), false, None),
        3
    );
    assert_eq!(compute_max_cross_targets(10, Some(3 * GIB), true, None), 1);
    assert_eq!(compute_max_cross_targets(1, Some(50 * GIB), false, None), 1);
    assert_eq!(
        compute_max_cross_targets(10, Some(3 * GIB), true, Some(4)),
        4
    );
    assert_eq!(
        compute_max_cross_targets(3, Some(50 * GIB), true, Some(5)),
        3
    );
    assert_eq!(compute_max_cross_targets(10, None, true, None), 2);
    assert_eq!(compute_max_cross_targets(10, None, false, None), 3);
}

/// soldr#5338: the CI limit of two protects small hosted disks (soldr#5122).
/// With ample free disk, only the disk and the wave's own width limit it.
#[test]
fn max_cross_targets_lifts_the_ci_cap_only_with_ample_disk() {
    assert_eq!(compute_max_cross_targets(6, Some(500 * GIB), true, None), 6);
    assert_eq!(
        compute_max_cross_targets(6, Some(500 * GIB), true, Some(1)),
        1
    );
    // Hosted runners, and a disk whose free space is unknown.
    for free in [Some(14 * GIB), Some(90 * GIB), None] {
        assert_eq!(compute_max_cross_targets(6, free, true, None), 2);
    }
    // Developer machines keep their own limit.
    assert_eq!(
        compute_max_cross_targets(6, Some(500 * GIB), false, None),
        3
    );
}

#[kernal_api::rt::tokio::test(crate = "kernal_api::rt::tokio")]
async fn run_ready_steps_prunes_ephemeral_target_dirs_on_pass_and_fail() {
    let executable = std::env::current_exe().unwrap();
    for (should_fail, prune_enabled) in [(false, true), (true, true), (false, false)] {
        let dir = kernal_api::fs::TemporaryDirectory::new().unwrap();
        let host_marker = dir.path().join("debug").join("host.rmeta");
        std::fs::create_dir_all(host_marker.parent().unwrap()).unwrap();
        std::fs::write(&host_marker, b"host").unwrap();

        let steps = [cargo_step(
            "darwin",
            &["clippy", "--target", "aarch64-apple-darwin"],
        )];
        let wave: Vec<_> = steps.iter().collect();
        let expected_dir = disjoint_target_dir_for_step(wave[0], dir.path()).unwrap();
        let ctx = WaveLaunchContext {
            soldr: &executable,
            base_target_dir: dir.path(),
            policy: crate::front_door_policy::FrontDoorPolicy::from_flags(true, false),
            concurrency: 2,
            max_cross_targets: 2,
            max_dylint_steps: 2,
            per_lane_cargo_build_jobs: None,
            prune_ephemeral_targets: prune_enabled,
            verbose_progress: false,
        };
        let mut mode = WaveMode::Standard(crate::front_door_policy::ProgressVerbosity::Quiet);
        let outcome = run_ready_steps(
            &wave,
            &ctx,
            vec![(0, Vec::new())],
            &mut HashMap::new(),
            &mut mode,
            |index, step, ctx, _mode| {
                let ephemeral = disjoint_target_dir_for_step(step, ctx.base_target_dir);
                if let Some(target_dir) = &ephemeral {
                    std::fs::create_dir_all(target_dir.join("debug")).unwrap();
                    std::fs::write(target_dir.join("debug/artifact.rmeta"), b"cross").unwrap();
                }
                let output_file = kernal_api::fs::TemporaryFile::anonymous().unwrap();
                let mut command = Command::new(&executable);
                if should_fail {
                    command.args([
                        "--ignored",
                        "--exact",
                        "lint_steps_parallel::tests::lint_wave_exit_fail",
                    ]);
                } else {
                    command.args(["--list", "ready_checks_run"]);
                }
                command
                    .stdout(output_file.try_clone().unwrap())
                    .stderr(Stdio::null());
                let child = spawn_guarded(&mut command).unwrap();
                Ok(RunningStep {
                    index,
                    label: step.label().into(),
                    command_line: describe_command(&command),
                    args: Vec::new(),
                    child,
                    output_file,
                    started: Instant::now(),
                    ephemeral_target_dir: ephemeral,
                })
            },
        )
        .await
        .unwrap();
        assert_eq!(outcome.results.len(), 1);
        assert_eq!(outcome.results[0].outcome.exit_code != 0, should_fail);
        assert_eq!(
            expected_dir.exists(),
            !prune_enabled,
            "should_fail={should_fail}, prune_enabled={prune_enabled}"
        );
        assert!(
            host_marker.is_file(),
            "host target dir must never be pruned"
        );
    }
}

fn spawn_cap_test_child(
    executable: &Path,
    index: usize,
    output_file: &File,
    blockers: &std::sync::Mutex<Vec<std::process::ChildStdin>>,
) -> (Command, Child) {
    let mut command = Command::new(executable);
    let child = if index < 2 {
        command
            .args([
                "--ignored",
                "--exact",
                "lint_steps_parallel::tests::lint_wave_stdin_blocker",
            ])
            .stdin(Stdio::piped())
            .stdout(output_file.try_clone().unwrap())
            .stderr(Stdio::null());
        let mut child = spawn_guarded(&mut command).unwrap();
        if let Some(stdin) = child.stdin.take() {
            blockers
                .lock()
                .unwrap_or_else(|e| e.into_inner())
                .push(stdin);
        }
        child
    } else {
        command
            .args(["--list", "ready_checks_run"])
            .stdout(output_file.try_clone().unwrap())
            .stderr(Stdio::null());
        let child = spawn_guarded(&mut command).unwrap();
        if index == 3 {
            // Host step launched while cross-1 and cross-2 are blocked;
            // release blockers so cross-3 can proceed.
            blockers.lock().unwrap_or_else(|e| e.into_inner()).clear();
        }
        child
    };
    (command, child)
}

#[kernal_api::rt::tokio::test(crate = "kernal_api::rt::tokio")]
async fn run_ready_steps_caps_concurrent_cross_target_dirs_while_allowing_host_step() {
    let dir = kernal_api::fs::TemporaryDirectory::new().unwrap();
    let executable = std::env::current_exe().unwrap();
    let steps = [
        cargo_step("cross-1", &["clippy", "--target", "x86_64-pc-windows-msvc"]),
        cargo_step("cross-2", &["clippy", "--target", "aarch64-apple-darwin"]),
        cargo_step("cross-3", &["clippy", "--target", "x86_64-pc-windows-gnu"]),
        cargo_step("host", &["clippy", "--workspace"]),
    ];
    let wave: Vec<_> = steps.iter().collect();
    let ctx = WaveLaunchContext {
        soldr: &executable,
        base_target_dir: dir.path(),
        policy: crate::front_door_policy::FrontDoorPolicy::from_flags(true, false),
        concurrency: 4,
        max_cross_targets: 2,
        max_dylint_steps: 2,
        per_lane_cargo_build_jobs: None,
        prune_ephemeral_targets: true,
        verbose_progress: false,
    };
    let blockers = std::sync::Arc::new(std::sync::Mutex::new(Vec::new()));
    let safety = std::sync::Arc::clone(&blockers);
    std::thread::spawn(move || {
        std::thread::sleep(Duration::from_secs(10));
        safety.lock().unwrap_or_else(|e| e.into_inner()).clear();
    });
    let mut launch_order = Vec::new();
    let mut live_dirs_at_third_cross = None;
    let mut mode = WaveMode::Standard(crate::front_door_policy::ProgressVerbosity::Quiet);
    let outcome = run_ready_steps(
        &wave,
        &ctx,
        vec![
            (0, Vec::new()),
            (1, Vec::new()),
            (2, Vec::new()),
            (3, Vec::new()),
        ],
        &mut HashMap::new(),
        &mut mode,
        |index, step, ctx, _mode| {
            launch_order.push(index);
            let ephemeral = disjoint_target_dir_for_step(step, ctx.base_target_dir);
            if index == 2 {
                let lint_root = ctx.base_target_dir.join("lint-targets");
                live_dirs_at_third_cross = Some(
                    std::fs::read_dir(&lint_root)
                        .map(|rd| rd.filter_map(Result::ok).count())
                        .unwrap_or(0),
                );
            }
            if let Some(target_dir) = &ephemeral {
                std::fs::create_dir_all(target_dir).unwrap();
                std::fs::write(target_dir.join("stamp"), b"ok").unwrap();
            }
            let output_file = kernal_api::fs::TemporaryFile::anonymous().unwrap();
            let (command, child) =
                spawn_cap_test_child(&executable, index, &output_file, &blockers);
            Ok(RunningStep {
                index,
                label: step.label().into(),
                command_line: describe_command(&command),
                args: Vec::new(),
                child,
                output_file,
                started: Instant::now(),
                ephemeral_target_dir: ephemeral,
            })
        },
    )
    .await
    .unwrap();
    assert_eq!(outcome.results.len(), 4);
    assert_eq!(outcome.failed_result_index, None);
    assert_eq!(launch_order, vec![0, 1, 3, 2]);
    assert!(
        live_dirs_at_third_cross.unwrap_or(99) <= 1,
        "completed cross dir must be pruned before launching cross-3, saw {live_dirs_at_third_cross:?}"
    );
    let remaining = std::fs::read_dir(dir.path().join("lint-targets"))
        .map(|rd| rd.filter_map(Result::ok).count())
        .unwrap_or(0);
    assert_eq!(remaining, 0, "lint-targets/ must be empty after wave exit");
}

/// forge-ci/soldr#5132: `has_explicit_target_dir` must stop at `--`.
#[test]
fn issue_5132_has_explicit_target_dir_stops_at_double_dash() {
    let base = PathBuf::from("/workspace/target");
    assert!(!has_explicit_target_dir(&[
        "clippy".into(),
        "--target".into(),
        "x86_64-pc-windows-msvc".into(),
        "--".into(),
        "--target-dir".into(),
        "/ignored".into(),
    ]));
    assert_eq!(
        disjoint_target_dir(
            &base,
            &[
                "clippy".into(),
                "--target".into(),
                "x86_64-pc-windows-msvc".into(),
                "--".into(),
                "--target-dir=/ignored".into(),
            ]
        ),
        Some(base.join("lint-targets/clippy-x86_64-pc-windows-msvc"))
    );
}

#[test]
fn max_cross_targets_unlocks_for_forge_dell_with_ample_disk() {
    assert_eq!(
        compute_max_cross_targets_from_input(CrossTargetConcurrencyInput {
            concurrency: 10,
            cpu_count: 64,
            available_disk_bytes: Some(256 * GIB),
            is_ci: false,
            is_forge_dell: true,
            explicit: None,
        }),
        10
    );
    // Tight disk still bounds even on a Forge Dell.
    assert_eq!(
        compute_max_cross_targets_from_input(CrossTargetConcurrencyInput {
            concurrency: 10,
            cpu_count: 64,
            available_disk_bytes: Some(8 * GIB),
            is_ci: false,
            is_forge_dell: true,
            explicit: None,
        }),
        2
    );
}

/// forge-ci/soldr#5558: Dell `@soldr-gates` enforces a 96 GiB `DISK_LIMIT` so
/// free space can never reach 128 GiB; `disk_cap = (free - 2 GiB) / 3 GiB` and
/// `concurrency` must govern Forge Dells and high-vCPU (`>= 16`) hosts directly.
#[test]
fn issue_5558_dell_96gib_volume_and_high_vcpu_use_disk_cap_directly() {
    for is_ci in [false, true] {
        for free_gib in [35, 64, 90] {
            assert_eq!(
                compute_max_cross_targets_from_input(CrossTargetConcurrencyInput {
                    concurrency: 10,
                    cpu_count: 64,
                    available_disk_bytes: Some(free_gib * GIB),
                    is_ci,
                    is_forge_dell: true,
                    explicit: None,
                }),
                10,
                "96 GiB Dell with {free_gib} GiB free (is_ci={is_ci}) must not throttle"
            );
        }
    }
    // 20 GiB free on Dell -> (20 - 2) / 3 = 6.
    assert_eq!(
        compute_max_cross_targets_from_input(CrossTargetConcurrencyInput {
            concurrency: 10,
            cpu_count: 64,
            available_disk_bytes: Some(20 * GIB),
            is_ci: true,
            is_forge_dell: true,
            explicit: None,
        }),
        6
    );
    // 16-vCPU workstation with 40 GiB free -> full concurrency (not throttled to 3).
    assert_eq!(
        compute_max_cross_targets_from_input(CrossTargetConcurrencyInput {
            concurrency: 8,
            cpu_count: 16,
            available_disk_bytes: Some(40 * GIB),
            is_ci: false,
            is_forge_dell: false,
            explicit: None,
        }),
        8
    );
    // 16-vCPU workstation with 14 GiB free -> (14 - 2) / 3 = 4.
    assert_eq!(
        compute_max_cross_targets_from_input(CrossTargetConcurrencyInput {
            concurrency: 8,
            cpu_count: 16,
            available_disk_bytes: Some(14 * GIB),
            is_ci: false,
            is_forge_dell: false,
            explicit: None,
        }),
        4
    );
    // Unknown free disk stays fail-closed even on Dell / high-vCPU.
    assert_eq!(
        compute_max_cross_targets_from_input(CrossTargetConcurrencyInput {
            concurrency: 10,
            cpu_count: 64,
            available_disk_bytes: None,
            is_ci: true,
            is_forge_dell: true,
            explicit: None,
        }),
        2
    );
    assert_eq!(
        compute_max_cross_targets_from_input(CrossTargetConcurrencyInput {
            concurrency: 10,
            cpu_count: 64,
            available_disk_bytes: None,
            is_ci: false,
            is_forge_dell: true,
            explicit: None,
        }),
        3
    );
}

#[test]
fn disjoint_target_dir_assigns_batch_dir_for_multi_target_linux_batch() {
    let base = PathBuf::from("/workspace/target");
    let batch_dir = disjoint_target_dir(
        &base,
        &[
            "clippy".into(),
            "-p".into(),
            "soldr-platform".into(),
            "--lib".into(),
            "--target".into(),
            "aarch64-unknown-linux-gnu".into(),
            "--target".into(),
            "x86_64-unknown-linux-musl".into(),
            "--".into(),
            "-D".into(),
            "warnings".into(),
        ],
    );
    assert_eq!(
        batch_dir,
        Some(base.join(
            "lint-targets/clippy-batch-aarch64-unknown-linux-gnu__x86_64-unknown-linux-musl"
        ))
    );
}

#[kernal_api::rt::tokio::test(crate = "kernal_api::rt::tokio")]
async fn batched_step_waits_for_all_prep_targets_before_launching() {
    let dir = kernal_api::fs::TemporaryDirectory::new().unwrap();
    let executable = std::env::current_exe().unwrap();
    let steps = [
        cargo_step(
            "linux-batch",
            &[
                "clippy",
                "-p",
                "soldr-platform",
                "--lib",
                "--target",
                "aarch64-unknown-linux-gnu",
                "--target",
                "x86_64-unknown-linux-musl",
            ],
        ),
        cargo_step("host", &["clippy", "--workspace"]),
    ];
    let wave: Vec<_> = steps.iter().collect();
    let ctx = WaveLaunchContext {
        soldr: &executable,
        base_target_dir: dir.path(),
        policy: crate::front_door_policy::FrontDoorPolicy::default(),
        concurrency: 2,
        max_cross_targets: 2,
        max_dylint_steps: 2,
        per_lane_cargo_build_jobs: None,
        prune_ephemeral_targets: false,
        verbose_progress: false,
    };
    let (host_launched_tx, mut host_launched_rx) =
        kernal_api::rt::tokio::sync::mpsc::unbounded_channel();
    let slow_second = kernal_api::rt::tokio::spawn(async move {
        let _ =
            kernal_api::rt::tokio::time::timeout(Duration::from_secs(10), host_launched_rx.recv())
                .await;
        Ok(())
    });
    let mut preparations = HashMap::from([
        (
            "aarch64-unknown-linux-gnu".into(),
            Preparation::Done(Ok(())),
        ),
        (
            "x86_64-unknown-linux-musl".into(),
            Preparation::Running(slow_second),
        ),
    ]);
    let mut launched = Vec::new();
    let mut mode = WaveMode::Standard(crate::front_door_policy::ProgressVerbosity::Quiet);
    let outcome = run_ready_steps(
        &wave,
        &ctx,
        vec![
            (
                0,
                vec![
                    "aarch64-unknown-linux-gnu".into(),
                    "x86_64-unknown-linux-musl".into(),
                ],
            ),
            (1, Vec::new()),
        ],
        &mut preparations,
        &mut mode,
        |index, step, _ctx, _mode| {
            launched.push(index);
            if index == 1 {
                let _ = host_launched_tx.send(());
            }
            let output_file = kernal_api::fs::TemporaryFile::anonymous().unwrap();
            let mut command = Command::new(&executable);
            command
                .args(["--list", "ready_checks_run"])
                .stdout(output_file.try_clone().unwrap())
                .stderr(Stdio::null());
            let child = spawn_guarded(&mut command).unwrap();
            Ok(RunningStep {
                index,
                label: step.label().into(),
                command_line: describe_command(&command),
                args: Vec::new(),
                child,
                output_file,
                started: Instant::now(),
                ephemeral_target_dir: disjoint_target_dir_for_step(step, _ctx.base_target_dir),
            })
        },
    )
    .await
    .unwrap();
    assert_eq!(outcome.failed_result_index, None);
    assert_eq!(launched, vec![1, 0]);
}

#[test]
fn run_parallel_wave_replays_verdict_in_process_without_spawning_prepare_or_cargo() {
    let _lock = crate::TEST_PROCESS_ENV_LOCK
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    let repo = kernal_api::fs::TemporaryDirectory::new().unwrap();
    let verdict_dir = kernal_api::fs::TemporaryDirectory::new().unwrap();
    std::fs::write(
        repo.path().join("rust-toolchain.toml"),
        "[toolchain]\nchannel = \"1.100.1\"\n",
    )
    .unwrap();
    std::fs::write(
        repo.path().join("Cargo.toml"),
        "[package]\nname = \"demo\"\nversion = \"0.1.0\"\nedition = \"2021\"\n",
    )
    .unwrap();
    std::fs::create_dir_all(repo.path().join("src")).unwrap();
    std::fs::write(repo.path().join("src/lib.rs"), "pub fn ok() {}\n").unwrap();
    crate::cli_runtime::drive_sync(
        async {
            let git = crate::git_fixture::Fixture(repo.path());
            git.init().await;
            git.commit("init").await;
        },
        crate::platform::wait::PROBE,
    )
    .expect("drive git fixture");

    let _vdir = crate::EnvVarGuard::set(crate::core::EnvKey::SoldrVerdictDir, verdict_dir.path());
    let _vmode = crate::EnvVarGuard::set(crate::core::EnvKey::SoldrVerdicts, "on");
    let _nested = crate::EnvVarGuard::remove(crate::core::EnvKey::SoldrVerdictNested);

    let step_args: Vec<String> = [
        "clippy",
        "--workspace",
        "--target",
        "aarch64-apple-darwin",
        "--",
        "-D",
        "warnings",
    ]
    .map(str::to_owned)
    .into();
    let ctx = crate::cli_runtime::drive_sync(
        crate::verdict::context::Context::discover(repo.path()),
        crate::platform::wait::PROBE,
    )
    .expect("discover runtime")
    .unwrap();
    let derivation = ctx.derive(&step_args, repo.path()).unwrap();
    let store = crate::verdict::store::Store::default_location().unwrap();
    store
        .put(&crate::verdict::record::Record {
            v: crate::verdict::record::SCHEMA,
            key: derivation.key.clone(),
            tool: derivation.tool.clone(),
            argv: derivation.normalized_args,
            cwd: derivation.cwd,
            toolchain: derivation.toolchain,
            soldr: env!("CARGO_PKG_VERSION").to_string(),
            exit: 0,
            created: 1,
            output: None,
            output_captured: true,
            components: derivation.components,
        })
        .unwrap();

    // Point `soldr` at a non-existent path: any attempt to spawn `soldr prepare`
    // or `soldr cargo` would fail immediately.
    let bogus_soldr = repo.path().join("no-such-soldr-binary");
    let step = PlannedStep::Cargo {
        label: "clippy --target aarch64-apple-darwin".into(),
        args: step_args,
    };
    let wave = vec![&step];
    let plan = LintPlan {
        lanes: 2,
        dylint: 1,
        note: "test".into(),
    };
    let outcome = crate::cli_runtime::drive_sync(
        run_parallel_wave(
            &wave,
            &bogus_soldr,
            repo.path(),
            crate::front_door_policy::FrontDoorPolicy::default(),
            &plan,
            WaveMode::Standard(crate::front_door_policy::ProgressVerbosity::Quiet),
        ),
        crate::platform::wait::WHOLE_COMMAND,
    )
    .expect("wave runtime")
    .expect("in-process verdict replay must bypass prepare and child spawns");
    assert_eq!(outcome.failed_result_index, None);
    assert_eq!(outcome.results.len(), 1);
    assert_eq!(outcome.results[0].outcome.exit_code, 0);
    assert_eq!(outcome.results[0].evidence_key, derivation.key);
    assert!(
        String::from_utf8_lossy(&outcome.results[0].output).contains("inputs match a passing run")
    );
}

/// LINT-02 (soldr#5767): concurrent lint lanes must bound per-lane
/// `CARGO_BUILD_JOBS` to `max(2, compile_slots / active_lanes)` while
/// preserving single-lane defaults and explicit `CARGO_BUILD_JOBS` / `-j`
/// overrides, and local high-vCPU hosts must cap unbounded cross-target
/// fan-out.
#[test]
fn lint_02_parallel_lanes_bound_per_lane_cargo_build_jobs_and_respect_overrides() {
    let plain_args = vec!["clippy".to_string(), "--workspace".to_string()];
    assert_eq!(
        compute_per_lane_cargo_build_jobs(1, 64, None, &plain_args),
        None,
        "single-lane wave must not inject CARGO_BUILD_JOBS"
    );
    assert_eq!(
        compute_per_lane_cargo_build_jobs(8, 64, None, &plain_args),
        Some(8)
    );
    assert_eq!(
        compute_per_lane_cargo_build_jobs(12, 64, None, &plain_args),
        Some(5)
    );
    assert_eq!(
        compute_per_lane_cargo_build_jobs(12, 16, None, &plain_args),
        Some(1),
        "ADV5-09: per-lane jobs may drop to 1 instead of oversubscribing compile slots"
    );
    assert_eq!(
        compute_per_lane_cargo_build_jobs(8, 64, Some("16"), &plain_args),
        None,
        "explicit CARGO_BUILD_JOBS env must be preserved"
    );
    for explicit_args in [
        vec!["clippy".into(), "-j".into(), "4".into()],
        vec!["clippy".into(), "-j4".into()],
        vec!["clippy".into(), "--jobs".into(), "4".into()],
        vec!["clippy".into(), "--jobs=4".into()],
        vec![
            "dylint".into(),
            "--all".into(),
            "--".into(),
            "-j".into(),
            "4".into(),
        ],
    ] {
        assert_eq!(
            compute_per_lane_cargo_build_jobs(8, 64, None, &explicit_args),
            None,
            "explicit jobs flag must be preserved: {explicit_args:?}"
        );
    }

    // Applying to a child command injects CARGO_BUILD_JOBS unless already set or explicit.
    let mut cmd = Command::new("soldr");
    apply_per_lane_cargo_build_jobs(&mut cmd, &plain_args, Some(5));
    assert!(cmd.get_envs().any(|(k, v)| {
        k == std::ffi::OsStr::new("CARGO_BUILD_JOBS") && v == Some(std::ffi::OsStr::new("5"))
    }));

    let mut preset = Command::new("soldr");
    preset.env_key(crate::core::EnvKey::CargoBuildJobs, "11");
    apply_per_lane_cargo_build_jobs(&mut preset, &plain_args, Some(5));
    assert!(preset.get_envs().any(|(k, v)| {
        k == std::ffi::OsStr::new("CARGO_BUILD_JOBS") && v == Some(std::ffi::OsStr::new("11"))
    }));

    // Unbounded local high-vCPU workstation caps cross-target fan-out at 8 while Forge Dell keeps concurrency.
    assert_eq!(
        compute_max_cross_targets_from_input(CrossTargetConcurrencyInput {
            concurrency: 12,
            cpu_count: 64,
            available_disk_bytes: Some(256 * GIB),
            is_ci: false,
            is_forge_dell: false,
            explicit: None,
        }),
        DEFAULT_HIGH_VCPU_MAX_CROSS_TARGETS
    );
    assert_eq!(
        compute_max_cross_targets_from_input(CrossTargetConcurrencyInput {
            concurrency: 12,
            cpu_count: 64,
            available_disk_bytes: Some(256 * GIB),
            is_ci: false,
            is_forge_dell: true,
            explicit: None,
        }),
        12
    );
}

/// ADV5-09 + ADV5-10 RED -> GREEN: host compile cap + 8-worktree division,
/// empty wave zero-panic safety, and refcounted `InProcessBuildGuard`.
#[test]
fn adv5_09_and_10_compile_slots_empty_wave_and_refcounted_build_guard() {
    // 8 worktrees on 16 cores -> 2 slots per worktree; with SOLDR_HOST_MAX_PARALLEL_COMPILES=8 -> 1 slot.
    assert_eq!(resolve_compile_slots_from_inputs(None, None, 16, 8), 2);
    assert_eq!(resolve_compile_slots_from_inputs(None, Some(8), 64, 8), 1);
    assert_eq!(
        resolve_compile_slots_from_inputs(Some(12), Some(8), 64, 1),
        8
    );

    // Per-lane CARGO_BUILD_JOBS drops to 1 under contention instead of oversubscribing.
    let args = vec!["clippy".to_string(), "--workspace".to_string()];
    assert_eq!(
        compute_per_lane_cargo_build_jobs(4, 2, None, &args),
        Some(1)
    );

    // Empty wave with `LintPlan::new(0, 0, ..)` returns cleanly without panic.
    let tmp = kernal_api::fs::TemporaryDirectory::new().unwrap();
    let empty_plan = LintPlan::new(0, 0, "empty".into());
    let rt = kernal_api::rt::tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .unwrap();
    let outcome = rt
        .block_on(run_parallel_wave(
            &[],
            Path::new("soldr"),
            tmp.path(),
            crate::front_door_policy::FrontDoorPolicy::default(),
            &empty_plan,
            WaveMode::Standard(crate::front_door_policy::ProgressVerbosity::Quiet),
        ))
        .unwrap();
    assert!(outcome.results.is_empty());
    assert_eq!(outcome.failed_result_index, None);

    // Refcounted `InProcessBuildGuard` keeps `build_active` true until the LAST
    // concurrent guard drops.
    let _env_guard = crate::TEST_PROCESS_ENV_LOCK.lock();
    let g1 = InProcessBuildGuard::acquire();
    assert!(crate::cache_lib::build_active::is_active());
    let g2 = InProcessBuildGuard::acquire();
    assert!(InProcessBuildGuard::active_count() >= 2);
    drop(g1);
    assert!(
        crate::cache_lib::build_active::is_active(),
        "ADV5-10: dropping first of two guards must NOT clear build_active"
    );
    drop(g2);
    if InProcessBuildGuard::active_count() == 0 {
        assert!(!crate::cache_lib::build_active::is_active());
    }
}
