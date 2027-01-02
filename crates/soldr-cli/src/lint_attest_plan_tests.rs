use super::*;
use crate::git_fixture::Fixture;
use std::time::Instant;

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
        covered_gates: Vec::new(),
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
            "[workspace]\nmembers = []\n\n\
             [workspace.metadata.soldr]\ntargets = [\n{targets_toml}\n]\n\n\
             [workspace.metadata.soldr.lint]\ndylint_targets = [\"lib\", \"bins\"]\n"
        ),
    )
    .unwrap();
}

fn write_local_gate_toml(dir: &Path) {
    fs::write(
        dir.join("local-gate.toml"),
        include_str!("../../../local-gate.toml"),
    )
    .unwrap();
}

fn make_trailer(gate: &str, tree: &str, parents: &[String], lane: &str) -> String {
    let mut body = BTreeMap::new();
    body.insert("at", serde_json::json!(1_798_000_000u64));
    body.insert("gate", serde_json::json!(gate));
    body.insert("host", serde_json::json!("linux-x86_64"));
    body.insert("key", serde_json::json!(""));
    body.insert("lane", serde_json::json!(lane));
    body.insert("parents", serde_json::json!(parents));
    body.insert("secs", serde_json::json!(12u64));
    body.insert("tree", serde_json::json!(tree));
    body.insert("v", serde_json::json!(1u64));
    body.insert("via", serde_json::json!("run"));
    let canonical = serde_json::to_string(&body).unwrap();
    let payload = format!("{tree}\n{}\n{canonical}", parents.join(","));
    let stamp =
        kernal_api::hash::Sha256Hasher::digest(payload.as_bytes()).to_hex()[..32].to_owned();
    body.insert("stamp", serde_json::json!(stamp));
    format!("Ci-Attestation: {}", serde_json::to_string(&body).unwrap())
}

fn drive_fixture<F: std::future::Future>(future: F) -> F::Output {
    crate::cli_runtime::drive_sync(future, crate::platform::wait::PROBE).expect("drive git fixture")
}

fn seed_git_repo(dir: &Path, attest_base: bool) -> String {
    drive_fixture(async {
        let git = Fixture(dir);
        git.init().await;
        write_nine_target_workspace(dir);
        write_local_gate_toml(dir);
        fs::create_dir_all(dir.join("crates/soldr-cli/src")).unwrap();
        fs::write(
            dir.join("crates/soldr-cli/Cargo.toml"),
            "[package]\nname = \"soldr-cli\"\nversion = \"0.1.0\"\n",
        )
        .unwrap();
        fs::write(dir.join("crates/soldr-cli/src/lib.rs"), "pub fn ok() {}\n").unwrap();
        fs::create_dir_all(dir.join("crates/soldr-platform/src")).unwrap();
        fs::write(
            dir.join("crates/soldr-platform/Cargo.toml"),
            "[package]\nname = \"soldr-platform\"\nversion = \"0.1.0\"\n",
        )
        .unwrap();
        fs::write(
            dir.join("crates/soldr-platform/src/lib.rs"),
            "pub fn plat() {}\n",
        )
        .unwrap();
        fs::create_dir_all(dir.join("src/soldr")).unwrap();
        for py in scope::WHEEL_BUNDLE_EMBEDDED_PY {
            fs::write(dir.join(py), "# embedded\n").unwrap();
        }
        fs::write(dir.join("src/soldr/__init__.py"), "# package\n").unwrap();
        fs::create_dir_all(dir.join("docs")).unwrap();
        fs::write(dir.join("docs/notes.md"), "base\n").unwrap();
        git.commit("base").await;
        if attest_base {
            let tree = git.tree().await;
            let mut trailers = Vec::new();
            for target in NINE_TRIPLES {
                trailers.push(make_trailer(
                    &format!("rust/{target}/clippy"),
                    &tree,
                    &[],
                    "rust",
                ));
                trailers.push(make_trailer(
                    &format!("rust/{target}/dylint"),
                    &tree,
                    &[],
                    "rust",
                ));
            }
            let msg = format!("base\n\n{}", trailers.join("\n"));
            git.amend(&msg).await;
        }
        let base_sha = git.head().await;
        git.branch("topic").await;
        base_sha
    })
}

fn expand_evidence(plan: &AttestationPlan) -> Vec<StepEvidence> {
    let mut out = Vec::new();
    for step in &plan.steps {
        if step.covered_gates.is_empty() {
            out.push(StepEvidence {
                gate: Some(step.gate.clone()),
                label: step.label.clone(),
                tool: step.tool.clone(),
                target: step.target.clone(),
                args: step.argv.clone(),
                status: StepStatus::Passed,
                exit_code: Some(0),
                duration_ms: 40,
                reason: None,
            });
        } else {
            for gate in &step.covered_gates {
                let target = gate
                    .strip_prefix("rust/")
                    .and_then(|rest| rest.rsplit_once('/'))
                    .map_or(step.target.as_str(), |(t, _)| t)
                    .to_owned();
                out.push(StepEvidence {
                    gate: Some(gate.clone()),
                    label: step.label.clone(),
                    tool: step.tool.clone(),
                    target,
                    args: step.argv.clone(),
                    status: StepStatus::Passed,
                    exit_code: Some(0),
                    duration_ms: 40,
                    reason: None,
                });
            }
        }
    }
    for gate in &plan.proof_covered_gates {
        let target = gate
            .strip_prefix("rust/")
            .and_then(|rest| rest.strip_suffix("/dylint"))
            .unwrap_or("all")
            .to_owned();
        out.push(StepEvidence {
            gate: Some(gate.clone()),
            label: format!("dylint --target {target}"),
            tool: "dylint".into(),
            target,
            args: Vec::new(),
            status: StepStatus::Passed,
            exit_code: Some(0),
            duration_ms: 0,
            reason: plan.cross_dylint_skip_reason.clone(),
        });
    }
    out
}

