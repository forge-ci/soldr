use super::*;

fn strings(values: &[&str]) -> Vec<String> {
    values.iter().map(|value| (*value).into()).collect()
}

#[test]
fn fmt_fix_formats_in_place_before_the_fmt_check() {
    let mut plan = LintPlan::parse(&[]).unwrap();
    assert!(!plan.check_only);
    plan.fmt_fix = true;
    let steps = plan.rust_step_args(false, &[], None, None).unwrap();
    assert_eq!(
        steps[0],
        (
            LintStep::Fmt,
            "fmt-fix".to_string(),
            strings(&["fmt", "--all", "--", "-l"])
        )
    );
    assert_eq!(steps[1].2, strings(&["fmt", "--all", "--", "--check"]));
}

#[test]
fn check_flag_is_recorded_and_not_passed_to_cargo() {
    let plan = LintPlan::parse(&strings(&["--check", "-p", "x"])).unwrap();
    assert!(plan.check_only);
    assert_eq!(plan.scope, strings(&["-p", "x"]));
}

#[test]
fn fixed_files_keeps_only_rust_paths() {
    let output = "src/a.rs\n  soldr[cache] x [HIT!]\n\nsrc/b c.rs\nDiff in src/d.rs:3:\n";
    assert_eq!(
        lint_steps::fixed_files(output),
        strings(&["src/a.rs", "src/b c.rs"])
    );
}

#[test]
fn default_suite_has_one_clippy_scope_without_check() {
    let plan = LintPlan::parse(&[]).unwrap();
    assert_eq!(plan.mode, LintMode::Default);
    assert_eq!(
        plan.rust_steps(false, &[]).unwrap(),
        vec![
            strings(&["fmt", "--all", "--", "--check"]),
            strings(&[
                "clippy",
                "--workspace",
                "--all-targets",
                "--",
                "-D",
                "warnings"
            ]),
            strings(&["dylint", "--all", "--", "--workspace", "--all-targets"]),
        ]
    );
}

#[test]
fn dylint_stage_passes_the_callers_target_scope_through() {
    // soldr#3930. A pre-expansion Dylint must not see test or bench
    // targets, so `--lib --bins` replaces the forced `--all-targets`.
    let plan = LintPlan::parse(&strings(&["rust", "--lib", "--bins"])).unwrap();
    let steps = plan.rust_steps(false, &[]).unwrap();
    assert_eq!(
        steps[2],
        strings(&["dylint", "--all", "--", "--workspace", "--lib", "--bins"])
    );
}

#[test]
fn dylint_stage_keeps_other_selectors_without_widening() {
    let plan = LintPlan::parse(&strings(&["rust", "--tests", "--package", "soldr-cli"])).unwrap();
    let steps = plan.rust_steps(false, &[]).unwrap();
    assert_eq!(
        steps[2],
        strings(&["dylint", "--all", "--", "--package", "soldr-cli", "--tests"])
    );
    assert!(!steps[2].contains(&"--all-targets".to_string()));
    assert!(!steps[2].contains(&"--workspace".to_string()));
}

#[test]
fn target_selector_detection_covers_both_spellings() {
    for scope in [
        strings(&["--lib"]),
        strings(&["--bin=soldr"]),
        strings(&["--example", "demo"]),
        strings(&["--all-targets"]),
    ] {
        assert!(has_target_selector(&scope), "{scope:?}");
    }
    for scope in [
        Vec::new(),
        strings(&["--package", "soldr-cli"]),
        strings(&["--target", "x86_64-unknown-linux-musl"]),
        strings(&["--all-features"]),
    ] {
        assert!(!has_target_selector(&scope), "{scope:?}");
    }
}

#[test]
fn all_suite_uses_all_features_for_compiler_steps() {
    let plan = LintPlan::parse(&strings(&["all", "--package", "soldr-cli"])).unwrap();
    let rust = plan.rust_steps(true, &[]).unwrap();
    assert!(rust[1].contains(&"--all-features".into()));
    assert!(rust[2].contains(&"--all-features".into()));
    let exhaustive = plan.exhaustive_steps().unwrap();
    assert_eq!(exhaustive[0][0], "udeps");
    assert!(exhaustive[0].contains(&"--all-features".into()));
    assert_eq!(exhaustive[1], strings(&["semver-checks"]));
}

#[test]
fn dependency_suite_is_limited_to_shared_manifest_scope() {
    let plan = LintPlan::parse(&strings(&["deps", "--manifest-path", "Cargo.toml"])).unwrap();
    assert_eq!(
        plan.dependency_steps().unwrap(),
        vec![
            strings(&["--manifest-path", "Cargo.toml", "deny", "check"]),
            strings(&["--manifest-path", "Cargo.toml", "audit"]),
            strings(&["--manifest-path", "Cargo.toml", "machete"]),
        ]
    );
    let invalid = LintPlan::parse(&strings(&["deps", "--all-features"])).unwrap();
    assert!(invalid.dependency_steps().is_err());
}

#[test]
fn unknown_suite_is_rejected() {
    let error = LintPlan::parse(&strings(&["everything"])).unwrap_err();
    assert!(error.to_string().contains("unknown suite"));
}

#[test]
fn retired_ci_subcommand_returns_migration_error() {
    for args in [
        strings(&["ci"]),
        strings(&["ci", "--format", "json"]),
        strings(&["ci", "--package", "soldr-cli"]),
    ] {
        let error = LintPlan::parse(&args).unwrap_err();
        assert!(
            matches!(error, SoldrError::InvalidConfiguration { .. }),
            "expected InvalidConfiguration for {args:?}, got {error:?}"
        );
        let msg = error.to_string();
        assert!(msg.contains("retired"), "{msg}");
        assert!(msg.contains("soldr lint"), "{msg}");
        assert!(msg.contains("--only ci"), "{msg}");
    }
}

#[test]
fn ci_only_flag_parses_default_and_json_format() {
    let default = LintPlan::parse(&strings(&["--ci-only"])).unwrap();
    assert_eq!(default.mode, LintMode::Ci);
    assert_eq!(default.ci_format, OutputFormat::Human);
    assert!(default.scope.is_empty());

    let split = LintPlan::parse(&strings(&["--ci-only", "--ci-format", "json"])).unwrap();
    assert_eq!(split.mode, LintMode::Ci);
    assert_eq!(split.ci_format, OutputFormat::Json);

    let joined = LintPlan::parse(&strings(&["--ci-only", "--ci-format=json"])).unwrap();
    assert_eq!(joined.ci_format, OutputFormat::Json);

    let error = LintPlan::parse(&strings(&["--ci-only", "--package", "soldr-cli"])).unwrap_err();
    assert!(error.to_string().contains("unexpected argument"));
    let bad_format = LintPlan::parse(&strings(&["--ci-only", "--ci-format", "yaml"])).unwrap_err();
    assert!(bad_format.to_string().contains("unknown --ci-format"));
}

#[test]
fn all_suite_mode_is_all() {
    // `lint all` must reach LintMode::All, which now also runs the CI
    // suite before the compile/dep steps.
    let plan = LintPlan::parse(&strings(&["all"])).unwrap();
    assert_eq!(plan.mode, LintMode::All);
}

