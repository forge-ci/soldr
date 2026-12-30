use super::*;

#[test]
fn default_pin_matches_soldrs_own_ci_toml() {
    let doc: toml::Table = toml::from_str(include_str!("../../../ci.toml")).unwrap();
    assert_eq!(
        doc["linter"].as_str(),
        Some(DEFAULT_CI_YML_PIN),
        "bump DEFAULT_CI_YML_PIN with ci.toml"
    );
}

#[test]
fn malformed_pin_is_an_error() {
    let dir = kernal_api::fs::TemporaryDirectory::new().unwrap();
    std::fs::write(dir.path().join("ci.toml"), "linter = \"nope\"\n").unwrap();
    assert!(resolve_pin(dir.path()).is_err());
}

#[test]
fn argv_passes_arguments_through() {
    let argv = gate_argv("o/r@abc", &["--lane".into(), "rust".into()]);
    assert_eq!(
        argv.join(" "),
        "uvx --with pyyaml --from git+https://github.com/o/r@abc ci-lint local-gate run --lane rust"
    );
}

#[test]
fn ci_lint_args_selects_precheck_or_local_gate_lint() {
    let dir = kernal_api::fs::TemporaryDirectory::new().unwrap();
    assert_eq!(ci_lint_args_for_root(dir.path()).unwrap(), None);

    std::fs::create_dir_all(dir.path().join(".github/workflows")).unwrap();
    let args = ci_lint_args_for_root(dir.path()).unwrap().unwrap();
    assert!(args.iter().any(|a| a.ends_with(DEFAULT_CI_YML_PIN)));
    assert!(args.iter().any(|a| a == "precheck"));
    assert!(args.iter().any(|a| a == "--workflow-only"));
    std::fs::write(dir.path().join("ci.toml"), "schema = 3\n").unwrap();
    let project = ci_lint_args_for_root(dir.path()).unwrap().unwrap();
    assert!(project.iter().any(|a| a.ends_with(DEFAULT_CI_YML_PIN)));
    assert!(!project.iter().any(|a| a == "--workflow-only"));

    // ci.toml with a pinned linter and no local-gate.toml runs `precheck --local`.
    let pin = "forge-ci/ci.yml@0123456789abcdef0123456789abcdef01234567";
    std::fs::write(
        dir.path().join("ci.toml"),
        format!("schema = 3\nlinter = \"{pin}\"\n"),
    )
    .unwrap();
    assert_eq!(
        ci_lint_args_for_root(dir.path()).unwrap(),
        Some(vec![
            "--from".into(),
            format!("git+https://github.com/{pin}"),
            "--with".into(),
            "pyyaml".into(),
            "ci-lint".into(),
            "precheck".into(),
            "--local".into(),
            "--repo".into(),
            ".".into(),
        ])
    );

    // Adding local-gate.toml switches to `ci-lint local-gate lint --repo .`.
    std::fs::write(dir.path().join("local-gate.toml"), "[gate]\n").unwrap();
    assert_eq!(
        ci_lint_args_for_root(dir.path()).unwrap(),
        Some(vec![
            "--from".into(),
            format!("git+https://github.com/{pin}"),
            "--with".into(),
            "pyyaml".into(),
            "ci-lint".into(),
            "local-gate".into(),
            "lint".into(),
            "--repo".into(),
            ".".into(),
        ])
    );

    std::fs::write(dir.path().join("ci.toml"), "linter = 'not-a-pin'\n").unwrap();
    assert!(ci_lint_args_for_root(dir.path()).is_err());
}
