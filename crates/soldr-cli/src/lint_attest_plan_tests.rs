use super::*;

#[kernal_api::rt::tokio::test(crate = "kernal_api::rt::tokio")]
async fn local_lanes_start_during_rust_request_and_join_on_remote_failure() {
    if crate::platform::host::facts::os() == crate::platform::host::facts::HostOs::Windows {
        return;
    }
    let repo = kernal_api::fs::TemporaryDirectory::new().unwrap();
    let local_steps = [
        (PlanStepKind::Guard, "guard"),
        (PlanStepKind::PythonLint, "python"),
    ]
    .into_iter()
    .map(|(kind, label)| AttestPlanStep {
        gate: label.into(),
        kind,
        label: label.into(),
        tool: "sh".into(),
        target: "all".into(),
        argv: vec!["/bin/sh".into(), "-c".into(), format!(": > {label}")],
    })
    .collect();
    let result = execute_with_local_steps(repo.path().to_owned(), local_steps, async {
        kernal_api::rt::tokio::time::timeout(std::time::Duration::from_secs(10), async {
            while !["guard", "python"]
                .iter()
                .all(|name| repo.path().join(name).exists())
            {
                kernal_api::rt::tokio::time::sleep(std::time::Duration::from_millis(10)).await;
            }
        })
        .await
        .expect("local steps must start before the Rust request finishes");
        remote_step_evidence(1, None)
    })
    .await;
    assert!(result
        .unwrap_err()
        .to_string()
        .contains("without publishing step evidence"));
}

const NINE_TRIPLES: [&str; 9] = [
    "x86_64-pc-windows-msvc",
    "x86_64-pc-windows-gnu",
    "aarch64-pc-windows-msvc",
    "x86_64-apple-darwin",
    "aarch64-apple-darwin",
    "x86_64-unknown-linux-gnu",
    "aarch64-unknown-linux-gnu",
    "x86_64-unknown-linux-musl",
    "aarch64-unknown-linux-musl",
];

fn write_nine_target_workspace(dir: &Path) {
    let targets_toml = NINE_TRIPLES
        .iter()
        .map(|t| format!("    \"{t}\","))
        .collect::<Vec<_>>()
        .join("\n");
    fs::write(
        dir.join("Cargo.toml"),
        format!(
            "[workspace]\nmembers = []\n\n[workspace.metadata.soldr]\ntargets = [\n{targets_toml}\n]\n"
        ),
    )
    .unwrap();
}

#[test]
fn plan_matches_nine_target_push_gate_contract_and_argvs() {
    let dir = kernal_api::fs::TemporaryDirectory::new().unwrap();
    write_nine_target_workspace(dir.path());
    let host = "x86_64-unknown-linux-gnu";
    let opts = AttestPlanOptions {
        with_guards: true,
        base_ref: Some("abc1234".into()),
        python_changed: Some(true),
        with_python_tests: true,
        ..Default::default()
    };
    let plan = build_plan(dir.path(), host, &opts).unwrap();

    assert_eq!(plan.targets.len(), 9);
    assert_eq!(plan.targets[0], host);

    let rust_steps: Vec<&AttestPlanStep> = plan
        .steps
        .iter()
        .filter(|s| s.kind == PlanStepKind::RustCompile)
        .collect();
    assert_eq!(rust_steps.len(), 18);

    // Host clippy omits --target and includes --workspace --all-targets -- -D warnings.
    assert_eq!(rust_steps[0].gate, format!("rust/{host}/clippy"));
    assert_eq!(
        rust_steps[0].argv,
        vec![
            "clippy",
            "--workspace",
            "--all-targets",
            "--",
            "-D",
            "warnings"
        ]
    );

    // Cross clippy includes --target <triple>.
    assert_eq!(rust_steps[1].gate, "rust/x86_64-pc-windows-msvc/clippy");
    assert_eq!(
        rust_steps[1].argv,
        vec![
            "clippy",
            "--workspace",
            "--all-targets",
            "--target",
            "x86_64-pc-windows-msvc",
            "--",
            "-D",
            "warnings"
        ]
    );

    // Host dylint omits --target.
    assert_eq!(rust_steps[9].gate, format!("rust/{host}/dylint"));
    assert_eq!(
        rust_steps[9].argv,
        vec!["dylint", "--all", "--", "--workspace", "--all-targets"]
    );

    // Cross dylint includes --target <triple>.
    assert_eq!(rust_steps[10].gate, "rust/x86_64-pc-windows-msvc/dylint");
    assert_eq!(
        rust_steps[10].argv,
        vec![
            "dylint",
            "--all",
            "--",
            "--workspace",
            "--all-targets",
            "--target",
            "x86_64-pc-windows-msvc"
        ]
    );

    // Guards, Python lint, and Python tests are all scheduled in the same plan.
    assert!(plan
        .required_gates
        .contains(&"general/all/lint-policy".to_owned()));
    assert!(plan
        .required_gates
        .contains(&"python/all/ruff-format".to_owned()));
    assert!(plan
        .required_gates
        .contains(&"python/all/ruff-check".to_owned()));
    assert!(plan
        .required_gates
        .contains(&"python/all/basedpyright".to_owned()));
    assert!(plan.required_gates.contains(&"python/all/tests".to_owned()));
}

