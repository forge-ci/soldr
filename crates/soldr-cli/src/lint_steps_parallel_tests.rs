use super::*;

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
fn parallelism_stays_serial_on_small_or_low_memory_hosts_and_scales_up() {
    assert_eq!(compute_lint_parallelism(1, 64, Some(64 * GIB)), 1);
    assert_eq!(compute_lint_parallelism(6, 2, Some(64 * GIB)), 1);
    assert_eq!(compute_lint_parallelism(6, 8, Some(7 * GIB)), 1);
    assert_eq!(compute_lint_parallelism(6, 4, Some(16 * GIB)), 2);
    assert_eq!(compute_lint_parallelism(6, 8, Some(32 * GIB)), 3);
    assert_eq!(compute_lint_parallelism(10, 64, Some(128 * GIB)), 6);
    assert_eq!(compute_lint_parallelism(3, 64, Some(128 * GIB)), 3);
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
fn per_step_build_jobs_divides_host_cpus_without_starving_workers() {
    assert_eq!(per_step_build_jobs(8, 2), 6);
    assert_eq!(per_step_build_jobs(8, 4), 3);
    assert_eq!(per_step_build_jobs(64, 6), 16);
    assert_eq!(per_step_build_jobs(4, 4), 2);
}

#[test]
fn find_base_target_dir_prefers_workspace_root_manifest() {
    let _env_lock = crate::TEST_PROCESS_ENV_LOCK.lock().expect("env lock");
    let _clear = crate::EnvVarGuard::remove("CARGO_TARGET_DIR");
    let tmp = tempfile::tempdir().expect("tmpdir");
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
