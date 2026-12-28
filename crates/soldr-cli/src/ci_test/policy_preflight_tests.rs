//! Unit tests verifying that `cargo-deny-bans`, `cargo-audit`, and
//! `cargo-machete` run at preflight (before `clippy`, `nextest-compile`, and
//! `nextest`) and short-circuit on failure across default, `--no-run`, and
//! `--skip-attested-lint` modes.

use super::tests::{
    fixture_plan_with_dylint_trees, posix_fixture_available, stage_with_deps, test_stage,
    RecordingHooks, ScriptSpawner, AUDIT_REPORT_ONLY,
};
use super::*;
use std::collections::BTreeMap;

#[test]
fn policy_dependency_validation_pins_every_stage_to_preflight() {
    let mut stages = [
        test_stage("cargo-deny-bans"),
        test_stage("cargo-audit"),
        test_stage("cargo-machete"),
    ];
    for stage in &mut stages {
        stage.depends_on = vec!["rustfmt".into(), "lint-ci".into()];
    }

    validate_policy_dependencies(&stages, false).expect("preflight join is valid");

    stages[1].depends_on = vec!["cargo-deny-bans".into()];
    let error = validate_policy_dependencies(&stages, false)
        .expect_err("the historical serial policy edge must be rejected");
    assert!(error.to_string().contains("cargo-audit"), "{error}");

    for stage in &mut stages {
        stage.depends_on.clear();
    }
    validate_policy_dependencies(&stages, true)
        .expect("root policy stages valid when skipping lint");

    stages[1].depends_on = vec!["nextest".into()];
    let error = validate_policy_dependencies(&stages, true)
        .expect_err("legacy post-nextest policy tail must be rejected");
    assert!(error.to_string().contains("cargo-audit"), "{error}");
}

#[test]
fn skip_attested_lint_contract_accepts_policy_preflight_and_rejects_lint_stages() {
    let directory = kernal_api::fs::TemporaryDirectory::new().expect("fixture dir");
    let mut plan = skip_attested_plan(directory.path(), false);
    validate_executor_contract(&plan).expect("valid --skip-attested-lint DAG");

    let no_run_plan = skip_attested_plan(directory.path(), true);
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
        stage_with_deps("cargo-deny-bans", &[], false),
        stage_with_deps("cargo-audit", &[], false),
        stage_with_deps("cargo-machete", &[], false),
        stage_with_deps(
            "clippy",
            &["cargo-deny-bans", "cargo-audit", "cargo-machete"],
            true,
        ),
        stage_with_deps("nextest-compile", &["clippy"], true),
        stage_with_deps("nextest", &["nextest-compile"], false),
    ];
    let err = validate_executor_contract(&with_clippy)
        .expect_err("lingering clippy stage must be rejected");
    assert!(err.to_string().contains("inventory drift"), "{err}");

    // Reject nextest-compile that bypasses policy preflight.
    plan.stages[3].depends_on.clear();
    let err = validate_executor_contract(&plan)
        .expect_err("nextest-compile bypassing policy preflight must be rejected");
    assert!(err.to_string().contains("nextest-compile"), "{err}");
}

fn default_plan(dir: &std::path::Path, no_run: bool) -> CiTestPlan {
    let mut plan = fixture_plan_with_dylint_trees(dir, dir, dir, dir);
    plan.no_run = no_run;
    let mut stages = vec![
        stage_with_deps("rustfmt", &[], false),
        stage_with_deps("lint-ci", &[], false),
        stage_with_deps("cargo-deny-bans", &["rustfmt", "lint-ci"], false),
        stage_with_deps("cargo-audit", &["rustfmt", "lint-ci"], false),
        stage_with_deps("cargo-machete", &["rustfmt", "lint-ci"], false),
        stage_with_deps(
            "clippy",
            &["cargo-deny-bans", "cargo-audit", "cargo-machete"],
            true,
        ),
        stage_with_deps("dylint-library-soldr_dylints", &["clippy"], true),
        stage_with_deps("dylint-workspace", &["dylint-library-soldr_dylints"], true),
    ];
    if !no_run {
        stages.push(stage_with_deps(
            "dylint-test-soldr_dylints",
            &["dylint-workspace"],
            true,
        ));
    }
    stages.push(stage_with_deps("nextest-compile", &["clippy"], true));
    if no_run {
        stages.push(stage_with_deps(
            "nextest-archive",
            &["nextest-compile", "dylint-workspace"],
            true,
        ));
    } else {
        stages.push(stage_with_deps("nextest", &["nextest-compile"], false));
    }
    plan.stages = stages;
    plan
}