/// Write a minimal `Cargo.toml` fixture declaring `targets` (or none,
/// when `targets` is `None`) and return its path.
fn write_manifest_fixture(dir: &std::path::Path, targets: Option<&[&str]>) -> String {
    let body = match targets {
        Some(list) => format!(
            "[workspace]\n\n[workspace.metadata.soldr]\ntargets = [{}]\n",
            list.iter()
                .map(|t| format!("{t:?}"))
                .collect::<Vec<_>>()
                .join(", ")
        ),
        None => "[package]\nname = \"thing\"\nversion = \"0.1.0\"\n".to_string(),
    };
    let path = dir.join("Cargo.toml");
    std::fs::write(&path, body).expect("write fixture");
    path.to_str().expect("utf8 path").to_string()
}

#[test]
fn declared_targets_produce_one_clippy_per_target() {
    let tmp = kernal_api::fs::TemporaryDirectory::new().expect("tmpdir");
    let manifest = write_manifest_fixture(
        tmp.path(),
        Some(&["x86_64-pc-windows-msvc", "aarch64-apple-darwin"]),
    );
    let plan = LintPlan::parse(&strings(&["rust", "--manifest-path", &manifest])).unwrap();
    let cross = plan.resolve_cross_targets().unwrap();
    assert_eq!(
        cross,
        vec![
            "x86_64-pc-windows-msvc".to_string(),
            "aarch64-apple-darwin".to_string(),
        ]
    );
    let steps = plan.rust_steps(false, &cross).unwrap();
    // fmt, host clippy, two cross clippy steps, dylint.
    assert_eq!(steps.len(), 5);
    assert!(steps[2].contains(&"--target".to_string()));
    assert!(steps[2].contains(&"x86_64-pc-windows-msvc".to_string()));
    assert!(steps[3].contains(&"--target".to_string()));
    assert!(steps[3].contains(&"aarch64-apple-darwin".to_string()));
    assert_eq!(steps[4][0], "dylint", "Dylint stays host-only, last");
}

#[test]
fn cross_dylint_checks_each_selected_target_with_the_host_pass_first() {
    let plan = LintPlan::parse(&strings(&[
        "rust",
        "--cross-dylint",
        "--target",
        "win-x64",
        "--target=mac-x64",
    ]))
    .unwrap();
    assert!(plan.scope.is_empty());
    let cross = plan.resolve_cross_targets().unwrap();
    let steps = plan.rust_steps(false, &cross).unwrap();
    assert_eq!(steps.len(), 7);
    assert_eq!(
        steps[4],
        strings(&["dylint", "--all", "--", "--workspace", "--all-targets"])
    );
    assert_eq!(
        steps[5],
        strings(&[
            "dylint",
            "--all",
            "--",
            "--workspace",
            "--all-targets",
            "--target",
            "x86_64-pc-windows-msvc"
        ])
    );
    assert_eq!(
        steps[6],
        strings(&[
            "dylint",
            "--all",
            "--",
            "--workspace",
            "--all-targets",
            "--target",
            "x86_64-apple-darwin"
        ])
    );
    assert!(LintPlan::parse(&strings(&["rust", "--cross-dylint", "--host-only"])).is_err());
    assert!(LintPlan::parse(&strings(&["deps", "--cross-dylint"])).is_err());
}

#[test]
fn no_declared_targets_behaves_exactly_like_today() {
    let tmp = kernal_api::fs::TemporaryDirectory::new().expect("tmpdir");
    let manifest = write_manifest_fixture(tmp.path(), None);
    let plan = LintPlan::parse(&strings(&["rust", "--manifest-path", &manifest])).unwrap();
    let cross = plan.resolve_cross_targets().unwrap();
    assert!(cross.is_empty());
    let steps = plan.rust_steps(false, &cross).unwrap();
    assert_eq!(steps.len(), 3, "fmt, clippy, dylint only");
}

#[test]
fn host_only_flag_gives_todays_steps_exactly() {
    let plan = LintPlan::parse(&strings(&["rust", "--host-only"])).unwrap();
    assert!(plan.host_only);
    assert!(plan.scope.is_empty(), "--host-only must be stripped");
    // No filesystem access even though no --manifest-path was given: a
    // declared workspace list must never be consulted under --host-only.
    let cross = plan.resolve_cross_targets().unwrap();
    assert!(cross.is_empty());
    assert_eq!(
        plan.rust_steps(false, &cross).unwrap(),
        vec![
            strings(&["fmt", "--all", "--", "--check"]),
            strings(&[
                "clippy",
                "--workspace",
                "--all-targets",
                "--",
                "-D",
                "warnings"
            ]),
            strings(&["dylint", "--all", "--", "--workspace", "--all-targets"]),
        ]
    );
}

#[test]
fn explicit_target_overrides_the_declared_list() {
    let tmp = kernal_api::fs::TemporaryDirectory::new().expect("tmpdir");
    let manifest = write_manifest_fixture(tmp.path(), Some(&["x86_64-unknown-linux-musl"]));
    let plan = LintPlan::parse(&strings(&[
        "rust",
        "--manifest-path",
        &manifest,
        "--target",
        "win-x64",
    ]))
    .unwrap();
    assert_eq!(
        plan.explicit_targets,
        vec![crate::core::TargetSpec::parse("win-x64").unwrap()]
    );
    let cross = plan.resolve_cross_targets().unwrap();
    // The declared musl target from the fixture must NOT appear -- only
    // the explicit override, resolved through the alias table.
    assert_eq!(cross, vec!["x86_64-pc-windows-msvc".to_string()]);
}

#[test]
fn unknown_target_triple_is_a_clear_error() {
    // A single word (no hyphens) doesn't even look like a Rust triple, so
    // it can't slip through as an unrecognized-but-plausible passthrough
    // the way a triple-shaped typo would.
    let plan = LintPlan::parse(&strings(&["rust", "--target", "bogus"])).unwrap();
    let error = plan.resolve_cross_targets().unwrap_err();
    assert!(
        error.to_string().contains("bogus"),
        "error must name the bad value: {error}"
    );
}

#[test]
fn host_triple_is_not_duplicated_as_a_cross_target() {
    let host = crate::pyo3_detect::host_triple().to_string();
    let plan = LintPlan::parse(&strings(&[
        "rust", "--target", &host, "--target", "win-x64",
    ]))
    .unwrap();
    let cross = plan.resolve_cross_targets().unwrap();
    assert_eq!(
        cross,
        vec!["x86_64-pc-windows-msvc".to_string()],
        "the host's own triple must be filtered out, not compiled twice"
    );
}

#[test]
fn target_and_host_only_flags_are_rejected_outside_rust_and_all() {
    let error = LintPlan::parse(&strings(&["deps", "--target", "win-x64"])).unwrap_err();
    assert!(error.to_string().contains("only valid for"));
    let error = LintPlan::parse(&strings(&["deps", "--host-only"])).unwrap_err();
    assert!(error.to_string().contains("only valid for"));
}

#[test]
fn host_only_cannot_combine_with_target() {
    let error =
        LintPlan::parse(&strings(&["rust", "--host-only", "--target", "win-x64"])).unwrap_err();
    assert!(error.to_string().contains("cannot be combined"));
}

// soldr#3390: `resolve_target_triples` used to prepend a hand-rolled
// `"lint: --target `{value}`: "` prefix on top of the resolver's own
// `"soldr build --target ..."`-worded message, doubling the input and
// naming the wrong command. RED on `main`.
#[test]
fn an_unknown_target_names_the_lint_surface_exactly_once() {
    let error = resolve_target_triples(&strings(&["win-armm"])).unwrap_err();
    let message = error.to_string();
    assert!(
        message.starts_with("soldr lint --target `win-armm`"),
        "{message}"
    );
    assert_eq!(message.matches("win-armm").count(), 1, "{message}");
    assert!(!message.contains("soldr build"), "{message}");
}

