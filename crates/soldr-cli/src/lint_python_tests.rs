use super::*;

#[test]
fn basedpyright_threads_clamps_between_one_and_eight() {
    assert_eq!(basedpyright_threads_for_cpus(0), 1);
    assert_eq!(basedpyright_threads_for_cpus(1), 1);
    assert_eq!(basedpyright_threads_for_cpus(4), 4);
    assert_eq!(basedpyright_threads_for_cpus(8), 8);
    assert_eq!(basedpyright_threads_for_cpus(32), 8);
}

#[test]
fn tool_args_with_places_with_flags_before_executable() {
    let uv = UvTool::new(UvOptions::default());
    let pin = parse_exact_pin("basedpyright", "1.40.0").expect("valid pin");
    let args = render_uv_args(
        &uv,
        &pin,
        &["pytest>=8.0".into(), "types-PyYAML".into()],
        PinnedToolOp::Basedpyright {
            threads: 4,
            project: None,
            baseline_discard: true,
            paths: &[],
        },
    )
    .expect("valid tool args");
    assert_eq!(
        args,
        vec![
            "--no-config",
            "tool",
            "run",
            "--isolated",
            "--from",
            "basedpyright==1.40.0",
            "--with",
            "pytest>=8.0",
            "--with",
            "types-PyYAML",
            "basedpyright",
            "--threads",
            "4",
            "--baselinemode",
            "discard",
        ]
    );
}

#[test]
fn basedpyright_with_deps_reads_explicit_pyproject_and_rejects_invalid() {
    let root = kernal_api::fs::TemporaryDirectory::new().expect("temp dir");
    std::fs::write(
        root.path().join("pyproject.toml"),
        "[dependency-groups]\ndev = [\"pytest>=8.0\", \"types-PyYAML\", \"matplotlib>=3.10\"]\n\
         [tool.soldr.lint.basedpyright]\nwith = [\"types-requests\"]\n",
    )
    .expect("write pyproject");
    let deps = basedpyright_with_deps(root.path(), &[]).expect("explicit deps");
    assert_eq!(deps, vec!["types-requests"]);

    let merged = basedpyright_with_deps(
        root.path(),
        &["pytest>=8.0".into(), "types-requests".into()],
    )
    .expect("merged deps");
    assert_eq!(merged, vec!["pytest>=8.0", "types-requests"]);

    std::fs::write(
        root.path().join("pyproject.toml"),
        "[tool.soldr.lint.basedpyright]\nwith = \"pytest\"\n",
    )
    .expect("write bad pyproject");
    let err = basedpyright_with_deps(root.path(), &[]).expect_err("must reject string");
    assert!(
        matches!(err, SoldrError::InvalidConfiguration { .. }),
        "expected InvalidConfiguration, got {err:?}"
    );
}

#[test]
fn basedpyright_with_deps_falls_back_to_safe_typing_deps_from_dependency_groups() {
    let root = kernal_api::fs::TemporaryDirectory::new().expect("temp dir");
    std::fs::write(
        root.path().join("pyproject.toml"),
        "[dependency-groups]\ndev = [\n\
         \"soldr-maturin==1.14.1.post1\",\n\
         \"pillow==11.3.0\",\n\
         \"pytest>=8.0\",\n\
         \"pytest-xdist>=3.0\",\n\
         \"PyYAML>=6.0,<7\",\n\
         \"types-PyYAML>=6.0,<7\",\n\
         \"django-stubs>=5.0\",\n\
         \"ruff>=0.12,<0.13\",\n\
         \"basedpyright==1.40.0\",\n\
         \"matplotlib>=3.10,<4\",\n\
         ]\n",
    )
    .expect("write pyproject");
    let deps = basedpyright_with_deps(root.path(), &[]).expect("fallback deps");
    assert_eq!(
        deps,
        vec!["pytest>=8.0", "types-PyYAML>=6.0,<7", "django-stubs>=5.0"]
    );
}

