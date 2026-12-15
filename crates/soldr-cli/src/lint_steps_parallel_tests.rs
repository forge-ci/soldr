use super::*;

#[test]
fn ready_checks_run_while_another_targets_preparation_is_pending() {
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
        cache_enabled: true,
        trust_inherited_soldr_env: false,
        concurrency: 1,
        inherited_jobs: true,
        step_jobs: 1,
        verbose_progress: false,
    };
    let (started, launches) = std::sync::mpsc::channel();
    std::thread::scope(|scope| {
        let slow = scope.spawn(move || {
            let timeout = Duration::from_secs(10);
            assert_eq!(launches.recv_timeout(timeout).ok(), Some(1));
            assert_eq!(launches.recv_timeout(timeout).ok(), Some(2));
            Err("fake SDK preparation failed".into())
        });
        let mut preparations = HashMap::from([
            ("slow".into(), Preparation::Running(slow)),
            ("fast".into(), Preparation::Done(Ok(()))),
        ]);
        let mut mode = WaveMode::Standard(false);
        let outcome = run_ready_steps(
            &wave,
            &ctx,
            vec![
                (0, Some("slow".into())),
                (1, None),
                (2, Some("fast".into())),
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
                })
            },
        )
        .unwrap();
        assert_eq!(outcome.failed_result_index, Some(0));
        assert_eq!(outcome.results.len(), 3);
        assert_eq!(
            outcome.results[0].output,
            b"lint: SDK preparation failed for slow: fake SDK preparation failed\n"
        );
        assert_eq!(outcome.results[1].outcome.exit_code, 0);
        assert_eq!(outcome.results[2].outcome.exit_code, 0);
    });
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
fn parallelism_stays_serial_on_small_or_low_memory_hosts_and_scales_past_six() {
    assert_eq!(compute_lint_parallelism(1, 64, Some(64 * GIB)), 1);
    assert_eq!(compute_lint_parallelism(6, 2, Some(64 * GIB)), 1);
    assert_eq!(compute_lint_parallelism(6, 8, Some(7 * GIB)), 1);
    assert_eq!(compute_lint_parallelism(6, 4, Some(16 * GIB)), 4);
    assert_eq!(compute_lint_parallelism(6, 8, Some(32 * GIB)), 6);
    // soldr#4778: no static cap at 6 workers; memory-bounded up to wave_len.
    assert_eq!(compute_lint_parallelism(10, 64, Some(128 * GIB)), 10);
    assert_eq!(compute_lint_parallelism(3, 64, Some(128 * GIB)), 3);
    assert_eq!(compute_lint_parallelism(10, 64, None), 2);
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
        true,
        false,
    );
    let has_jobs = cmd
        .get_envs()
        .any(|(key, _)| key == std::ffi::OsStr::new("CARGO_BUILD_JOBS"));
    assert!(!has_jobs);
}

#[test]
fn find_base_target_dir_prefers_workspace_root_manifest() {
    let _env_lock = crate::TEST_PROCESS_ENV_LOCK.lock().expect("env lock");
    let _clear = crate::EnvVarGuard::remove(crate::core::EnvKey::CargoTargetDir);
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
    assert_eq!(find_base_target_dir(&nested), tmp.path().join("target"));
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
#[test]
fn attestation_runs_cross_target_steps_concurrently() {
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
        cache_enabled: true,
        trust_inherited_soldr_env: false,
        concurrency: 2,
        inherited_jobs: true,
        step_jobs: 1,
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
        vec![(0, None), (1, None)],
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
            })
        },
    )
    .unwrap();
    assert_eq!(outcome.results.len(), 2);
    let second = second_launch.expect("second step launched");
    assert!(
        second < Duration::from_secs(8),
        "cross-target attestation steps were serialized: step 1 launched after {second:?}"
    );
}