#[kernal_api::rt::tokio::test(crate = "kernal_api::rt::tokio")]
#[expect(clippy::wildcard_enum_match_arm, reason = "baseline, soldr#5136")]
async fn canonical_lint_clippy_argv_equals_the_front_door_command() {
    use crate::cargo_front_door::canonical::{command, CompilingVerb};
    let dir = kernal_api::fs::TemporaryDirectory::new().unwrap();
    for selection in [
        "features = 'all'\npackages = 'workspace'\nexclude = ['skip']",
        "features = ['b', 'a']\npackages = ['b', 'a']\ndefault-features = false\ndev-targets = false\ntarget = 'implicit'",
    ] {
        std::fs::write(dir.path().join("Cargo.toml"), format!("[workspace.metadata.soldr.cargo]\n{selection}\nclippy-args = ['-W', 'clippy::all']")).unwrap();
        let (profile, _) = crate::cargo_metadata_canonical::profile_from(dir.path()).unwrap().unwrap();
        let plan = LintPlan::parse(&strings(&["rust", "--check"])).unwrap();
        let steps = plan.rust_plan_from(dir.path(), true, &[]).await.unwrap();
        let clippy = steps.iter().find_map(|step| match step {
            PlannedStep::Cargo { label, args } if label == "clippy" => Some(args),
            _ => None,
        }).unwrap();
        let host = crate::core::TargetTriple::host().unwrap().triple();
        let expected: Vec<String> = command(&profile, CompilingVerb::Clippy, &host).split_whitespace().skip(2).map(str::to_owned).collect();
        assert_eq!(clippy, &expected);
    }
}

#[kernal_api::rt::tokio::test(crate = "kernal_api::rt::tokio")]
async fn canonical_lint_without_profile_keeps_historical_argv() {
    let dir = kernal_api::fs::TemporaryDirectory::new().unwrap();
    std::fs::write(dir.path().join("Cargo.toml"), "[workspace]\nmembers = []\n").unwrap();
    let plan = LintPlan::parse(&strings(&["rust", "--check"])).unwrap();
    let steps = plan.rust_plan_from(dir.path(), false, &[]).await.unwrap();
    assert!(matches!(&steps[1], PlannedStep::Cargo { args, .. }
        if args == &strings(&["clippy", "--workspace", "--all-targets", "--", "-D", "warnings"])));
}

#[test]
fn canonical_lint_keeps_argument_boundaries_and_cross_target_selection() {
    let dir = kernal_api::fs::TemporaryDirectory::new().unwrap();
    std::fs::write(
        dir.path().join("Cargo.toml"),
        "[workspace.metadata.soldr.cargo]\nclippy-args = ['--cfg', 'value with spaces']",
    )
    .unwrap();
    let (profile, _) = crate::cargo_metadata_canonical::profile_from(dir.path())
        .unwrap()
        .unwrap();
    let args = lint_clippy_args(Some(&profile), &[], Some("cross-target")).unwrap();
    assert_eq!(args[args.len() - 1], "value with spaces");
    assert_eq!(args.iter().filter(|arg| *arg == "--target").count(), 1);
    assert!(args
        .windows(2)
        .any(|pair| pair == ["--target", "cross-target"]));
}

#[test]
fn ci_format_is_a_soldr_flag_not_cargo_scope() {
    let plan = LintPlan::parse(&strings(&["--ci-format", "json", "-p", "x"])).unwrap();
    assert_eq!(plan.mode, LintMode::Default);
    assert_eq!(plan.ci_format, OutputFormat::Json);
    assert_eq!(plan.scope, strings(&["-p", "x"]));
    let plan = LintPlan::parse(&strings(&["rust", "--ci-format=human"])).unwrap();
    assert_eq!(plan.mode, LintMode::Rust);
    assert_eq!(plan.ci_format, OutputFormat::Human);
    assert!(plan.scope.is_empty());
    assert!(LintPlan::parse(&strings(&["--ci-format", "xml"])).is_err());
}

#[kernal_api::rt::tokio::test(crate = "kernal_api::rt::tokio")]
async fn default_lint_plans_ci_toml_linter_before_rust_and_respects_stage_filters() {
    let dir = kernal_api::fs::TemporaryDirectory::new().unwrap();
    std::fs::write(dir.path().join("Cargo.toml"), "[workspace]\nmembers = []\n").unwrap();
    let pin = "forge-ci/ci.yml@0123456789abcdef0123456789abcdef01234567";
    std::fs::write(
        dir.path().join("ci.toml"),
        format!("schema = 3\nlinter = \"{pin}\"\n"),
    )
    .unwrap();

    // Keep the fixture independent of any enclosing temporary checkout.
    std::fs::create_dir_all(dir.path().join(".git")).unwrap();

    // Default `soldr lint` plans `ci: ci-lint` FIRST, before fmt/clippy/dylint.
    let plan = LintPlan::parse(&strings(&["--check"])).unwrap();
    let steps = plan.rust_plan_from(dir.path(), false, &[]).await.unwrap();
    assert_eq!(steps[0].label(), crate::lint_gate::CI_LINT_STEP_LABEL);
    assert!(matches!(steps[0], PlannedStep::Ci(_)));

    // `--only ci` selects ONLY the ci-lint step (no Cargo steps).
    let only_ci = LintPlan::parse(&strings(&["--only", "ci"])).unwrap();
    let only_ci_steps = only_ci
        .rust_plan_from(dir.path(), false, &[])
        .await
        .unwrap();
    assert_eq!(only_ci_steps.len(), 1);
    assert_eq!(
        only_ci_steps[0].label(),
        crate::lint_gate::CI_LINT_STEP_LABEL
    );

    std::fs::write(
        dir.path().join("local-gate.toml"),
        "[gate.lanes.py-static]\n",
    )
    .unwrap();
    let policy = only_ci
        .rust_plan_from(dir.path(), false, &[])
        .await
        .unwrap();
    assert_eq!(
        policy.iter().map(PlannedStep::label).collect::<Vec<_>>(),
        [
            crate::lint_gate::CI_LINT_STEP_LABEL,
            "lint-entrypoint",
            "py-policy"
        ]
    );
    let baseline = strings(&["--baseline", "ci/py-lint-baseline.json"]);
    let names_baseline = |steps: &[PlannedStep]| {
        steps.iter().any(|step| {
            matches!(step, PlannedStep::Ci(c) if c.args.windows(2).any(|pair| pair == baseline))
        })
    };
    assert!(!names_baseline(&policy));
    std::fs::create_dir_all(dir.path().join("ci")).unwrap();
    std::fs::write(dir.path().join("ci/py-lint-baseline.json"), "{}").unwrap();
    let with_baseline = only_ci
        .rust_plan_from(dir.path(), false, &[])
        .await
        .unwrap();
    assert!(names_baseline(&with_baseline));
    let scoped = LintPlan::parse(&strings(&[
        "--only",
        "lint-entrypoint",
        "--base-ref",
        "origin/topic",
    ]))
    .unwrap();
    let selected = scoped.rust_plan_from(dir.path(), false, &[]).await.unwrap();
    let [PlannedStep::Ci(command)] = selected.as_slice() else {
        panic!("expected a single pinned policy command");
    };
    assert!(command
        .args
        .ends_with(&strings(&["--base-ref", "origin/topic"])));
    assert!(command.args.iter().any(|arg| arg.ends_with(pin)));

    // `--skip ci` omits the ci-lint step while keeping Rust steps.
    let skip_ci = LintPlan::parse(&strings(&["--check", "--skip", "ci"])).unwrap();
    let skip_ci_steps = skip_ci
        .rust_plan_from(dir.path(), false, &[])
        .await
        .unwrap();
    assert!(skip_ci_steps
        .iter()
        .all(|step| !matches!(step, PlannedStep::Ci(_))));
    assert!(skip_ci_steps
        .iter()
        .any(|step| matches!(step, PlannedStep::Cargo { .. })));

    // Explicit `soldr lint rust` stays strictly Rust-scoped (#5484): no external ci-lint.
    let rust_plan = LintPlan::parse(&strings(&["rust", "--check"])).unwrap();
    let rust_steps = rust_plan
        .rust_plan_from(dir.path(), false, &[])
        .await
        .unwrap();
    assert!(rust_steps
        .iter()
        .all(|step| !matches!(step, PlannedStep::Ci(_))));
}