#[test]
fn plan_restores_orthogonal_clippy_dylint_targets_and_linux_batching() {
    let dir = kernal_api::fs::TemporaryDirectory::new().unwrap();
    write_nine_target_workspace(dir.path());
    let host = "x86_64-unknown-linux-gnu";
    let ordered = resolve_ordered_targets(dir.path(), host).unwrap();
    let plan = build_plan_with_decision(
        dir.path(),
        host,
        &AttestPlanOptions::default(),
        ordered,
        false,
        scope::RustPlanDecision::Compile {
            cross_dylint_skip_reason: None,
            kernal_api_changed: false,
        },
    )
    .unwrap();

    assert_eq!(plan.targets.len(), 9);
    assert_eq!(plan.targets[0], host);

    let rust_steps: Vec<&AttestPlanStep> = plan
        .steps
        .iter()
        .filter(|s| s.kind == PlanStepKind::RustCompile)
        .collect();

    // Longest-first: host clippy and host dylint are first.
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
    assert_eq!(rust_steps[1].gate, format!("rust/{host}/dylint"));
    assert_eq!(
        rust_steps[1].argv,
        vec!["dylint", "--all", "--", "--workspace", "--lib", "--bins"]
    );

    // #4779 orthogonal Clippy scopes + Linux secondary batching.
    let win_clippy = rust_steps
        .iter()
        .find(|s| s.gate == "rust/x86_64-pc-windows-msvc/clippy")
        .unwrap();
    assert!(win_clippy.argv.contains(&"--all-targets".to_owned()));

    let mac_clippy = rust_steps
        .iter()
        .find(|s| s.gate == "rust/aarch64-apple-darwin/clippy")
        .unwrap();
    assert!(mac_clippy.argv.contains(&"--lib".to_owned()));
    assert!(mac_clippy.argv.contains(&"--bins".to_owned()));
    assert!(!mac_clippy.argv.contains(&"--all-targets".to_owned()));

    let linux_batch = rust_steps
        .iter()
        .find(|s| s.gate == "rust/linux-batch-platform/clippy")
        .expect("aarch64-linux-gnu and x86_64-linux-musl must batch");
    assert_eq!(
        linux_batch.covered_gates,
        vec![
            "rust/aarch64-unknown-linux-gnu/clippy",
            "rust/x86_64-unknown-linux-musl/clippy"
        ]
    );
    assert!(linux_batch.argv.contains(&"soldr-platform".to_owned()));
    assert!(!linux_batch.argv.contains(&"kernal-api".to_owned()));

    // Passing evidence for the batched orthogonal plan authorizes cleanly.
    let report = evaluate_plan_report(&plan, expand_evidence(&plan));
    assert!(
        report.authorized,
        "orthogonal batched plan must authorize: {report:?}"
    );
}

#[test]
fn plan_includes_py_policy_lint_stringly_and_spawns_zero_bare_python3() {
    let dir = kernal_api::fs::TemporaryDirectory::new().unwrap();
    write_nine_target_workspace(dir.path());
    fs::write(dir.path().join("test.py"), "").unwrap();
    fs::write(
        dir.path().join("ci.toml"),
        "linter = \"forge-ci/ci.yml@3819e0d5ec81ffb5cf77dae5749afc4433f49f77\"\n",
    )
    .unwrap();
    let host = "x86_64-unknown-linux-gnu";
    let opts = AttestPlanOptions {
        with_guards: true,
        base_ref: Some("abc1234".into()),
        python_changed: Some(true),
        with_python_tests: true,
        ..Default::default()
    };
    let ordered = resolve_ordered_targets(dir.path(), host).unwrap();
    let plan = build_plan_with_decision(
        dir.path(),
        host,
        &opts,
        ordered,
        false,
        scope::RustPlanDecision::Compile {
            cross_dylint_skip_reason: None,
            kernal_api_changed: false,
        },
    )
    .unwrap();

    for required in [
        "general/all/lint-policy",
        "python/all/ruff-format",
        "python/all/ruff-check",
        "python/all/pyrighter",
        "python/all/py-policy",
        "python/all/lint-stringly",
        "python/all/tests",
    ] {
        assert!(
            plan.required_gates.contains(&required.to_owned()),
            "missing required gate {required}"
        );
    }

    let ci = plan
        .steps
        .iter()
        .find(|s| s.gate == "general/all/ci-lint")
        .unwrap();
    assert!(ci
        .argv
        .iter()
        .any(|a| a.ends_with("3819e0d5ec81ffb5cf77dae5749afc4433f49f77")));
    assert!(ci.argv.iter().any(|a| a == "precheck"));
    assert!(!ci.argv.iter().any(|a| a == "--workflow-only"));
    let mut evidence = expand_evidence(&plan);
    assert!(evaluate_plan_report(&plan, evidence.clone()).authorized);
    evidence.retain(|step| step.gate.as_deref() != Some("general/all/ci-lint"));
    let missing = evaluate_plan_report(&plan, evidence);
    assert!(!missing.authorized);
    assert_eq!(missing.missing_gates, ["general/all/ci-lint"]);
    let py_policy = plan
        .steps
        .iter()
        .find(|s| s.gate == "python/all/py-policy")
        .expect("PY-002 step");
    assert!(py_policy.argv.iter().any(|a| a == "ci-lint"));
    assert!(py_policy
        .argv
        .iter()
        .any(|a| a.contains("3819e0d5ec81ffb5cf77dae5749afc4433f49f77")));

    for step in &plan.steps {
        assert_ne!(
            step.argv.first().map(String::as_str),
            Some("python3"),
            "step {} must not spawn bare python3: {:?}",
            step.gate,
            step.argv
        );
    }
}