fn skip_attested_plan(dir: &std::path::Path, no_run: bool) -> CiTestPlan {
    let mut plan = fixture_plan_with_dylint_trees(dir, dir, dir, dir);
    plan.skip_attested_lint = true;
    plan.no_run = no_run;
    if no_run {
        plan.archive_file = Some(dir.join("archive.tar.zst").display().to_string());
    }
    let terminal = if no_run {
        stage_with_deps("nextest-archive", &["nextest-compile"], true)
    } else {
        stage_with_deps("nextest", &["nextest-compile"], false)
    };
    plan.stages = vec![
        stage_with_deps("cargo-deny-bans", &[], false),
        stage_with_deps("cargo-audit", &[], false),
        stage_with_deps("cargo-machete", &[], false),
        stage_with_deps(
            "nextest-compile",
            &["cargo-deny-bans", "cargo-audit", "cargo-machete"],
            true,
        ),
        terminal,
    ];
    plan
}

#[test]
fn default_executor_contract_accepts_policy_preflight_and_rejects_legacy_tail() {
    let directory = kernal_api::fs::TemporaryDirectory::new().expect("fixture dir");
    let full = default_plan(directory.path(), false);
    validate_executor_contract(&full).expect("default policy-preflight DAG is valid");

    let compile_only = default_plan(directory.path(), true);
    validate_executor_contract(&compile_only).expect("--no-run policy-preflight DAG is valid");

    // Reject a plan where policy stages sit after nextest (the legacy tail layout).
    let mut legacy_tail = fixture_plan_with_dylint_trees(
        directory.path(),
        directory.path(),
        directory.path(),
        directory.path(),
    );
    legacy_tail.stages = vec![
        stage_with_deps("rustfmt", &[], false),
        stage_with_deps("lint-ci", &[], false),
        stage_with_deps("clippy", &["rustfmt", "lint-ci"], true),
        stage_with_deps("dylint-library-soldr_dylints", &["clippy"], true),
        stage_with_deps("dylint-workspace", &["dylint-library-soldr_dylints"], true),
        stage_with_deps("dylint-test-soldr_dylints", &["dylint-workspace"], true),
        stage_with_deps("nextest-compile", &["clippy"], true),
        stage_with_deps("nextest", &["nextest-compile"], false),
        stage_with_deps(
            "cargo-deny-bans",
            &["nextest", "dylint-test-soldr_dylints"],
            false,
        ),
        stage_with_deps(
            "cargo-audit",
            &["nextest", "dylint-test-soldr_dylints"],
            false,
        ),
        stage_with_deps(
            "cargo-machete",
            &["nextest", "dylint-test-soldr_dylints"],
            false,
        ),
    ];
    let err = validate_executor_contract(&legacy_tail)
        .expect_err("legacy post-nextest policy tail must be rejected");
    assert!(err.to_string().contains("inventory drift"), "{err}");

    // Reject clippy bypassing policy preflight.
    let mut clippy_bypass = default_plan(directory.path(), false);
    clippy_bypass.stages[5].depends_on = vec!["rustfmt".into(), "lint-ci".into()];
    let err = validate_executor_contract(&clippy_bypass)
        .expect_err("clippy bypassing policy preflight must be rejected");
    assert!(err.to_string().contains("clippy"), "{err}");
}