#[kernal_api::rt::tokio::test(crate = "kernal_api::rt::tokio")]
async fn declarative_dylint_targets_scopes_dylint_while_keeping_clippy_all_targets() {
    let dir = kernal_api::fs::TemporaryDirectory::new().unwrap();
    std::fs::write(
        dir.path().join("Cargo.toml"),
        "[workspace]\nmembers = []\n\n[workspace.metadata.soldr.lint]\ndylint_targets = [\"lib\", \"bins\"]\n",
    )
    .unwrap();
    let plan = LintPlan::parse(&strings(&["rust", "--check"])).unwrap();
    let steps = plan.rust_plan_from(dir.path(), false, &[]).await.unwrap();
    assert_eq!(
        steps,
        vec![
            PlannedStep::Cargo {
                label: "fmt".into(),
                args: strings(&["fmt", "--all", "--", "--check"]),
            },
            PlannedStep::Cargo {
                label: "clippy".into(),
                args: strings(&[
                    "clippy",
                    "--workspace",
                    "--all-targets",
                    "--",
                    "-D",
                    "warnings",
                ]),
            },
            PlannedStep::Cargo {
                label: "dylint".into(),
                args: strings(&["dylint", "--all", "--", "--workspace", "--lib", "--bins"]),
            },
        ]
    );

    // Explicit CLI target selectors win over declarative dylint_targets.
    let cli_scoped = LintPlan::parse(&strings(&["rust", "--check", "--tests"])).unwrap();
    let steps = cli_scoped
        .rust_plan_from(dir.path(), false, &[])
        .await
        .unwrap();
    let PlannedStep::Cargo { args, .. } = &steps[2] else {
        panic!("expected dylint step");
    };
    assert_eq!(
        args,
        &strings(&["dylint", "--all", "--", "--workspace", "--tests"])
    );
}

#[kernal_api::rt::tokio::test(crate = "kernal_api::rt::tokio")]
async fn declarative_dylint_targets_overrides_canonical_profile_breadth_for_dylint_only() {
    let dir = kernal_api::fs::TemporaryDirectory::new().unwrap();
    std::fs::write(
        dir.path().join("Cargo.toml"),
        "[workspace]\nmembers = []\n\n\
         [workspace.metadata.soldr.cargo]\n\
         features = 'all'\n\
         packages = 'workspace'\n\n\
         [workspace.metadata.soldr.lint]\n\
         dylint_targets = ['lib', 'bins']\n",
    )
    .unwrap();
    let plan = LintPlan::parse(&strings(&["rust", "--check"])).unwrap();
    let steps = plan.rust_plan_from(dir.path(), false, &[]).await.unwrap();
    let PlannedStep::Cargo {
        args: clippy_args, ..
    } = &steps[1]
    else {
        panic!("expected clippy step");
    };
    let PlannedStep::Cargo {
        args: dylint_args, ..
    } = &steps[2]
    else {
        panic!("expected dylint step");
    };
    assert!(
        clippy_args.contains(&"--all-targets".to_string()),
        "clippy must keep --all-targets: {clippy_args:?}"
    );
    assert!(
        !dylint_args.contains(&"--all-targets".to_string()),
        "dylint must drop --all-targets when dylint_targets is set: {dylint_args:?}"
    );
    assert!(
        dylint_args.contains(&"--lib".to_string()) && dylint_args.contains(&"--bins".to_string()),
        "dylint must receive declarative --lib --bins: {dylint_args:?}"
    );
}

#[kernal_api::rt::tokio::test(crate = "kernal_api::rt::tokio")]
async fn worker_lint_plan_skips_repo_extras_while_client_splits_them() {
    let dir = kernal_api::fs::TemporaryDirectory::new().unwrap();
    std::fs::write(
        dir.path().join("Cargo.toml"),
        "[workspace]\nmembers = []\n\n[workspace.metadata.soldr.lint]\nsteps = [\"fmt\", \"clippy\"]\nextra = [[\"nonexistent-client-only-tool\", \"--check\"]]\n",
    )
    .unwrap();
    let plan = LintPlan::parse(&strings(&["rust", "--check"])).unwrap();
    let worker_steps = plan
        .rust_plan_from_with_extras(dir.path(), false, &[], false)
        .await
        .unwrap();
    assert_eq!(worker_steps.len(), 2);
    assert!(worker_steps
        .iter()
        .all(|step| !matches!(step, PlannedStep::Extra(_))));

    let mut mixed = vec![
        PlannedStep::Cargo {
            label: "clippy".into(),
            args: strings(&["clippy"]),
        },
        PlannedStep::Extra(lint_steps::ExtraCommand {
            label: "bash lint --static-only".into(),
            program: std::path::PathBuf::from("bash"),
            args: strings(&["lint", "--static-only"]),
            cwd: dir.path().to_path_buf(),
        }),
    ];
    let extras = split_extra_steps(&mut mixed);
    assert_eq!(mixed.len(), 1);
    assert_eq!(extras.len(), 1);
    assert_eq!(extras[0].label(), "bash lint --static-only");
}

/// forge-ci/soldr#5132: `lint_clippy_args` must not emit `--all-targets` when
/// the scope already selects targets (like `--lib`) and must not duplicate `--workspace`.
#[test]
fn issue_5132_lint_clippy_with_lib_and_workspace_does_not_duplicate() {
    let with_lib = lint_clippy_args(None, &strings(&["--lib"]), None).unwrap();
    assert!(
        !with_lib.contains(&"--all-targets".to_string()),
        "clippy with --lib must not emit --all-targets: {with_lib:?}"
    );
    assert_eq!(
        with_lib.iter().filter(|a| *a == "--lib").count(),
        1,
        "{with_lib:?}"
    );

    let with_workspace = lint_clippy_args(None, &strings(&["--workspace", "--lib"]), None).unwrap();
    assert_eq!(
        with_workspace
            .iter()
            .filter(|a| *a == "--workspace")
            .count(),
        1,
        "must not duplicate --workspace: {with_workspace:?}"
    );
    assert!(
        !with_workspace.contains(&"--all-targets".to_string()),
        "{with_workspace:?}"
    );
}