#[test]
fn plan_selects_pyrighter_by_default_with_and_without_pyproject() {
    let uv = UvTool::new(UvOptions::default());
    let defaults = soldr_cli_build::cargo_metadata_soldr::PythonLintConfig::default();

    // Case 1: repo has Python file and NO pyproject.toml -> pyrighter runs with no --project.
    let bare = kernal_api::fs::TemporaryDirectory::new().expect("temp dir");
    std::fs::write(bare.path().join("app.py"), "x: int = 1\n").expect("write py");
    assert!(enabled(bare.path(), &LintConfig::default()));
    let (label, args) = plan_typecheck_step(&uv, bare.path(), &defaults, &[])
        .expect("plan")
        .expect("pyrighter step");
    assert_eq!(label, "python: pyrighter");
    assert_eq!(
        args,
        vec![
            "--no-config",
            "tool",
            "run",
            "--isolated",
            "--from",
            "https://github.com/forge-ci/pyrighter/releases/download/v0.7.0/pyrighter-0.7.0-py3-none-any.whl",
            "pyrighter",
            "--threads",
            &basedpyright_threads().to_string(),
            "--baselinemode",
            "discard",
        ]
    );

    // Case 2: repo has pyproject.toml (even with [tool.basedpyright]) -> pyrighter still default.
    let with_pyproject = kernal_api::fs::TemporaryDirectory::new().expect("temp dir");
    std::fs::write(
        with_pyproject.path().join("pyproject.toml"),
        "[tool.basedpyright]\ntypeCheckingMode = \"basic\"\n\
         [tool.soldr.lint.pyrighter]\nwith = [\"types-PyYAML\"]\n",
    )
    .expect("write pyproject");
    std::fs::write(with_pyproject.path().join("app.py"), "x: int = 1\n").expect("write py");
    let (label, args) = plan_typecheck_step(&uv, with_pyproject.path(), &defaults, &[])
        .expect("plan")
        .expect("pyrighter step");
    assert_eq!(label, "python: pyrighter");
    assert_eq!(
        args,
        vec![
            "--no-config",
            "tool",
            "run",
            "--isolated",
            "--from",
            "https://github.com/forge-ci/pyrighter/releases/download/v0.7.0/pyrighter-0.7.0-py3-none-any.whl",
            "--with",
            "types-PyYAML",
            "pyrighter",
            "--threads",
            &basedpyright_threads().to_string(),
            "--project",
            &with_pyproject
                .path()
                .join("pyproject.toml")
                .to_string_lossy(),
            "--baselinemode",
            "discard",
        ]
    );
}