#[kernal_api::rt::tokio::test(crate = "kernal_api::rt::tokio")]
async fn default_mode_runs_policy_preflight_before_clippy_and_honors_report_only_audit() {
    if !posix_fixture_available() {
        return;
    }

    // 1. Happy path: rustfmt/lint-ci -> policy stages -> clippy.
    let ok_dir = kernal_api::fs::TemporaryDirectory::new().expect("ok dir");
    let ok_plan = default_plan(ok_dir.path(), false);
    let ok_spawner = ScriptSpawner {
        directory: ok_dir.path(),
        scripts: BTreeMap::from([
            ("rustfmt".into(), "touch \"$FIXTURE_DIR/rustfmt-done\"".into()),
            ("lint-ci".into(), "touch \"$FIXTURE_DIR/lint-ci-done\"".into()),
            (
                "cargo-deny-bans".into(),
                "[ -f \"$FIXTURE_DIR/rustfmt-done\" ] && [ -f \"$FIXTURE_DIR/lint-ci-done\" ] && touch \"$FIXTURE_DIR/deny-done\"".into(),
            ),
            (
                "cargo-audit".into(),
                "[ -f \"$FIXTURE_DIR/rustfmt-done\" ] && [ -f \"$FIXTURE_DIR/lint-ci-done\" ] && touch \"$FIXTURE_DIR/audit-done\"".into(),
            ),
            (
                "cargo-machete".into(),
                "[ -f \"$FIXTURE_DIR/rustfmt-done\" ] && [ -f \"$FIXTURE_DIR/lint-ci-done\" ] && touch \"$FIXTURE_DIR/machete-done\"".into(),
            ),
            (
                "clippy".into(),
                "[ -f \"$FIXTURE_DIR/deny-done\" ] && [ -f \"$FIXTURE_DIR/audit-done\" ] && [ -f \"$FIXTURE_DIR/machete-done\" ] && touch \"$FIXTURE_DIR/clippy-done\"".into(),
            ),
        ]),
    };
    let preflight = run_preflight_and_policy(&ok_spawner, &ok_plan, None)
        .await
        .expect("preflight + policy succeeds");
    assert_eq!(preflight, 0);
    assert!(ok_dir.path().join("deny-done").is_file());
    assert!(ok_dir.path().join("audit-done").is_file());
    assert!(ok_dir.path().join("machete-done").is_file());
    let clippy = run_group(&ok_spawner, &ok_plan, &["clippy"])
        .await
        .expect("clippy succeeds");
    assert_eq!(clippy, 0);
    assert!(ok_dir.path().join("clippy-done").is_file());

    // 2. Report-only cargo-audit finding does not block clippy.
    let warn_dir = kernal_api::fs::TemporaryDirectory::new().expect("warn dir");
    let warn_plan = default_plan(warn_dir.path(), false);
    let warn_spawner = ScriptSpawner {
        directory: warn_dir.path(),
        scripts: BTreeMap::from([
            ("rustfmt".into(), "exit 0".into()),
            ("lint-ci".into(), "exit 0".into()),
            ("cargo-deny-bans".into(), "exit 0".into()),
            ("cargo-audit".into(), "exit 1".into()),
            ("cargo-machete".into(), "exit 0".into()),
            ("clippy".into(), "touch \"$FIXTURE_DIR/clippy-ran\"".into()),
            (AUDIT_REPORT_ONLY.into(), String::new()),
        ]),
    };
    let code = run_preflight_and_policy(&warn_spawner, &warn_plan, None)
        .await
        .expect("report-only audit succeeds");
    assert_eq!(code, 0);
    let clippy = run_group(&warn_spawner, &warn_plan, &["clippy"])
        .await
        .expect("clippy runs");
    assert_eq!(clippy, 0);
    assert!(warn_dir.path().join("clippy-ran").is_file());
}

#[kernal_api::rt::tokio::test(crate = "kernal_api::rt::tokio")]
async fn default_mode_short_circuits_on_audit_or_preflight_failure() {
    if !posix_fixture_available() {
        return;
    }

    // 1. Short-circuit: a blocking cargo-audit failure returns non-zero before clippy runs.
    let fail_dir = kernal_api::fs::TemporaryDirectory::new().expect("fail dir");
    let fail_plan = default_plan(fail_dir.path(), false);
    let fail_spawner = ScriptSpawner {
        directory: fail_dir.path(),
        scripts: BTreeMap::from([
            ("rustfmt".into(), "exit 0".into()),
            ("lint-ci".into(), "exit 0".into()),
            (
                "cargo-deny-bans".into(),
                "sleep 30; touch \"$FIXTURE_DIR/deny-finished\"".into(),
            ),
            ("cargo-audit".into(), "exit 1".into()),
            (
                "cargo-machete".into(),
                "sleep 30; touch \"$FIXTURE_DIR/machete-finished\"".into(),
            ),
            (
                "clippy".into(),
                "touch \"$FIXTURE_DIR/clippy-should-not-run\"".into(),
            ),
        ]),
    };
    let started = Instant::now();
    let code = run_preflight_and_policy(&fail_spawner, &fail_plan, None)
        .await
        .expect("preflight short-circuit returns cleanly");
    assert_eq!(code, 1);
    assert!(
        started.elapsed() < Duration::from_secs(5),
        "sibling policy stages must be canceled promptly"
    );
    assert!(!fail_dir.path().join("clippy-should-not-run").exists());
    assert!(!fail_dir.path().join("deny-finished").exists());
    assert!(!fail_dir.path().join("machete-finished").exists());

    // 2. Preflight failure (rustfmt) short-circuits before policy stages ever spawn.
    let fmt_dir = kernal_api::fs::TemporaryDirectory::new().expect("fmt dir");
    let fmt_plan = default_plan(fmt_dir.path(), false);
    let fmt_spawner = ScriptSpawner {
        directory: fmt_dir.path(),
        scripts: BTreeMap::from([
            ("rustfmt".into(), "exit 2".into()),
            ("lint-ci".into(), "sleep 30".into()),
            (
                "cargo-audit".into(),
                "touch \"$FIXTURE_DIR/audit-should-not-run\"".into(),
            ),
            ("cargo-deny-bans".into(), "exit 0".into()),
            ("cargo-machete".into(), "exit 0".into()),
        ]),
    };
    let code = run_preflight_and_policy(&fmt_spawner, &fmt_plan, None)
        .await
        .expect("rustfmt failure short-circuits");
    assert_eq!(code, 2);
    assert!(!fmt_dir.path().join("audit-should-not-run").exists());
}