#[test]
fn non_platform_rust_diff_skips_cross_dylint_and_requires_host_dylint_proof() {
    let dir = kernal_api::fs::TemporaryDirectory::new().unwrap();
    let base = seed_git_repo(dir.path(), true);
    fs::write(
        dir.path().join("crates/soldr-cli/src/lib.rs"),
        "pub fn ok() { let _ = 1; }\n",
    )
    .unwrap();
    drive_fixture(Fixture(dir.path()).commit("touch cli"));

    let host = "x86_64-unknown-linux-gnu";
    let ordered = resolve_ordered_targets(dir.path(), host).unwrap();
    let decision = scope::decide_rust_plan(
        dir.path(),
        Some(&base),
        &ordered,
        scope::AttestPlanEnvConfig::default(),
    );
    assert!(
        matches!(
            &decision,
            scope::RustPlanDecision::Compile {
                cross_dylint_skip_reason: Some(_),
                kernal_api_changed: false
            }
        ),
        "expected #3787 cross-dylint skip, got {decision:?}"
    );

    let plan = build_plan_with_decision(
        dir.path(),
        host,
        &AttestPlanOptions {
            base_ref: Some(base),
            ..Default::default()
        },
        ordered,
        false,
        decision,
    )
    .unwrap();

    // Only host dylint executes; all 8 cross dylint gates are proof-covered.
    let dylint_steps: Vec<&AttestPlanStep> =
        plan.steps.iter().filter(|s| s.tool == "dylint").collect();
    assert_eq!(dylint_steps.len(), 1);
    assert_eq!(dylint_steps[0].gate, format!("rust/{host}/dylint"));
    assert_eq!(plan.proof_covered_gates.len(), 8);

    // Authorizes when host dylint passed.
    let evidence = expand_evidence(&plan);
    assert!(evaluate_plan_report(&plan, evidence.clone()).authorized);

    // Refuses authorization if host dylint failed, even if proof-covered rows claim passed!
    let mut bad_host = evidence;
    let host_row = bad_host
        .iter_mut()
        .find(|s| s.gate.as_deref() == Some("rust/x86_64-unknown-linux-gnu/dylint"))
        .unwrap();
    host_row.status = StepStatus::Failed;
    host_row.exit_code = Some(1);
    let report = evaluate_plan_report(&plan, bad_host);
    assert!(!report.authorized);
    assert!(report
        .failed_gates
        .contains(&"rust/aarch64-apple-darwin/dylint".to_owned()));
}

#[test]
fn red_modifying_any_wheel_bundle_embedded_python_or_rust_never_hits_unchanged() {
    let host = "x86_64-unknown-linux-gnu";
    for sensitive in [
        "src/soldr/_bundle_bins.py",
        "src/soldr/_async_process.py",
        "src/soldr/_soldr_manifest.py",
        "src/soldr/_soldr_client.py",
        "src/soldr/_env.py",
        "src/soldr/_env_keys.py",
        "crates/soldr-cli/src/lib.rs",
        "Cargo.toml",
    ] {
        let dir = kernal_api::fs::TemporaryDirectory::new().unwrap();
        let base = seed_git_repo(dir.path(), true);
        let full_path = dir.path().join(sensitive);
        let mut contents = fs::read_to_string(&full_path).unwrap();
        contents.push_str("\n# modified\n");
        fs::write(&full_path, contents).unwrap();
        drive_fixture(Fixture(dir.path()).commit(&format!("edit {sensitive}")));

        let ordered = resolve_ordered_targets(dir.path(), host).unwrap();
        let decision = scope::decide_rust_plan(
            dir.path(),
            Some(&base),
            &ordered,
            scope::AttestPlanEnvConfig::default(),
        );
        assert!(
            matches!(decision, scope::RustPlanDecision::Compile { .. }),
            "RED: editing {sensitive} must NEVER hit rust/all/unchanged, got {decision:?}"
        );
    }
}

#[test]
fn red_unverified_or_tampered_base_fails_closed_on_docs_only_diff() {
    let host = "x86_64-unknown-linux-gnu";

    // 1. Missing base attestation -> fail closed.
    let dir = kernal_api::fs::TemporaryDirectory::new().unwrap();
    let base = seed_git_repo(dir.path(), false);
    fs::write(dir.path().join("docs/notes.md"), "docs change\n").unwrap();
    drive_fixture(Fixture(dir.path()).commit("docs only"));
    let ordered = resolve_ordered_targets(dir.path(), host).unwrap();
    let decision = scope::decide_rust_plan(
        dir.path(),
        Some(&base),
        &ordered,
        scope::AttestPlanEnvConfig::default(),
    );
    assert!(
        matches!(decision, scope::RustPlanDecision::Compile { .. }),
        "RED: unverified base must fail closed, got {decision:?}"
    );

    // 2. Tampered base attestation -> fail closed.
    let dir2 = kernal_api::fs::TemporaryDirectory::new().unwrap();
    let _ = seed_git_repo(dir2.path(), true);
    let tampered_base = drive_fixture(async {
        let git = Fixture(dir2.path());
        git.switch("main").await;
        let orig_msg = git.message().await;
        let tampered_msg = orig_msg.replacen("\"via\":\"run\"", "\"via\":\"reused\"", 1);
        git.amend(&tampered_msg).await;
        let tampered_base = git.head().await;
        git.branch("topic-tampered").await;
        fs::write(dir2.path().join("docs/notes.md"), "docs change\n").unwrap();
        git.commit("docs only").await;
        tampered_base
    });
    let decision2 = scope::decide_rust_plan(
        dir2.path(),
        Some(&tampered_base),
        &ordered,
        scope::AttestPlanEnvConfig::default(),
    );
    assert!(
        matches!(decision2, scope::RustPlanDecision::Compile { .. }),
        "RED: tampered base attestation must fail closed, got {decision2:?}"
    );
}

#[test]
fn green_docs_workflow_and_non_embedded_python_diff_against_verified_base_hits_rust_unchanged() {
    let dir = kernal_api::fs::TemporaryDirectory::new().unwrap();
    let base = seed_git_repo(dir.path(), true);
    let host = "x86_64-unknown-linux-gnu";

    fs::write(dir.path().join("docs/notes.md"), "updated docs\n").unwrap();
    fs::write(dir.path().join("src/soldr/__init__.py"), "# non-embedded\n").unwrap();
    fs::create_dir_all(dir.path().join(".github/workflows")).unwrap();
    fs::write(dir.path().join(".github/workflows/ci.yml"), "name: CI\n").unwrap();
    drive_fixture(Fixture(dir.path()).commit("docs + non-embedded py"));

    let started = Instant::now();
    let ordered = resolve_ordered_targets(dir.path(), host).unwrap();
    let decision = scope::decide_rust_plan(
        dir.path(),
        Some(&base),
        &ordered,
        scope::AttestPlanEnvConfig::default(),
    );
    assert_eq!(
        decision,
        scope::RustPlanDecision::UnchangedFastPath {
            base_sha: base.clone(),
            trust: scope::BaseTrust::CryptographicTrailers,
        }
    );
    let plan = build_plan_with_decision(
        dir.path(),
        host,
        &AttestPlanOptions {
            base_ref: Some(base),
            ..Default::default()
        },
        ordered,
        false,
        decision,
    )
    .unwrap();
    assert!(started.elapsed().as_secs() < 5);
    assert!(plan.rust_unchanged_reason.is_some());
    assert!(plan
        .steps
        .iter()
        .all(|s| !matches!(s.kind, PlanStepKind::RustCompile | PlanStepKind::Format)));
    assert_eq!(
        plan.required_gates,
        vec!["rust/all/unchanged", "general/all/ci-lint"]
    );
    let ci = plan
        .steps
        .iter()
        .find(|s| s.gate == "general/all/ci-lint")
        .unwrap();
    assert!(ci.argv.iter().any(|a| a == "local-gate"));
}