/// forge-ci/soldr#5132: cross-dylint target rewriting must handle `--target=<val>`
/// without duplicating `--target` and must not panic on a trailing `--target`.
#[test]
fn issue_5132_cross_dylint_target_rewrite_handles_equals_and_trailing_target() {
    let mut plan = LintPlan::parse(&strings(&["rust", "--cross-dylint"])).unwrap();
    plan.scope = strings(&["--target=old-target"]);
    let steps = plan
        .rust_step_args(false, &strings(&["x86_64-pc-windows-msvc"]), None, None)
        .unwrap();
    let cross_dylint = &steps
        .iter()
        .find(|(_, label, _)| label == "dylint --target x86_64-pc-windows-msvc")
        .expect("cross dylint step")
        .2;
    let target_flags = cross_dylint
        .iter()
        .filter(|a| *a == "--target" || a.starts_with("--target="))
        .count();
    assert_eq!(
        target_flags, 1,
        "cross dylint must not duplicate --target: {cross_dylint:?}"
    );

    plan.scope = strings(&["--target"]);
    let steps = plan
        .rust_step_args(false, &strings(&["x86_64-pc-windows-msvc"]), None, None)
        .unwrap();
    let cross_dylint = &steps
        .iter()
        .find(|(_, label, _)| label == "dylint --target x86_64-pc-windows-msvc")
        .expect("cross dylint step")
        .2;
    assert!(
        cross_dylint
            .windows(2)
            .any(|pair| pair == ["--target", "x86_64-pc-windows-msvc"]),
        "{cross_dylint:?}"
    );
}

#[test]
fn dependency_step_command_scrubs_porcelain_and_rustc_wrapper_mirror() {
    let _lock = crate::TEST_PROCESS_ENV_LOCK
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    // Even when the parent already carries SOLDR_INTERNAL_INHERIT_PROCESS_GROUP=1
    // (which configure_cargo_child_for_timeout scrubs), dependency_step_command
    // must keep "1" set on the child.
    let _pg = crate::EnvVarGuard::set(crate::core::EnvKey::SoldrInternalInheritProcessGroup, "1");
    let command = dependency_step_command(
        std::path::Path::new("/usr/local/bin/soldr"),
        &["deny".to_string(), "check".to_string()],
        false,
    );
    assert!(command.get_args().eq(["cargo", "deny", "check"]));
    let envs: std::collections::HashMap<_, _> = command
        .get_envs()
        .map(|(k, v)| (k.to_owned(), v.map(ToOwned::to_owned)))
        .collect();
    for key in [
        "SOLDR_PORCELAIN",
        "RUSTC_WRAPPER",
        "SOLDR_EFFECTIVE_RUSTC_WRAPPER",
        "RUSTC_WORKSPACE_WRAPPER",
        "SOLDR_DYLINT_TOOLCHAIN",
        "SOLDR_DYLINT_PREPARED_IDENTITY",
        "SOLDR_DYLINT_CACHE_IDENTITY",
    ] {
        assert_eq!(
            envs.get(std::ffi::OsStr::new(key)),
            Some(&None),
            "dependency_step_command must scrub {key}"
        );
    }
    assert_eq!(
        envs.get(std::ffi::OsStr::new("SOLDR_EFFECTIVE_RUSTC_WRAPPER_ORIGIN")),
        Some(&Some(std::ffi::OsString::from("disabled")))
    );
    assert_eq!(
        envs.get(std::ffi::OsStr::new("SOLDR_INTERNAL_SELF_SPAWN_EDGE")),
        Some(&Some(std::ffi::OsString::from("1")))
    );
    assert_eq!(
        envs.get(std::ffi::OsStr::new("SOLDR_INTERNAL_INHERIT_PROCESS_GROUP")),
        Some(&Some(std::ffi::OsString::from("1")))
    );
}

/// forge-ci/soldr#5484: `soldr lint rust` must stay strictly inside the Rust
/// workspace and never plan `shellcheck` or Python steps even when the parent
/// directory has `.git` + ambient `.sh` scripts or the workspace itself has
/// `.sh` / `pyproject.toml` files.
#[test]
fn issue_5484_lint_rust_never_plans_shellcheck_or_walks_parent_git_root() {
    let parent = kernal_api::fs::TemporaryDirectory::new().unwrap();
    std::fs::create_dir_all(parent.path().join(".git")).unwrap();
    std::fs::write(
        parent.path().join("ambient.sh"),
        "#!/bin/sh\necho $UNQUOTED\n",
    )
    .unwrap();
    let workspace = parent.path().join("workspace");
    std::fs::create_dir_all(&workspace).unwrap();
    std::fs::write(workspace.join("Cargo.toml"), "[workspace]\nmembers = []\n").unwrap();
    std::fs::write(workspace.join("local.sh"), "#!/bin/sh\necho $LOCAL\n").unwrap();
    std::fs::write(workspace.join("pyproject.toml"), "").unwrap();
    std::fs::write(workspace.join("mod.py"), "x = 1\n").unwrap();

    let plan = LintPlan::parse(&strings(&["rust", "--check"])).unwrap();
    assert_eq!(plan.mode, LintMode::Rust);
    let steps = crate::cli_runtime::drive_sync(
        plan.rust_plan_from(&workspace, false, &[]),
        crate::platform::wait::PROBE,
    )
    .expect("drive")
    .unwrap();
    assert_eq!(
        steps,
        vec![
            PlannedStep::Cargo {
                label: "fmt".into(),
                args: strings(&["fmt", "--all", "--", "--check"]),
            },
            PlannedStep::Cargo {
                label: "clippy".into(),
                args: strings(&[
                    "clippy",
                    "--workspace",
                    "--all-targets",
                    "--",
                    "-D",
                    "warnings",
                ]),
            },
            PlannedStep::Cargo {
                label: "dylint".into(),
                args: strings(&["dylint", "--all", "--", "--workspace", "--all-targets"]),
            },
        ]
    );
}

#[test]
fn help_after_a_suite_name_is_recognised_before_the_scan() {
    let args = |list: &[&str]| list.iter().map(|arg| arg.to_string()).collect::<Vec<_>>();
    assert!(help_requested(&args(&["rust", "--help"])));
    assert!(help_requested(&args(&["-h"])));
    assert!(!help_requested(&args(&["rust", "--check"])));
    assert!(!help_requested(&args(&["rust", "--", "--help"])));
    print_lint_help().expect("lint help renders");
}

fn write_soldr_platform_canonical_workspace(
    dir: &std::path::Path,
    canonical_section: &str,
    with_kernal_api: bool,
) {
    let body = format!(
        "[workspace]\nmembers = [\"crates/soldr-platform\", \"crates/soldr-cli\"]\n\n\
         [workspace.metadata.soldr]\ntargets = [\n\
         \"x86_64-pc-windows-msvc\",\n\
         \"x86_64-pc-windows-gnu\",\n\
         \"aarch64-pc-windows-msvc\",\n\
         \"x86_64-apple-darwin\",\n\
         \"aarch64-apple-darwin\",\n\
         \"x86_64-unknown-linux-gnu\",\n\
         \"aarch64-unknown-linux-gnu\",\n\
         \"x86_64-unknown-linux-musl\",\n\
         \"aarch64-unknown-linux-musl\",\n\
         ]\n\n\
         [workspace.metadata.soldr.lint]\ndylint_targets = [\"lib\", \"bins\"]\n\n\
         {canonical_section}\n"
    );
    std::fs::write(dir.join("Cargo.toml"), body).unwrap();
    std::fs::create_dir_all(dir.join("crates/soldr-platform/src")).unwrap();
    std::fs::write(
        dir.join("crates/soldr-platform/Cargo.toml"),
        "[package]\nname = \"soldr-platform\"\nversion = \"0.1.0\"\n",
    )
    .unwrap();
    std::fs::write(dir.join("crates/soldr-platform/src/lib.rs"), "").unwrap();
    std::fs::create_dir_all(dir.join("crates/soldr-cli/src")).unwrap();
    std::fs::write(
        dir.join("crates/soldr-cli/Cargo.toml"),
        "[package]\nname = \"soldr-cli\"\nversion = \"0.1.0\"\n",
    )
    .unwrap();
    std::fs::write(dir.join("crates/soldr-cli/src/lib.rs"), "").unwrap();
    if with_kernal_api {
        std::fs::create_dir_all(dir.join("_vender/kernal-api/src")).unwrap();
        std::fs::write(
            dir.join("_vender/kernal-api/Cargo.toml"),
            "[package]\nname = \"kernal-api\"\nversion = \"0.1.0\"\n",
        )
        .unwrap();
        std::fs::write(dir.join("_vender/kernal-api/src/lib.rs"), "").unwrap();
    }
}