#[test]
fn pyrighter_opt_outs_and_legacy_basedpyright_opt_in() {
    let uv = UvTool::new(UvOptions::default());
    let root = kernal_api::fs::TemporaryDirectory::new().expect("temp dir");
    std::fs::write(root.path().join("app.py"), "x: int = 1\n").expect("write py");

    // Cargo.toml shorthand: pyrighter = false
    let bool_off = soldr_cli_build::cargo_metadata_soldr::PythonLintConfig {
        pyrighter: Some(PyrighterLintSetting::Enabled(false)),
        ..Default::default()
    };
    assert_eq!(
        plan_typecheck_step(&uv, root.path(), &bool_off, &[]).expect("opt-out"),
        None
    );

    // Cargo.toml table: pyrighter = { mode = "off" }
    let mode_off = soldr_cli_build::cargo_metadata_soldr::PythonLintConfig {
        pyrighter: Some(PyrighterLintSetting::Overrides(Box::new(
            PyrighterLintConfig {
                mode: BasedpyrightMode::Off,
                ..Default::default()
            },
        ))),
        ..Default::default()
    };
    assert_eq!(
        plan_typecheck_step(&uv, root.path(), &mode_off, &[]).expect("mode off"),
        None
    );

    // Legacy Cargo.toml opt-out: basedpyright = { mode = "off" }
    let legacy_off = soldr_cli_build::cargo_metadata_soldr::PythonLintConfig {
        basedpyright: Some(crate::cargo_metadata_soldr::BasedpyrightLintConfig {
            mode: BasedpyrightMode::Off,
            ..Default::default()
        }),
        ..Default::default()
    };
    assert_eq!(
        plan_typecheck_step(&uv, root.path(), &legacy_off, &[]).expect("legacy off"),
        None
    );

    // Explicit legacy opt-in: basedpyright = { mode = "all" }
    let legacy_on = soldr_cli_build::cargo_metadata_soldr::PythonLintConfig {
        basedpyright: Some(crate::cargo_metadata_soldr::BasedpyrightLintConfig::default()),
        ..Default::default()
    };
    let (label, args) = plan_typecheck_step(&uv, root.path(), &legacy_on, &[])
        .expect("legacy on")
        .expect("basedpyright step");
    assert_eq!(label, "python: basedpyright");
    assert!(args.contains(&"basedpyright==1.40.0".to_owned()));

    // pyproject.toml opt-outs
    let defaults = soldr_cli_build::cargo_metadata_soldr::PythonLintConfig::default();
    for toml_body in [
        "[tool.soldr.lint]\npyrighter = false\n",
        "[tool.soldr.lint.pyrighter]\nmode = \"off\"\n",
        "[tool.soldr.lint.pyrighter]\nenabled = false\n",
        "[tool.soldr.lint.basedpyright]\nmode = \"off\"\n",
    ] {
        std::fs::write(root.path().join("pyproject.toml"), toml_body).expect("write");
        assert_eq!(
            plan_typecheck_step(&uv, root.path(), &defaults, &[]).expect("pyproject opt-out"),
            None,
            "expected opt-out for:\n{toml_body}"
        );
    }

    // pyproject.toml python = false disables entire lane
    std::fs::write(
        root.path().join("pyproject.toml"),
        "[tool.soldr.lint]\npython = false\n",
    )
    .expect("write");
    assert!(!enabled(root.path(), &LintConfig::default()));

    // Invalid mode fails loud
    std::fs::write(
        root.path().join("pyproject.toml"),
        "[tool.soldr.lint.pyrighter]\nmode = \"bogus\"\n",
    )
    .expect("write");
    assert!(matches!(
        plan_typecheck_step(&uv, root.path(), &defaults, &[]),
        Err(SoldrError::InvalidConfiguration { .. })
    ));
}

#[test]
fn vendored_python_does_not_enable_python_lint_on_rust_only_repo() {
    let root = kernal_api::fs::TemporaryDirectory::new().expect("temp dir");
    std::fs::create_dir_all(root.path().join("_vender/dep")).expect("mkdir");
    std::fs::create_dir_all(root.path().join("vendor/dep")).expect("mkdir");
    std::fs::write(root.path().join("_vender/dep/script.py"), "x = 1\n").expect("write");
    std::fs::write(root.path().join("vendor/dep/script.py"), "x = 1\n").expect("write");
    assert!(!enabled(root.path(), &LintConfig::default()));

    std::fs::write(root.path().join("tool.py"), "x = 1\n").expect("write");
    assert!(enabled(root.path(), &LintConfig::default()));
}

#[test]
fn build_dist_and_cache_dirs_do_not_enable_python_lint() {
    let root = kernal_api::fs::TemporaryDirectory::new().expect("temp dir");
    for dir in ["build", "dist", ".cache", ".act-cache", ".act-artifacts"] {
        std::fs::create_dir_all(root.path().join(dir)).expect("mkdir");
        std::fs::write(root.path().join(dir).join("gen.py"), "x = 1\n").expect("write");
    }
    assert!(
        !enabled(root.path(), &LintConfig::default()),
        "generated build/dist/cache dirs must not trigger Python lint"
    );
}

#[test]
fn pyproject_invalid_python_setting_fails_loud() {
    let root = kernal_api::fs::TemporaryDirectory::new().expect("temp dir");
    std::fs::write(root.path().join("app.py"), "x = 1\n").expect("write py");
    std::fs::write(
        root.path().join("pyproject.toml"),
        "[tool.soldr.lint]\npython = \"bogus\"\n",
    )
    .expect("write bad pyproject");
    let err = plan(
        root.path(),
        &LintConfig::default(),
        PythonLintFlags::default(),
    )
    .expect_err("invalid [tool.soldr.lint].python must fail loud");
    assert!(
        matches!(err, SoldrError::InvalidConfiguration { .. }),
        "expected InvalidConfiguration, got {err:?}"
    );
}