#[test]
fn workflow_only_plan_requires_ci_even_without_optional_guards() {
    let dir = kernal_api::fs::TemporaryDirectory::new().unwrap();
    fs::create_dir_all(dir.path().join(".github/workflows")).unwrap();
    let mut steps = Vec::new();
    let mut gates = Vec::new();
    plan_steps::push_local_gate_steps(
        dir.path(),
        &AttestPlanOptions::default(),
        &mut steps,
        &mut gates,
    )
    .unwrap();
    assert_eq!(gates, ["general/all/ci-lint"]);
    assert_eq!(steps.len(), 1);
    assert!(steps[0].argv.iter().any(|a| a == "--workflow-only"));
    assert!(steps[0].argv.iter().any(|a| a == "precheck"));
}

#[test]
fn report_never_authorizes_on_failed_skipped_missing_or_scope_mismatched_gates() {
    let dir = kernal_api::fs::TemporaryDirectory::new().unwrap();
    write_nine_target_workspace(dir.path());
    let host = "x86_64-unknown-linux-gnu";
    let ordered = resolve_ordered_targets(dir.path(), host).unwrap();
    let plan = build_plan_with_decision(
        dir.path(),
        host,
        &AttestPlanOptions::default(),
        ordered,
        false,
        scope::RustPlanDecision::Compile {
            cross_dylint_skip_reason: None,
            kernal_api_changed: false,
        },
    )
    .unwrap();

    let passing_steps = expand_evidence(&plan);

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
    let skipped_gate = skipped[2].gate.clone().unwrap();
    let report = evaluate_plan_report(&plan, skipped);
    assert!(!report.authorized);
    assert_eq!(report.skipped_gates, vec![skipped_gate]);

    // Failed gate refuses authorization.
    let mut failed = passing_steps.clone();
    failed[0].status = StepStatus::Failed;
    failed[0].exit_code = Some(101);
    let failed_gate = failed[0].gate.clone().unwrap();
    let report = evaluate_plan_report(&plan, failed);
    assert!(!report.authorized);
    assert_eq!(report.failed_gates, vec![failed_gate]);
    assert_eq!(report.exit_code, 101);

    // Scope-mismatched gate (missing -D warnings) refuses authorization even if exit_code == 0.
    let mut bad_scope = passing_steps;
    let bad_gate = bad_scope[0].gate.clone().unwrap();
    bad_scope[0].args.retain(|a| a != "warnings");
    let report = evaluate_plan_report(&plan, bad_scope);
    assert!(!report.authorized);
    assert_eq!(report.scope_mismatched_gates, vec![bad_gate]);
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
fn python_attest_commands_match_the_read_only_lint_plan() {
    let dir = kernal_api::fs::TemporaryDirectory::new().unwrap();
    fs::write(dir.path().join("test.py"), "").unwrap();
    let planned =
        crate::lint_python::plan(dir.path(), &Default::default(), Default::default()).unwrap();
    let attested = python_lint_steps(dir.path()).unwrap();
    assert_eq!(planned.len(), 3);
    for (step, (_, _, argv)) in planned.iter().zip(&attested) {
        let crate::lint_steps::PlannedStep::Python(command) = step else {
            panic!("expected Python command")
        };
        assert_eq!(&argv[1..], command.args);
        assert!(!argv.iter().any(|a| a == "--fix"));
    }
}

#[test]
fn worker_rust_steps_use_orthogonal_clippy_declarative_dylint_and_linux_batching() {
    use crate::cargo_metadata_soldr::{DylintTarget, LintStep};

    let host = "x86_64-unknown-linux-gnu";
    let cross: Vec<String> = NINE_TRIPLES
        .iter()
        .filter(|&&t| t != host)
        .map(|&t| t.to_owned())
        .collect();
    let dylint_targets = [DylintTarget::Lib, DylintTarget::Bins];

    // With cross_dylint = false (#3787 skip): host clippy, host dylint, and orthogonal batched cross clippy only.
    let skipped_steps = build_worker_rust_steps(
        host,
        &cross,
        Some(&dylint_targets),
        false,
        false,
        crate::cargo_metadata_canonical::CanonicalTarget::Implicit,
    );
    assert_eq!(skipped_steps[0].0, LintStep::Clippy);
    assert_eq!(skipped_steps[0].1, "clippy");
    assert_eq!(skipped_steps[1].0, LintStep::Dylint);
    assert_eq!(skipped_steps[1].1, "dylint");
    assert_eq!(
        skipped_steps[1].2,
        vec!["dylint", "--all", "--", "--workspace", "--lib", "--bins"]
    );
    assert_eq!(
        skipped_steps
            .iter()
            .filter(|(k, _, _)| *k == LintStep::Dylint)
            .count(),
        1
    );
    let linux_batch = skipped_steps
        .iter()
        .find(|(_, label, _)| label == "clippy --target linux-batch-platform")
        .expect("worker must batch secondary Linux Clippy targets");
    assert!(linux_batch.2.contains(&"soldr-platform".to_owned()));
    assert!(!linux_batch.2.contains(&"--all-targets".to_owned()));

    // With cross_dylint = true and CanonicalTarget::ExplicitHost (META-04):
    // host steps include `--target <host>` and secondary targets use orthogonal batching.
    let full_dylint = build_worker_rust_steps(
        host,
        &cross,
        Some(&dylint_targets),
        true,
        false,
        crate::cargo_metadata_canonical::CanonicalTarget::ExplicitHost,
    );
    assert!(full_dylint[0].2.windows(2).any(|w| w == ["--target", host]));
    assert!(full_dylint[1].2.windows(2).any(|w| w == ["--target", host]));
    assert!(full_dylint
        .iter()
        .any(|(k, label, args)| *k == LintStep::Dylint
            && label == "dylint --target linux-batch-platform"
            && args.contains(&"soldr-platform".to_owned())
            && !args.contains(&"--all-targets".to_owned())));
}

#[test]
fn candidate_base_refs_honors_push_base_remote_and_remote_gate_detached_fallback() {
    let custom = scope::AttestPlanEnvConfig {
        full_sweep: false,
        no_skip: false,
        push_base: Some("release".into()),
        push_remote: Some("upstream".into()),
        is_remote_gate: false,
    };
    assert_eq!(
        scope::candidate_base_refs(None, &custom, true),
        vec!["upstream/release", "release", "origin/main"]
    );

    let remote_gate = scope::AttestPlanEnvConfig {
        is_remote_gate: true,
        ..Default::default()
    };
    assert_eq!(
        scope::candidate_base_refs(None, &remote_gate, true),
        vec!["origin/main", "HEAD~1"]
    );
    assert_eq!(
        scope::candidate_base_refs(None, &remote_gate, false),
        vec!["origin/main"]
    );
}

// soldr#5261: `rust/all/ci-static` promises formatting, so the plan must run
// rustfmt when Rust inputs compile and refuse to authorize without it.
#[kernal_api::rt::tokio::test(crate = "kernal_api::rt::tokio")]
async fn plan_requires_rustfmt_for_the_ci_static_gate() {
    let dir = kernal_api::fs::TemporaryDirectory::new().unwrap();
    write_nine_target_workspace(dir.path());
    let plan = build_plan(
        dir.path(),
        "x86_64-unknown-linux-gnu",
        &AttestPlanOptions::default(),
    )
    .await
    .unwrap();

    let gate = "rust/all/ci-static".to_owned();
    assert!(plan.required_gates.contains(&gate));
    let step = plan
        .steps
        .iter()
        .find(|step| step.gate == gate)
        .expect("a step proves the gate");
    assert_eq!(step.kind, PlanStepKind::Format);
    assert_eq!(
        step.argv,
        ["soldr", "cargo", "fmt", "--all", "--", "--check"]
    );
    let report = evaluate_plan_report(&plan, Vec::new());
    assert!(report.missing_gates.contains(&gate));
}

fn seed_squash_merged_origin_main(dir: &Path) -> (String, String) {
    let base1 = seed_git_repo(dir, false);
    let squash_head = drive_fixture(async {
        let git = Fixture(dir);
        git.switch("main").await;
        fs::write(dir.join("docs/notes.md"), "squash commit\n").unwrap();
        let stale_trailer = make_trailer(
            "rust/x86_64-unknown-linux-gnu/clippy",
            &"a".repeat(40),
            &["b".repeat(40)],
            "rust",
        );
        let squash_msg = format!("feat: squash merged (#999)\n\n{stale_trailer}");
        git.commit(&squash_msg).await;
        let squash_head = git.head().await;
        git.update_ref("refs/remotes/origin/main", &squash_head)
            .await;
        squash_head
    });
    (base1, squash_head)
}

#[test]
fn squash_merged_origin_main_triggers_rust_unchanged_fast_path() {
    let dir = kernal_api::fs::TemporaryDirectory::new().unwrap();
    let host = "x86_64-unknown-linux-gnu";
    let (base1, squash_head) = seed_squash_merged_origin_main(dir.path());

    drive_fixture(async {
        let git = Fixture(dir.path());
        git.branch("pr-docs-on-squash-main").await;
        fs::write(dir.path().join("docs/notes.md"), "pr docs\n").unwrap();
        fs::write(dir.path().join("src/soldr/__init__.py"), "# pr py\n").unwrap();
        git.commit("docs on squash main").await;
    });

    let ordered = resolve_ordered_targets(dir.path(), host).unwrap();
    let decision = scope::decide_rust_plan(
        dir.path(),
        Some("origin/main"),
        &ordered,
        scope::AttestPlanEnvConfig::default(),
    );
    assert_eq!(
        decision,
        scope::RustPlanDecision::UnchangedFastPath {
            base_sha: squash_head.clone(),
            trust: scope::BaseTrust::ProtectedDefaultBranch {
                ref_name: "refs/remotes/origin/main".into(),
            },
        }
    );
    let plan = build_plan_with_decision(
        dir.path(),
        host,
        &AttestPlanOptions {
            base_ref: Some("origin/main".into()),
            ..Default::default()
        },
        ordered.clone(),
        false,
        decision,
    )
    .unwrap();
    assert!(plan
        .rust_unchanged_reason
        .as_deref()
        .is_some_and(|r| r.contains("refs/remotes/origin/main")));
    assert_eq!(plan.required_gates, vec!["rust/all/unchanged"]);
    assert!(plan
        .steps
        .iter()
        .all(|s| !matches!(s.kind, PlanStepKind::RustCompile | PlanStepKind::Format)));

    let rules = scope::RustLaneRules::load(dir.path()).unwrap();
    assert_eq!(
        scope::base_has_valid_rust_attestation(dir.path(), &squash_head, &ordered, &rules),
        Some(squash_head)
    );
    assert_eq!(
        scope::verify_base_trust(dir.path(), &base1, &ordered, &rules, None),
        Some(scope::VerifiedBase {
            base_sha: base1,
            trust: scope::BaseTrust::ProtectedDefaultBranch {
                ref_name: "refs/remotes/origin/main".into(),
            },
        })
    );
}

#[test]
fn squash_merged_origin_main_fails_closed_on_dirty_topic_and_rust_edits() {
    let dir = kernal_api::fs::TemporaryDirectory::new().unwrap();
    let host = "x86_64-unknown-linux-gnu";
    let (_base1, squash_head) = seed_squash_merged_origin_main(dir.path());
    let ordered = resolve_ordered_targets(dir.path(), host).unwrap();

    let git = Fixture(dir.path());

    // RED 1: dirty worktree fails closed.
    drive_fixture(git.branch_from("dirty-docs", &squash_head));
    fs::write(dir.path().join("docs/notes.md"), "dirty\n").unwrap();
    assert!(matches!(
        scope::decide_rust_plan(
            dir.path(),
            Some("origin/main"),
            &ordered,
            scope::AttestPlanEnvConfig::default(),
        ),
        scope::RustPlanDecision::Compile { .. }
    ));
    drive_fixture(git.restore_file("docs/notes.md"));

    // RED 2: arbitrary unverified topic branch base fails closed even when origin/main exists.
    let topic_base = drive_fixture(async {
        git.branch_from("unverified-topic-base", &squash_head).await;
        fs::write(
            dir.path().join("crates/soldr-cli/src/lib.rs"),
            "pub fn unverified() {}\n",
        )
        .unwrap();
        git.commit("unverified rust topic").await;
        let topic_base = git.head().await;
        git.branch("stacked-docs").await;
        fs::write(dir.path().join("docs/notes.md"), "stacked docs\n").unwrap();
        git.commit("stacked docs").await;
        topic_base
    });
    assert!(matches!(
        scope::decide_rust_plan(
            dir.path(),
            Some(&topic_base),
            &ordered,
            scope::AttestPlanEnvConfig::default(),
        ),
        scope::RustPlanDecision::Compile { .. }
    ));

    // RED 3: editing any Rust or embedded Python input on squash-merged origin/main fails closed.
    for sensitive in [
        "crates/soldr-cli/src/lib.rs",
        "src/soldr/_bundle_bins.py",
        "src/soldr/_async_process.py",
        "src/soldr/_soldr_manifest.py",
        "src/soldr/_soldr_client.py",
        "src/soldr/_env.py",
        "src/soldr/_env_keys.py",
    ] {
        drive_fixture(async {
            git.detach(&squash_head).await;
            let branch = format!("edit-{}", sensitive.replace(['/', '.'], "-"));
            git.branch(&branch).await;
            let full = dir.path().join(sensitive);
            let mut content = fs::read_to_string(&full).unwrap();
            content.push_str("\n// modified\n");
            fs::write(&full, content).unwrap();
            git.commit(&format!("edit {sensitive}")).await;
        });
        assert!(
            matches!(
                scope::decide_rust_plan(
                    dir.path(),
                    Some("origin/main"),
                    &ordered,
                    scope::AttestPlanEnvConfig::default(),
                ),
                scope::RustPlanDecision::Compile { .. }
            ),
            "RED: editing {sensitive} on squash-merged origin/main must fail closed"
        );
    }
}

#[test]
fn python_lint_steps_enable_basedpyright_threads_and_unified_uvx_ci_lint() {
    let dir = kernal_api::fs::TemporaryDirectory::new().unwrap();
    fs::write(
        dir.path().join("ci.toml"),
        "linter = \"forge-ci/ci.yml@3819e0d5ec81ffb5cf77dae5749afc4433f49f77\"\n",
    )
    .unwrap();
    fs::write(dir.path().join("test.py"), "").unwrap();
    let steps = python_lint_steps(dir.path()).unwrap();

    let (_, _, bp_argv) = steps
        .iter()
        .find(|(gate, _, _)| *gate == "python/all/pyrighter")
        .expect("pyrighter step");
    let threads_pos = bp_argv
        .iter()
        .position(|a| a == "--threads")
        .expect("basedpyright must pass --threads (soldr#5559)");
    let threads: usize = bp_argv[threads_pos + 1]
        .parse()
        .expect("--threads value must be integer");
    assert!((1..=8).contains(&threads));

    let (_, _, policy_argv) = steps
        .iter()
        .find(|(gate, _, _)| *gate == "python/all/py-policy")
        .expect("py-policy step");
    assert!(
        policy_argv
            .windows(2)
            .any(|pair| pair == ["--with", "pyyaml"]),
        "py-policy must share the --with pyyaml uvx environment (soldr#5573): {policy_argv:?}"
    );
    assert!(
        !policy_argv.iter().any(|a| a == "--baseline"),
        "py-policy must not name a baseline the repository lacks: {policy_argv:?}"
    );

    fs::create_dir_all(dir.path().join("ci")).unwrap();
    fs::write(dir.path().join("ci/py-lint-baseline.json"), "{}").unwrap();
    let steps = python_lint_steps(dir.path()).unwrap();
    let (_, _, policy_argv) = steps
        .iter()
        .find(|(gate, _, _)| *gate == "python/all/py-policy")
        .expect("py-policy step");
    assert!(
        policy_argv
            .windows(2)
            .any(|pair| pair == ["--baseline", "ci/py-lint-baseline.json"]),
        "py-policy must use the repository's baseline: {policy_argv:?}"
    );
}

#[test]
fn python_lint_steps_reads_pyproject_with_deps_and_matches_default_tool_pins() {
    let dir = kernal_api::fs::TemporaryDirectory::new().unwrap();
    fs::write(
        dir.path().join("pyproject.toml"),
        "[tool.soldr.lint.pyrighter]\nwith = [\"types-requests\", \"pytest>=8.0\"]\n",
    )
    .unwrap();
    fs::write(dir.path().join("test.py"), "").unwrap();
    let steps = python_lint_steps(dir.path()).unwrap();
    let (_, _, bp_argv) = steps
        .iter()
        .find(|(gate, _, _)| *gate == "python/all/pyrighter")
        .expect("pyrighter step");
    assert!(
        bp_argv
            .windows(2)
            .any(|pair| pair == ["--with", "types-requests"]),
        "python_lint_steps must read [tool.soldr.lint.pyrighter].with from pyproject.toml: {bp_argv:?}"
    );
    assert!(
        bp_argv
            .windows(2)
            .any(|pair| pair == ["--with", "pytest>=8.0"]),
        "python_lint_steps must include declared pytest dep: {bp_argv:?}"
    );
    assert!(
        bp_argv
            .windows(2)
            .any(|pair| pair == ["--baselinemode", "discard"]),
        "without .pyrighter/baseline.json, pyrighter must use discard mode: {bp_argv:?}"
    );

    // Creating .pyrighter/baseline.json switches pyrighter to lock mode.
    fs::create_dir_all(dir.path().join(".pyrighter")).unwrap();
    fs::write(dir.path().join(".pyrighter/baseline.json"), "{}\n").unwrap();
    let locked_steps = python_lint_steps(dir.path()).unwrap();
    let (_, _, locked_bp) = locked_steps
        .iter()
        .find(|(gate, _, _)| *gate == "python/all/pyrighter")
        .expect("locked pyrighter step");
    assert!(
        locked_bp
            .windows(2)
            .any(|pair| pair == ["--baselinemode", "lock"]),
        "with .pyrighter/baseline.json, pyrighter must use lock mode: {locked_bp:?}"
    );
}

#[test]
fn python_lint_steps_derives_overrides_from_lint_python_single_source_of_truth() {
    let dir = kernal_api::fs::TemporaryDirectory::new().unwrap();
    fs::write(
        dir.path().join("Cargo.toml"),
        "[workspace]\nmembers = []\n\n\
         [workspace.metadata.soldr.lint.python]\n\
         paths = [\"pkg\", \"scripts\"]\n\n\
         [workspace.metadata.soldr.lint.python.ruff]\n\
         version = \"0.13.1\"\n\n\
         [workspace.metadata.soldr.lint.python.pyrighter]\n\
         version = \"0.4.2\"\n\
         source = \"pypi\"\n\
         with = [\"types-toml\"]\n",
    )
    .unwrap();
    fs::write(
        dir.path().join("pyproject.toml"),
        "[tool.ruff]\nline-length = 100\n\
         [tool.soldr.lint.pyrighter]\nwith = [\"pytest>=8.0\"]\n",
    )
    .unwrap();

    for path in ["pkg", "scripts"] {
        fs::create_dir_all(dir.path().join(path)).unwrap();
        fs::write(dir.path().join(path).join("test.py"), "").unwrap();
    }
    let paths = ["pkg", "scripts"].map(|path| dir.path().join(path).display().to_string());
    let steps = python_lint_steps(dir.path()).unwrap();
    let (_, _, fmt_argv) = steps
        .iter()
        .find(|(gate, _, _)| *gate == "python/all/ruff-format")
        .expect("ruff-format step");
    let (_, _, check_argv) = steps
        .iter()
        .find(|(gate, _, _)| *gate == "python/all/ruff-check")
        .expect("ruff-check step");
    let (_, _, bp_argv) = steps
        .iter()
        .find(|(gate, _, _)| *gate == "python/all/pyrighter")
        .expect("pyrighter step");

    assert!(
        fmt_argv.windows(2).any(|w| w == ["--from", "ruff==0.13.1"]),
        "ruff-format must use configured ruff version from lint_python: {fmt_argv:?}"
    );
    assert!(
        !fmt_argv.iter().any(|w| w == "--line-length"),
        "ruff-format must honor [tool.ruff].line-length from pyproject.toml: {fmt_argv:?}"
    );
    assert_eq!(
        &fmt_argv[fmt_argv.len() - 2..],
        &paths,
        "ruff-format must use lint_python discovered paths: {fmt_argv:?}"
    );
    assert!(
        check_argv
            .windows(2)
            .any(|w| w == ["--from", "ruff==0.13.1"]),
        "ruff-check must use configured ruff version from lint_python: {check_argv:?}"
    );
    assert_eq!(
        &check_argv[check_argv.len() - 2..],
        &paths,
        "ruff-check must use lint_python discovered paths: {check_argv:?}"
    );
    assert!(
        bp_argv
            .windows(2)
            .any(|w| w == ["--from", "pyrighter==0.4.2"]),
        "pyrighter must honor configured source/version from lint_python: {bp_argv:?}"
    );
    assert!(
        bp_argv.windows(2).any(|w| w == ["--with", "types-toml"]),
        "pyrighter must merge Cargo.toml [pyrighter].with deps: {bp_argv:?}"
    );
    assert!(
        bp_argv.windows(2).any(|w| w == ["--with", "pytest>=8.0"]),
        "pyrighter must merge pyproject.toml [pyrighter].with deps: {bp_argv:?}"
    );
}

#[test]
fn local_steps_run_python_format_and_guard_concurrently_preserving_order() {
    if crate::platform::host::facts::os() == crate::platform::host::facts::HostOs::Windows {
        return;
    }
    let dir = kernal_api::fs::TemporaryDirectory::new().unwrap();
    // Three steps (Format, Guard, PythonLint) that each touch a marker and wait
    // for all three markers to appear before exiting. If executed serially this
    // would time out/fail; in parallel all three finish in milliseconds.
    let script = |name: &str| {
        format!(
            ": > {name}; i=0; while [ ! -f fmt -o ! -f guard -o ! -f py ]; do \
             sleep 0.02; i=$((i+1)); [ $i -lt 200 ] || exit 1; done"
        )
    };
    let steps = vec![
        AttestPlanStep {
            gate: "rust/all/ci-static".into(),
            kind: PlanStepKind::Format,
            label: "rustfmt".into(),
            tool: "fmt".into(),
            target: "all".into(),
            argv: vec!["/bin/sh".into(), "-c".into(), script("fmt")],
            covered_gates: Vec::new(),
        },
        AttestPlanStep {
            gate: "general/all/lint-policy".into(),
            kind: PlanStepKind::Guard,
            label: "guards".into(),
            tool: "local_gate".into(),
            target: "all".into(),
            argv: vec!["/bin/sh".into(), "-c".into(), script("guard")],
            covered_gates: Vec::new(),
        },
        AttestPlanStep {
            gate: "python/all/pyrighter".into(),
            kind: PlanStepKind::PythonLint,
            label: "pyrighter".into(),
            tool: "pyrighter".into(),
            target: "all".into(),
            argv: vec!["/bin/sh".into(), "-c".into(), script("py")],
            covered_gates: Vec::new(),
        },
    ];
    let evidence = run_local_steps_parallel(dir.path(), &steps).unwrap();
    let gates: Vec<&str> = evidence
        .iter()
        .map(|e| e.gate.as_deref().unwrap_or(""))
        .collect();
    assert_eq!(
        gates,
        vec![
            "rust/all/ci-static",
            "general/all/lint-policy",
            "python/all/pyrighter"
        ]
    );
    assert!(evidence
        .iter()
        .all(|e| e.status == StepStatus::Passed && e.exit_code == Some(0)));
}

#[test]
fn format_local_step_carries_sanctioned_lint_extra_edge() {
    let cwd = Path::new(".");
    let format_step = AttestPlanStep {
        gate: "rust/all/ci-static".into(),
        kind: PlanStepKind::Format,
        label: "rustfmt".into(),
        tool: "fmt".into(),
        target: "all".into(),
        argv: vec!["soldr".into(), "cargo".into(), "fmt".into(), "--all".into()],
        covered_gates: Vec::new(),
    };
    let fmt_cmd = build_local_step_command(cwd, &format_step).expect("format cmd");
    assert!(
        fmt_cmd.get_envs().any(|(k, v)| {
            k == crate::core::EnvKey::SoldrInternalLintExtra.name()
                && v == Some(std::ffi::OsStr::new("1"))
        }),
        "Format step must set SOLDR_INTERNAL_LINT_EXTRA=1 so strict reentrancy guard accepts `soldr cargo fmt` (soldr#5614)"
    );

    let guard_step = AttestPlanStep {
        gate: "general/all/lint-policy".into(),
        kind: PlanStepKind::Guard,
        label: "guards".into(),
        tool: "local_gate".into(),
        target: "all".into(),
        argv: vec!["uv".into(), "run".into()],
        covered_gates: Vec::new(),
    };
    let guard_cmd = build_local_step_command(cwd, &guard_step).expect("guard cmd");
    assert!(
        !guard_cmd
            .get_envs()
            .any(|(k, _)| k == crate::core::EnvKey::SoldrInternalLintExtra.name()),
        "non-Format local steps must not receive SOLDR_INTERNAL_LINT_EXTRA"
    );
}

// soldr#5766 (META-04): when `[workspace.metadata.soldr.cargo]` declares
// `target = "explicit-host"`, host Clippy and host Dylint steps in the
// attestation plan must pass `--target <host>` (matching `ci-test`/`nextest`/`build`)
// so host lint has zero canonical-profile target drift and shares `-C metadata`.
#[test]
fn meta_04_plan_passes_explicit_host_target_when_workspace_declares_explicit_host() {
    let dir = kernal_api::fs::TemporaryDirectory::new().unwrap();
    write_nine_target_workspace(dir.path());
    let manifest_path = dir.path().join("Cargo.toml");
    let mut manifest = fs::read_to_string(&manifest_path).unwrap();
    manifest.push_str(
        "\n[workspace.metadata.soldr.cargo]\n\
         packages = \"workspace\"\n\
         features = []\n\
         default-features = true\n\
         dev-targets = true\n\
         target = \"explicit-host\"\n\
         clippy-args = [\"-D\", \"warnings\"]\n\
         unify = \"auto\"\n",
    );
    fs::write(&manifest_path, manifest).unwrap();

    let host = "x86_64-unknown-linux-gnu";
    let ordered = resolve_ordered_targets(dir.path(), host).unwrap();
    let plan = build_plan_with_decision(
        dir.path(),
        host,
        &AttestPlanOptions::default(),
        ordered,
        false,
        scope::RustPlanDecision::Compile {
            cross_dylint_skip_reason: None,
            kernal_api_changed: false,
        },
    )
    .unwrap();

    let host_clippy = plan
        .steps
        .iter()
        .find(|s| s.gate == format!("rust/{host}/clippy"))
        .expect("host clippy step");
    assert!(
        host_clippy.argv.windows(2).any(|w| w == ["--target", host]),
        "META-04: host clippy must pass --target {host} under target = \"explicit-host\": {:?}",
        host_clippy.argv
    );

    let host_dylint = plan
        .steps
        .iter()
        .find(|s| s.gate == format!("rust/{host}/dylint"))
        .expect("host dylint step");
    assert!(
        host_dylint.argv.windows(2).any(|w| w == ["--target", host]),
        "META-04: host dylint must pass --target {host} under target = \"explicit-host\": {:?}",
        host_dylint.argv
    );

    let (profile, _) = crate::cargo_metadata_canonical::profile_from(dir.path())
        .unwrap()
        .expect("canonical profile");
    let selection = crate::cargo_front_door::canonical::Selection::from_args(
        crate::cargo_front_door::canonical::CompilingVerb::Clippy,
        &host_clippy.argv,
        &[],
    );
    let drift = selection.drift(&profile);
    assert!(
        !drift.iter().any(|d| d.field == "target"),
        "META-04: host clippy must have zero target drift against canonical profile: {drift:?}"
    );

    // Passing evidence still authorizes cleanly under attestation_v2.
    let report = evaluate_plan_report(&plan, expand_evidence(&plan));
    assert!(
        report.authorized,
        "explicit-host plan must authorize cleanly: {report:?}"
    );
}

/// Every platform's Clippy and Dylint share a compiler, and the evidence of
/// the shared steps still satisfies each platform's two gates.
#[test]
fn combined_plan_has_one_compile_per_scope_and_satisfies_both_gates() {
    use crate::clippy_in_dylint::ClippyPass;

    let host = "x86_64-unknown-linux-gnu";
    let ordered: Vec<String> = NINE_TRIPLES.iter().map(|&t| t.to_owned()).collect();
    let flags = ["--lib".to_owned(), "--bins".to_owned()];
    let plan = |clippy_pass| {
        let (mut steps, mut required_gates, mut proof) = (Vec::new(), Vec::new(), Vec::new());
        plan_steps::push_rust_compile_steps(
            &plan_steps::RustCompilePlanInputs {
                ordered: &ordered,
                host,
                host_target_mode: crate::cargo_metadata_canonical::CanonicalTarget::Implicit,
                full: false,
                kernal_api_changed: false,
                dylint_ws_scope: &scope::CargoScope::lib_bins(),
                dylint_ws_flags: &flags,
                skip_cross_dylint: false,
                clippy_pass,
            },
            &mut steps,
            &mut required_gates,
            &mut proof,
        );
        AttestationPlan {
            schema_version: PLAN_SCHEMA_VERSION,
            host: host.to_owned(),
            targets: ordered.clone(),
            required_gates,
            steps,
            capabilities: Vec::new(),
            rust_unchanged_reason: None,
            cross_dylint_skip_reason: None,
            proof_covered_gates: proof,
        }
    };
    let (separate, combined) = (plan(ClippyPass::Separate), plan(ClippyPass::InDylint));
    assert_eq!(combined.required_gates, separate.required_gates);
    let labels: Vec<_> = combined.steps.iter().map(|s| s.label.as_str()).collect();
    assert_eq!(combined.steps.len() * 2, separate.steps.len(), "{labels:?}");

    let evidence = |exit_code: i32| {
        let status = if exit_code == 0 {
            StepStatus::Passed
        } else {
            StepStatus::Failed
        };
        combined
            .steps
            .iter()
            .flat_map(|step| {
                expand_rust_step_evidence(step, &step.argv, host, status, Some(exit_code), 1, None)
            })
            .collect::<Vec<_>>()
    };
    let report = evaluate_plan_report(&combined, evidence(0));
    assert!(report.authorized, "{report:?}");
    assert!(!evaluate_plan_report(&combined, evidence(1)).authorized);
}