fn nine_cross_targets_for_host() -> Vec<String> {
    let host = crate::pyo3_detect::host_triple();
    [
        "x86_64-pc-windows-msvc",
        "x86_64-pc-windows-gnu",
        "aarch64-pc-windows-msvc",
        "x86_64-apple-darwin",
        "aarch64-apple-darwin",
        "x86_64-unknown-linux-gnu",
        "aarch64-unknown-linux-gnu",
        "x86_64-unknown-linux-musl",
        "aarch64-unknown-linux-musl",
    ]
    .into_iter()
    .filter(|&t| t != host)
    .map(str::to_owned)
    .collect()
}

fn find_cargo_step<'a>(steps: &'a [PlannedStep], needle: &str) -> Option<(&'a str, &'a [String])> {
    steps.iter().find_map(|step| {
        if let PlannedStep::Cargo { label, args } = step {
            label
                .contains(needle)
                .then_some((label.as_str(), args.as_slice()))
        } else {
            None
        }
    })
}

const DEFAULT_CANONICAL_SECTION: &str = "[workspace.metadata.soldr.cargo]\n\
enforce = \"warn\"\n\
packages = \"workspace\"\n\
features = []\n\
default-features = true\n\
dev-targets = true\n\
target = \"explicit-host\"\n\
clippy-args = [\"-D\", \"warnings\"]\n\
unify = \"auto\"";

/// forge-ci/soldr#5558: `[workspace.metadata.soldr.cargo]` default canonical
/// profile must NOT disqualify `OrthogonalBatched` on either Forge workers or
/// local `soldr lint`, and `_vender/kernal-api/` scoping must be diff-based.
#[test]
fn issue_5558_orthogonal_batched_activates_with_default_canonical_profile() {
    let _lock = crate::TEST_PROCESS_ENV_LOCK
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    let _full = crate::EnvVarGuard::remove(crate::core::EnvKey::SoldrPushRustLintFull);

    let dir = kernal_api::fs::TemporaryDirectory::new().unwrap();
    write_soldr_platform_canonical_workspace(dir.path(), DEFAULT_CANONICAL_SECTION, true);
    let cross = nine_cross_targets_for_host();
    let plan = LintPlan::parse(&strings(&["rust", "--check"])).unwrap();

    for include_extras in [false, true] {
        let steps = crate::cli_runtime::drive_sync(
            plan.rust_plan_from_with_extras(dir.path(), false, &cross, include_extras),
            crate::platform::wait::PROBE,
        )
        .expect("drive")
        .unwrap();
        let (label, args) = find_cargo_step(&steps, "aarch64-pc-windows-msvc")
            .expect("must emit orthogonal platform step");
        assert!(
            args.contains(&"soldr-platform".to_string()),
            "include_extras={include_extras}, label={label}, args={args:?}"
        );
        assert!(
            args.contains(&"kernal-api".to_string()),
            "fail-closed without git diff must include kernal-api: {args:?}"
        );
        assert!(
            !args.contains(&"--all-targets".to_string()),
            "orthogonal platform step must not run --all-targets: {args:?}"
        );
    }

    crate::cli_runtime::drive_sync(
        async {
            let git = crate::git_fixture::Fixture(dir.path());
            git.init().await;
            git.commit("base").await;
            git.update_ref("refs/remotes/origin/main", "HEAD").await;
        },
        crate::platform::wait::PROBE,
    )
    .expect("drive git fixture");
    std::fs::write(
        dir.path().join("crates/soldr-cli/src/lib.rs"),
        "pub fn touched() {}\n",
    )
    .unwrap();
    for include_extras in [false, true] {
        let steps = crate::cli_runtime::drive_sync(
            plan.rust_plan_from_with_extras(dir.path(), false, &cross, include_extras),
            crate::platform::wait::PROBE,
        )
        .expect("drive")
        .unwrap();
        let (_, args) = find_cargo_step(&steps, "aarch64-pc-windows-msvc")
            .expect("orthogonal secondary target step");
        assert!(args.contains(&"soldr-platform".to_string()), "{args:?}");
        assert!(
            !args.contains(&"kernal-api".to_string()),
            "unchanged _vender/kernal-api must be omitted: {args:?}"
        );
    }

    std::fs::write(
        dir.path().join("_vender/kernal-api/src/lib.rs"),
        "pub fn changed() {}\n",
    )
    .unwrap();
    let steps = crate::cli_runtime::drive_sync(
        plan.rust_plan_from_with_extras(dir.path(), false, &cross, true),
        crate::platform::wait::PROBE,
    )
    .expect("drive")
    .unwrap();
    let (_, args) = find_cargo_step(&steps, "aarch64-pc-windows-msvc")
        .expect("orthogonal secondary target step");
    assert!(
        args.contains(&"kernal-api".to_string()),
        "modified _vender/kernal-api must be included: {args:?}"
    );
}

#[test]
fn issue_5558_full_flag_env_and_non_default_canonical_profile_stay_standard() {
    let _lock = crate::TEST_PROCESS_ENV_LOCK
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    let _full = crate::EnvVarGuard::remove(crate::core::EnvKey::SoldrPushRustLintFull);

    let dir = kernal_api::fs::TemporaryDirectory::new().unwrap();
    write_soldr_platform_canonical_workspace(dir.path(), DEFAULT_CANONICAL_SECTION, false);
    let cross = nine_cross_targets_for_host();

    let full_plan = LintPlan::parse(&strings(&["rust", "--check", "--full"])).unwrap();
    let full_steps = crate::cli_runtime::drive_sync(
        full_plan.rust_plan_from_with_extras(dir.path(), false, &cross, true),
        crate::platform::wait::PROBE,
    )
    .expect("drive")
    .unwrap();
    let (_, full_win_arm) = find_cargo_step(&full_steps, "clippy --target aarch64-pc-windows-msvc")
        .expect("--full must emit per-target clippy");
    assert!(
        full_win_arm.contains(&"--all-targets".to_string()),
        "--full must force --all-targets: {full_win_arm:?}"
    );
    assert!(LintPlan::parse(&strings(&["deps", "--full"])).is_err());

    let plan = LintPlan::parse(&strings(&["rust", "--check"])).unwrap();
    let _full_on = crate::EnvVarGuard::set(crate::core::EnvKey::SoldrPushRustLintFull, "1");
    let env_full_steps = crate::cli_runtime::drive_sync(
        plan.rust_plan_from_with_extras(dir.path(), false, &cross, false),
        crate::platform::wait::PROBE,
    )
    .expect("drive")
    .unwrap();
    let (_, env_full_win_arm) =
        find_cargo_step(&env_full_steps, "clippy --target aarch64-pc-windows-msvc")
            .expect("SOLDR_PUSH_RUST_LINT_FULL=1 must emit per-target clippy");
    assert!(
        env_full_win_arm.contains(&"--all-targets".to_string()),
        "SOLDR_PUSH_RUST_LINT_FULL=1 must force --all-targets: {env_full_win_arm:?}"
    );
    drop(_full_on);

    let custom_dir = kernal_api::fs::TemporaryDirectory::new().unwrap();
    write_soldr_platform_canonical_workspace(
        custom_dir.path(),
        "[workspace.metadata.soldr.cargo]\nfeatures = 'all'\nclippy-args = ['-W', 'clippy::all']",
        false,
    );
    let custom_steps = crate::cli_runtime::drive_sync(
        plan.rust_plan_from_with_extras(custom_dir.path(), false, &cross, false),
        crate::platform::wait::PROBE,
    )
    .expect("drive")
    .unwrap();
    let (_, custom_win_arm) =
        find_cargo_step(&custom_steps, "clippy --target aarch64-pc-windows-msvc")
            .expect("non-default canonical profile must preserve Standard clippy");
    assert!(
        custom_win_arm.contains(&"--all-features".to_string())
            && custom_win_arm.contains(&"clippy::all".to_string()),
        "custom canonical profile flags must be preserved: {custom_win_arm:?}"
    );
}