#[test]
fn report_never_authorizes_on_failed_skipped_missing_or_scope_mismatched_gates() {
    let dir = kernal_api::fs::TemporaryDirectory::new().unwrap();
    write_nine_target_workspace(dir.path());
    let host = "x86_64-unknown-linux-gnu";
    let plan = build_plan(dir.path(), host, &AttestPlanOptions::default()).unwrap();

    let passing_steps: Vec<StepEvidence> = plan
        .steps
        .iter()
        .map(|step| StepEvidence {
            gate: Some(step.gate.clone()),
            label: step.label.clone(),
            tool: step.tool.clone(),
            target: step.target.clone(),
            args: step.argv.clone(),
            status: StepStatus::Passed,
            exit_code: Some(0),
            duration_ms: 40,
            reason: None,
        })
        .collect();

    // Full pass authorizes.
    let ok = evaluate_plan_report(&plan, passing_steps.clone());
    assert!(ok.authorized);
    assert_eq!(ok.exit_code, 0);

    // Missing one gate refuses authorization.
    let mut missing = passing_steps.clone();
    missing.pop();
    let report = evaluate_plan_report(&plan, missing);
    assert!(!report.authorized);
    assert_eq!(report.missing_gates.len(), 1);
    assert_ne!(report.exit_code, 0);

    // Skipped gate refuses authorization.
    let mut skipped = passing_steps.clone();
    skipped[2].status = StepStatus::Skipped;
    let report = evaluate_plan_report(&plan, skipped);
    assert!(!report.authorized);
    assert_eq!(report.skipped_gates, vec![plan.steps[2].gate.clone()]);

    // Failed gate refuses authorization.
    let mut failed = passing_steps.clone();
    failed[0].status = StepStatus::Failed;
    failed[0].exit_code = Some(101);
    let report = evaluate_plan_report(&plan, failed);
    assert!(!report.authorized);
    assert_eq!(report.failed_gates, vec![plan.steps[0].gate.clone()]);
    assert_eq!(report.exit_code, 101);

    // Scope-mismatched gate (missing -D warnings) refuses authorization even if exit_code == 0.
    let mut bad_scope = passing_steps;
    bad_scope[0].args.retain(|a| a != "warnings");
    let report = evaluate_plan_report(&plan, bad_scope);
    assert!(!report.authorized);
    assert_eq!(
        report.scope_mismatched_gates,
        vec![plan.steps[0].gate.clone()]
    );
}

#[test]
fn parse_options_validates_flags_and_rejects_unknown() {
    let parsed = AttestPlanOptions::parse(&[
        "--explain-plan".into(),
        "--format=json".into(),
        "--base-ref".into(),
        "origin/main".into(),
        "--with-guards".into(),
        "--python-changed".into(),
        "--with-python-tests".into(),
        "--report-out=/tmp/report.json".into(),
    ])
    .unwrap();
    assert!(parsed.explain_plan);
    assert!(parsed.json);
    assert_eq!(parsed.base_ref.as_deref(), Some("origin/main"));
    assert!(parsed.with_guards);
    assert_eq!(parsed.python_changed, Some(true));
    assert!(parsed.with_python_tests);
    assert_eq!(parsed.report_out, Some(PathBuf::from("/tmp/report.json")));

    assert!(AttestPlanOptions::parse(&["--bogus".into()]).is_err());
    assert!(AttestPlanOptions::parse(&["--format".into(), "xml".into()]).is_err());
}

#[test]
fn ruff_steps_scan_the_same_trees_as_ci_lint() {
    // CI's Lint job runs ruff over `ci/local_gate.py` PY_DIRS, never `.`;
    // scanning `.` pulled vendored and fixture trees into the attested gate.
    let gate = include_str!("../../../ci/local_gate.py");
    let start = gate.find("PY_DIRS = (").expect("PY_DIRS in local_gate.py");
    let body = &gate[start..start + gate[start..].find(')').expect("PY_DIRS close")];
    let ci_dirs: Vec<&str> = body.split('"').skip(1).step_by(2).collect();
    assert_eq!(ci_dirs, PY_DIRS.to_vec());
    for (gate, _, argv) in python_lint_steps() {
        if gate.contains("ruff") {
            assert!(!argv.contains(&"."), "{gate} must not scan `.`: {argv:?}");
            assert!(argv.ends_with(&PY_DIRS), "{gate}: {argv:?}");
        }
    }
}

// soldr#5261: `rust/all/ci-static` promises formatting, so the plan must run
// rustfmt and refuse to authorize without it.
#[test]
fn plan_requires_rustfmt_for_the_ci_static_gate() {
    let dir = kernal_api::fs::TemporaryDirectory::new().unwrap();
    write_nine_target_workspace(dir.path());
    let plan = build_plan(
        dir.path(),
        "x86_64-unknown-linux-gnu",
        &AttestPlanOptions::default(),
    )
    .unwrap();

    let gate = "rust/all/ci-static".to_owned();
    assert!(plan.required_gates.contains(&gate));
    let step = plan
        .steps
        .iter()
        .find(|step| step.gate == gate)
        .expect("a step proves the gate");
    assert_eq!(
        step.argv,
        ["soldr", "cargo", "fmt", "--all", "--", "--check"]
    );
    let report = evaluate_plan_report(&plan, Vec::new());
    assert!(report.missing_gates.contains(&gate));
}