#[test]
fn plan_pyrighter_supports_pypi_source_and_custom_wheel_url() {
    let root = kernal_api::fs::TemporaryDirectory::new().expect("temp dir");
    std::fs::write(root.path().join("pyproject.toml"), "[tool.pyrighter]\n")
        .expect("write pyproject");
    let uv = UvTool::new(UvOptions::default());

    let pypi_cfg = PyrighterLintConfig {
        version: "0.4.0".into(),
        source: PyrighterSource::Pypi,
        ..PyrighterLintConfig::default()
    };
    let pypi_args = plan_pyrighter_args(&uv, root.path(), &pypi_cfg, &[]).expect("pypi args");
    assert!(pypi_args.contains(&"pyrighter==0.4.0".to_owned()));

    let bad_url_cfg = PyrighterLintConfig {
        url: Some("http://insecure.example/pyrighter.whl".into()),
        ..PyrighterLintConfig::default()
    };
    assert!(plan_pyrighter_args(&uv, root.path(), &bad_url_cfg, &[]).is_err());
}

#[test]
fn ruff_checks_auto_fix_vs_check_only_and_flag_overrides() {
    let defaults = RuffLintConfig::default();

    // Check-only: no isort --fix, ruff format --check, ruff check --extend-select I.
    assert_eq!(
        ruff_checks(
            &defaults,
            PythonLintFlags {
                black: false,
                isort: false,
                fix_mode: PythonFixMode::CheckOnly,
            },
        ),
        vec![
            ("python: ruff format", RuffCheckKind::Format { check: true }),
            (
                "python: ruff check",
                RuffCheckKind::Check {
                    select_mode: RuffSelectMode::ExtendSelectImports,
                },
            ),
        ]
    );

    // Local AutoFormat & ExplicitFix both emit isort --fix + mutating ruff format + verify check.
    for mode in [PythonFixMode::AutoFormat, PythonFixMode::ExplicitFix] {
        assert_eq!(
            ruff_checks(
                &defaults,
                PythonLintFlags {
                    black: false,
                    isort: false,
                    fix_mode: mode,
                },
            ),
            vec![
                ("python: ruff isort --fix", RuffCheckKind::IsortFix),
                (
                    "python: ruff format",
                    RuffCheckKind::Format { check: false },
                ),
                (
                    "python: ruff check",
                    RuffCheckKind::Check {
                        select_mode: RuffSelectMode::ExtendSelectImports,
                    },
                ),
            ]
        );
    }

    // CLI --black and --isort/--sort re-enable modes disabled in config.
    let disabled = RuffLintConfig {
        black: false,
        isort: false,
        ..defaults
    };
    assert_eq!(
        ruff_checks(
            &disabled,
            PythonLintFlags {
                black: true,
                isort: true,
                fix_mode: PythonFixMode::AutoFormat,
            },
        )
        .len(),
        3
    );
}

#[test]
fn pyproject_can_pin_a_newer_ruff_for_repo_specific_rules() {
    let root = kernal_api::fs::TemporaryDirectory::new().unwrap();
    let path = root.path().join("pyproject.toml");
    let config = RuffLintConfig::default();
    assert_eq!(
        ruff_pin(root.path(), &config)
            .unwrap()
            .version()
            .to_string(),
        config.version
    );
    std::fs::write(&path, "[tool.soldr.lint.ruff]\nversion = '0.17.8'\n").unwrap();
    assert_eq!(
        ruff_pin(root.path(), &config)
            .unwrap()
            .version()
            .to_string(),
        "0.17.8"
    );
    std::fs::write(&path, "[tool.soldr.lint.ruff]\nversion = '>=0.16'\n").unwrap();
    assert!(ruff_pin(root.path(), &config).is_err());
}