#[test]
fn manifest_scope_dir_uses_last_manifest_before_double_dash() {
    let mut plan = LintPlan::parse(&strings(&["rust"])).unwrap();
    plan.scope = strings(&[
        "--manifest-path",
        "first/Cargo.toml",
        "--manifest-path=second/Cargo.toml",
        "--",
        "--manifest-path",
        "ignored/Cargo.toml",
    ]);
    assert_eq!(
        plan.manifest_scope_dir().unwrap(),
        std::path::PathBuf::from("second/Cargo.toml")
    );

    plan.scope = strings(&["--", "--manifest-path", "ignored/Cargo.toml"]);
    assert_eq!(
        plan.manifest_scope_dir().unwrap(),
        std::env::current_dir().unwrap()
    );
}

#[test]
fn python_sort_alias_sets_isort_and_fix_conflicts_with_check() {
    let plan = LintPlan::parse(&strings(&["python", "--black", "--sort"])).unwrap();
    assert!(plan.python.black);
    assert!(plan.python.isort);
    assert_eq!(plan.python.fix_mode, PythonFixMode::CheckOnly);
    assert!(plan.scope.is_empty());

    let conflict = LintPlan::parse(&strings(&["python", "--fix", "--check"])).unwrap_err();
    assert!(
        matches!(conflict, SoldrError::InvalidConfiguration { .. }),
        "expected InvalidConfiguration, got {conflict:?}"
    );
    assert!(
        conflict
            .to_string()
            .contains("--fix conflicts with --check"),
        "{conflict}"
    );
}

#[test]
fn local_autofix_enables_ruff_auto_format_without_forwarding_fix_args_to_declared_checks() {
    // Local run (not --check, not CI, not worker): Rust fmt_fix + Python AutoFormat.
    let mut local = LintPlan::parse(&[]).unwrap();
    local.apply_local_autofix(false, false);
    assert!(local.fmt_fix);
    assert_eq!(local.python.fix_mode, PythonFixMode::AutoFormat);
    assert!(local.python.fix_mode.fixes_ruff());
    assert!(!local.python.fix_mode.fixes_declared_checks());

    // --check, CI=1, and SOLDR_FORGE_WORKER_BUILD=1 stay strictly CheckOnly.
    for (args, ci, worker) in [
        (&["--check"][..], false, false),
        (&[][..], true, false),
        (&[][..], false, true),
    ] {
        let mut plan = LintPlan::parse(&strings(args)).unwrap();
        plan.apply_local_autofix(ci, worker);
        assert!(!plan.fmt_fix, "args={args:?} ci={ci} worker={worker}");
        assert_eq!(
            plan.python.fix_mode,
            PythonFixMode::CheckOnly,
            "args={args:?} ci={ci} worker={worker}"
        );
    }

    // Explicit --fix stays ExplicitFix even when CI=1 and forwards fix_args.
    let mut explicit = LintPlan::parse(&strings(&["--fix"])).unwrap();
    explicit.apply_local_autofix(true, false);
    assert!(!explicit.fmt_fix);
    assert_eq!(explicit.python.fix_mode, PythonFixMode::ExplicitFix);
    assert!(explicit.python.fix_mode.fixes_ruff());
    assert!(explicit.python.fix_mode.fixes_declared_checks());
}

#[kernal_api::rt::tokio::test(crate = "kernal_api::rt::tokio")]
async fn declared_check_fix_args_require_explicit_fix_and_attestation_stays_read_only() {
    let dir = kernal_api::fs::TemporaryDirectory::new().unwrap();
    let sh = lint_steps::resolve_tool("sh", dir.path())
        .or_else(|| lint_steps::resolve_tool("cmd", dir.path()))
        .expect("shell on PATH");
    let sh_toml = toml::Value::String(sh.to_string_lossy().into_owned());
    std::fs::write(
        dir.path().join("Cargo.toml"),
        format!(
            "[workspace]\nmembers = []\n\
             [workspace.metadata.soldr.lint]\nsteps = [\"python\"]\n\
             [[workspace.metadata.soldr.lint.check]]\n\
             name = \"custom-guard\"\n\
             run = [{sh_toml}, \"-c\", \"true\"]\n\
             fix_args = [\"--mutate\"]\n"
        ),
    )
    .unwrap();
    std::fs::write(dir.path().join("app.py"), "x: int = 1\n").unwrap();

    // AutoFormat must NOT pass fix_args to declared checks.
    let mut auto_plan = LintPlan::parse(&[]).unwrap();
    auto_plan.apply_local_autofix(false, false);
    let auto_steps = auto_plan
        .rust_plan_from(dir.path(), false, &[])
        .await
        .unwrap();
    let auto_check = auto_steps
        .iter()
        .find_map(|s| match s {
            PlannedStep::Check(c) => Some(c),
            PlannedStep::Cargo { .. }
            | PlannedStep::Extra(_)
            | PlannedStep::Python(_)
            | PlannedStep::Ci(_) => None,
        })
        .expect("declared check");
    assert!(
        !auto_check.command.args.contains(&"--mutate".to_string()),
        "AutoFormat must not pass fix_args to declared checks: {:?}",
        auto_check.command.args
    );

    // ExplicitFix DOES pass fix_args to declared checks.
    let explicit_plan = LintPlan::parse(&strings(&["--fix"])).unwrap();
    let explicit_steps = explicit_plan
        .rust_plan_from(dir.path(), false, &[])
        .await
        .unwrap();
    let explicit_check = explicit_steps
        .iter()
        .find_map(|s| match s {
            PlannedStep::Check(c) => Some(c),
            PlannedStep::Cargo { .. }
            | PlannedStep::Extra(_)
            | PlannedStep::Python(_)
            | PlannedStep::Ci(_) => None,
        })
        .expect("declared check");
    assert!(
        explicit_check
            .command
            .args
            .contains(&"--mutate".to_string()),
        "Explicit --fix must pass fix_args to declared checks: {:?}",
        explicit_check.command.args
    );

    // attestation_plan() stays strictly read-only (`ruff format --check`, no `isort --fix`).
    let attest_steps = attestation_plan(dir.path()).await.unwrap();
    assert!(
        attest_steps
            .iter()
            .all(|s| s.label() != "python: ruff isort --fix"),
        "attestation_plan must never emit isort --fix: {attest_steps:?}"
    );
    let format_step = attest_steps
        .iter()
        .find_map(|s| match s {
            PlannedStep::Python(cmd) if cmd.label == "python: ruff format" => Some(cmd),
            PlannedStep::Cargo { .. }
            | PlannedStep::Extra(_)
            | PlannedStep::Python(_)
            | PlannedStep::Ci(_)
            | PlannedStep::Check(_) => None,
        })
        .expect("ruff format step");
    assert!(
        format_step.args.contains(&"--check".to_string()),
        "attestation_plan ruff format must pass --check: {:?}",
        format_step.args
    );
}