#[kernal_api::rt::tokio::test(crate = "kernal_api::rt::tokio")]
async fn skip_attested_lint_runs_policy_before_nextest_compile_and_short_circuits_on_failure() {
    if !posix_fixture_available() {
        return;
    }

    // 1. Happy path: policy preflight -> nextest-compile -> nextest.
    let ok_dir = kernal_api::fs::TemporaryDirectory::new().expect("ok dir");
    let ok_plan = skip_attested_plan(ok_dir.path(), false);
    let ok_spawner = ScriptSpawner {
        directory: ok_dir.path(),
        scripts: BTreeMap::from([
            (
                "cargo-deny-bans".into(),
                "touch \"$FIXTURE_DIR/deny-done\"".into(),
            ),
            (
                "cargo-audit".into(),
                "touch \"$FIXTURE_DIR/audit-done\"".into(),
            ),
            (
                "cargo-machete".into(),
                "touch \"$FIXTURE_DIR/machete-done\"".into(),
            ),
            (
                "nextest-compile".into(),
                "[ -f \"$FIXTURE_DIR/deny-done\" ] && [ -f \"$FIXTURE_DIR/audit-done\" ] && [ -f \"$FIXTURE_DIR/machete-done\" ] && touch \"$FIXTURE_DIR/compile-done\"".into(),
            ),
            (
                "nextest".into(),
                "[ -f \"$FIXTURE_DIR/compile-done\" ] && touch \"$FIXTURE_DIR/nextest-done\"".into(),
            ),
        ]),
    };
    let mut hooks = RecordingHooks::default();
    let code = run_skip_attested_lint_stages(&ok_spawner, &ok_plan, &mut hooks)
        .await
        .expect("--skip-attested-lint happy path");
    assert_eq!(code, 0);
    assert!(ok_dir.path().join("nextest-done").is_file());
    assert_eq!(hooks.events, ["before nextest", "after nextest"]);

    // 2. Short-circuit in both normal and --no-run modes on blocking cargo-audit failure.
    for no_run in [false, true] {
        let fail_dir = kernal_api::fs::TemporaryDirectory::new().expect("fail dir");
        let fail_plan = skip_attested_plan(fail_dir.path(), no_run);
        let fail_spawner = ScriptSpawner {
            directory: fail_dir.path(),
            scripts: BTreeMap::from([
                ("cargo-deny-bans".into(), "sleep 30".into()),
                ("cargo-audit".into(), "exit 1".into()),
                ("cargo-machete".into(), "sleep 30".into()),
                (
                    "nextest-compile".into(),
                    "touch \"$FIXTURE_DIR/compile-should-not-run\"".into(),
                ),
                (
                    "nextest".into(),
                    "touch \"$FIXTURE_DIR/nextest-should-not-run\"".into(),
                ),
                (
                    "nextest-archive".into(),
                    "touch \"$FIXTURE_DIR/archive-should-not-run\"".into(),
                ),
            ]),
        };
        let mut hooks = RecordingHooks::default();
        let started = Instant::now();
        let code = run_skip_attested_lint_stages(&fail_spawner, &fail_plan, &mut hooks)
            .await
            .expect("policy failure short-circuits cleanly");
        assert_eq!(code, 1, "no_run={no_run}");
        assert!(
            started.elapsed() < Duration::from_secs(5),
            "no_run={no_run}"
        );
        assert!(!fail_dir.path().join("compile-should-not-run").exists());
        assert!(!fail_dir.path().join("nextest-should-not-run").exists());
        assert!(!fail_dir.path().join("archive-should-not-run").exists());
        assert!(hooks.events.is_empty());
    }

    // 3. Report-only cargo-audit finding lets nextest-compile and nextest proceed.
    let warn_dir = kernal_api::fs::TemporaryDirectory::new().expect("warn dir");
    let warn_plan = skip_attested_plan(warn_dir.path(), false);
    let warn_spawner = ScriptSpawner {
        directory: warn_dir.path(),
        scripts: BTreeMap::from([
            ("cargo-deny-bans".into(), "exit 0".into()),
            ("cargo-audit".into(), "exit 1".into()),
            ("cargo-machete".into(), "exit 0".into()),
            ("nextest-compile".into(), "exit 0".into()),
            (
                "nextest".into(),
                "touch \"$FIXTURE_DIR/nextest-ran\"".into(),
            ),
            (AUDIT_REPORT_ONLY.into(), String::new()),
        ]),
    };
    let mut hooks = RecordingHooks::default();
    let code = run_skip_attested_lint_stages(&warn_spawner, &warn_plan, &mut hooks)
        .await
        .expect("report-only audit proceeds to nextest");
    assert_eq!(code, 0);
    assert!(warn_dir.path().join("nextest-ran").is_file());
    assert_eq!(hooks.events, ["before nextest", "after nextest"]);
}