#[test]
fn suite_aliases_preserve_scope_and_filter_arguments() {
    for (args, canonical) in [
        (
            &["--skip-python", "--check"][..],
            &["--skip", "python", "--check"][..],
        ),
        (
            &["--skip-rust", "--check"][..],
            &["--skip", "rust", "--check"][..],
        ),
        (
            &["--just-python", "--check", "--only", "pyrighter"][..],
            &["python", "--check", "--only", "pyrighter"][..],
        ),
        (
            &["--check", "--just-rust", "--cross-dylint", "-p", "rust"],
            &["rust", "--check", "--cross-dylint", "-p", "rust"],
        ),
    ] {
        let args = strings(args);
        let normalized = normalize_suite(&args).unwrap();
        assert_eq!(normalized.as_ref(), strings(canonical));
        assert_eq!(
            LintPlan::parse(&normalized).unwrap(),
            LintPlan::parse(&strings(canonical)).unwrap()
        );
    }
    let args = strings(&["--just-rust", "--attest", "--check"]);
    assert_eq!(
        normalize_suite(&args).unwrap().as_ref(),
        strings(&["rust", "--attest", "--check"])
    );
    let default = strings(&["--only", "ci"]);
    assert!(matches!(
        normalize_suite(&default).unwrap(),
        Cow::Borrowed(_)
    ));
}

#[test]
fn suite_aliases_reject_conflicting_selectors_and_scopes() {
    for args in [
        ["--just-python", "--just-rust"],
        ["--skip-rust", "--just-rust"],
        ["--just-python", "--skip-python"],
        ["--just-rust", "--just-python"],
        ["--just-rust", "--ci-only"],
        ["--ci-only", "--just-python"],
        ["--just-python", "rust"],
        ["all", "--just-python"],
        ["deps", "--just-rust"],
        ["--just-python", "--just-python"],
    ] {
        assert!(normalize_suite(&strings(&args)).is_err(), "{args:?}");
    }
    let args = strings(&["--just-python", "--cross-dylint"]);
    assert!(LintPlan::parse(&normalize_suite(&args).unwrap()).is_err());
}

#[test]
fn lint_suite_policy_rejects_unpaired_spellings() {
    for flag in ["--python", "--rust", "--only-python", "--only-rust"] {
        assert!(normalize_suite(&strings(&[flag])).is_err(), "{flag}");
    }
}

/// The steps `soldr lint <args>` runs in a repository set up like soldr's own.
async fn combined_repo_steps(args: &[&str]) -> Vec<(String, String)> {
    let dir = kernal_api::fs::TemporaryDirectory::new().unwrap();
    std::fs::write(
        dir.path().join("Cargo.toml"),
        "[workspace]\nmembers = []\n\
         [workspace.metadata.dylint]\nlibraries = [{ path = 'dylints/rules' }]\n\
         [workspace.metadata.soldr.lint]\n\
         clippy_in_dylint = true\ndylint_targets = ['lib', 'bins']\n\
         [workspace.metadata.soldr.cargo]\npackages = 'workspace'\n\
         dev-targets = true\ntarget = 'explicit-host'\nclippy-args = ['-D', 'warnings']\n",
    )
    .unwrap();
    let library = dir.path().join("dylints/rules");
    std::fs::create_dir_all(&library).unwrap();
    std::fs::write(
        library.join("rust-toolchain.toml"),
        format!(
            "[toolchain]\nchannel = \"{}\"\n",
            crate::fetch::known_tools::DYLINT_DRIVER_NIGHTLY
        ),
    )
    .unwrap();
    let plan = LintPlan::parse(&strings(args)).unwrap();
    let targets = plan.resolve_cross_targets().unwrap();
    plan.rust_plan_from(dir.path(), false, &targets)
        .await
        .unwrap()
        .into_iter()
        .map(|step| {
            let PlannedStep::Cargo { label, args } = step else {
                panic!("unexpected step {step:?}");
            };
            (label, args.join(" "))
        })
        .collect()
}

#[kernal_api::rt::tokio::test(crate = "kernal_api::rt::tokio")]
async fn only_and_skip_choose_passes_before_they_are_combined() {
    let labels = |steps: Vec<(String, String)>| -> Vec<String> {
        steps.into_iter().map(|(label, _)| label).collect()
    };
    for (args, expected) in [
        (&["rust", "--check"][..], &["fmt", "clippy+dylint"][..]),
        (&["rust", "--check", "--only", "dylint"], &["dylint"]),
        (&["rust", "--check", "--only", "clippy"], &["clippy"]),
        (
            &["rust", "--check", "--only", "clippy", "--only", "dylint"],
            &["clippy+dylint"],
        ),
        (&["rust", "--check", "--skip", "clippy"], &["fmt", "dylint"]),
        (&["rust", "--check", "--skip", "dylint"], &["fmt", "clippy"]),
    ] {
        let args = [args, &["--host-only"]].concat();
        assert_eq!(
            labels(combined_repo_steps(&args).await),
            expected,
            "{args:?}"
        );
    }
}

/// `ci/push_rust_lint_combined.py` relies on these selections folding.
#[kernal_api::rt::tokio::test(crate = "kernal_api::rt::tokio")]
async fn a_combined_push_check_is_one_step_per_target() {
    let cross = if crate::pyo3_detect::host_triple() == "aarch64-apple-darwin" {
        "x86_64-pc-windows-msvc"
    } else {
        "aarch64-apple-darwin"
    };
    let (clippy, dylint) = (
        format!("clippy --target {cross}"),
        format!("dylint --target {cross}"),
    );
    for (selection, flag, kinds) in [
        (
            &["--workspace"][..],
            "--with-clippy=lib,bins ",
            "--all-targets",
        ),
        (
            &["--workspace", "--lib", "--bins"],
            "--with-clippy ",
            "--lib --bins",
        ),
        (
            &["-p", "soldr-platform", "--lib"],
            "--with-clippy ",
            "--lib",
        ),
    ] {
        let mut args = vec!["rust", "--check"];
        args.extend(selection);
        args.extend(["--cross-dylint", "--target", cross]);
        args.extend(["--only", &clippy, "--only", &dylint]);
        let steps = combined_repo_steps(&args).await;
        let [(label, argv)] = steps.as_slice() else {
            panic!("{selection:?} did not fold: {steps:?}");
        };
        assert_eq!(label, &format!("clippy+dylint --target {cross}"));
        assert!(argv.contains(flag), "{argv}");
        assert!(argv.contains(kinds), "{argv}");
        assert!(argv.contains(&format!("--target {cross}")), "{argv}");
    }
}
