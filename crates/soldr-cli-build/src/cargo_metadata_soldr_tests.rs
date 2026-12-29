//! Unit tests for [`super`] (`cargo_metadata_soldr`).

use super::*;

/// Helper: write a Cargo.toml fixture to `tmpdir/Cargo.toml` and
/// return the path.
fn write_fixture(tmpdir: &Path, body: &str) -> PathBuf {
    let p = tmpdir.join("Cargo.toml");
    std::fs::write(&p, body).expect("write fixture");
    p
}

#[test]
fn reads_workspace_metadata() {
    let tmp = kernal_api::fs::TemporaryDirectory::new().expect("tmpdir");
    let p = write_fixture(
        tmp.path(),
        r#"
[workspace]

[workspace.metadata.soldr]
targets = [
    "x86_64-pc-windows-msvc",
    "aarch64-apple-darwin",
]
"#,
    );
    let meta = read_soldr_metadata(&p).expect("parse");
    assert_eq!(
        meta.targets,
        vec![
            "x86_64-pc-windows-msvc".to_string(),
            "aarch64-apple-darwin".to_string(),
        ]
    );
}

#[test]
fn reads_package_metadata_when_no_workspace() {
    let tmp = kernal_api::fs::TemporaryDirectory::new().expect("tmpdir");
    let p = write_fixture(
        tmp.path(),
        r#"
[package]
name = "thing"
version = "0.1.0"

[package.metadata.soldr]
targets = ["x86_64-unknown-linux-gnu"]
"#,
    );
    let meta = read_soldr_metadata(&p).expect("parse");
    assert_eq!(meta.targets, vec!["x86_64-unknown-linux-gnu".to_string()]);
}

#[test]
fn workspace_metadata_wins_over_package() {
    let tmp = kernal_api::fs::TemporaryDirectory::new().expect("tmpdir");
    let p = write_fixture(
        tmp.path(),
        r#"
[package]
name = "thing"
version = "0.1.0"

[package.metadata.soldr]
targets = ["aarch64-unknown-linux-musl"]

[workspace]

[workspace.metadata.soldr]
targets = ["x86_64-pc-windows-msvc"]
"#,
    );
    let meta = read_soldr_metadata(&p).expect("parse");
    // workspace block wins
    assert_eq!(meta.targets, vec!["x86_64-pc-windows-msvc".to_string()]);
}

#[test]
fn no_metadata_returns_empty() {
    let tmp = kernal_api::fs::TemporaryDirectory::new().expect("tmpdir");
    let p = write_fixture(
        tmp.path(),
        r#"
[package]
name = "thing"
version = "0.1.0"
"#,
    );
    let meta = read_soldr_metadata(&p).expect("parse");
    assert!(meta.targets.is_empty());
}

#[test]
fn declared_targets_from_reads_the_workspace_list_given_the_manifest_file() {
    let tmp = kernal_api::fs::TemporaryDirectory::new().expect("tmpdir");
    let p = write_fixture(
        tmp.path(),
        r#"
[workspace]

[workspace.metadata.soldr]
targets = ["x86_64-pc-windows-msvc", "aarch64-apple-darwin"]
"#,
    );
    let targets = declared_targets_from(&p).expect("declared targets");
    assert_eq!(
        targets,
        vec![
            "x86_64-pc-windows-msvc".to_string(),
            "aarch64-apple-darwin".to_string(),
        ]
    );
}

#[test]
fn declared_targets_from_walks_up_from_a_directory() {
    let tmp = kernal_api::fs::TemporaryDirectory::new().expect("tmpdir");
    write_fixture(
        tmp.path(),
        "[workspace]\n\n[workspace.metadata.soldr]\ntargets = [\"x86_64-unknown-linux-musl\"]\n",
    );
    let nested = tmp.path().join("a").join("b");
    std::fs::create_dir_all(&nested).expect("mkdir");
    let targets = declared_targets_from(&nested).expect("declared targets");
    assert_eq!(targets, vec!["x86_64-unknown-linux-musl".to_string()]);
}

#[test]
fn declared_targets_from_is_empty_when_the_section_is_absent() {
    let tmp = kernal_api::fs::TemporaryDirectory::new().expect("tmpdir");
    let p = write_fixture(
        tmp.path(),
        "[package]\nname = \"thing\"\nversion = \"0.1.0\"\n",
    );
    let targets = declared_targets_from(&p).expect("declared targets");
    assert!(targets.is_empty());
}

#[test]
fn declared_targets_from_is_empty_when_no_manifest_is_found() {
    // A directory with no Cargo.toml ancestor within the tempdir: unlike
    // `find_cargo_toml_returns_none_when_missing`, this only needs to
    // observe "no panic and no error", since a real Cargo.toml might
    // exist above the OS temp directory on some hosts.
    let tmp = kernal_api::fs::TemporaryDirectory::new().expect("tmpdir");
    let nested = tmp.path().join("nothing-here");
    std::fs::create_dir_all(&nested).expect("mkdir");
    let _ = declared_targets_from(&nested);
}

#[test]
fn reads_prefer_newer_global() {
    let tmp = kernal_api::fs::TemporaryDirectory::new().expect("tmpdir");
    let root = tmp.path().join("workspace");
    let nested = root.join("member").join("src");
    std::fs::create_dir_all(&nested).expect("nested workspace member");
    write_fixture(
        &root,
        "[workspace]\n\n[workspace.metadata.soldr]\nprefer_newer_global = true\n",
    );
    std::fs::write(
        root.join("member").join("Cargo.toml"),
        "[package]\nname = \"member\"\nversion = \"0.1.0\"\n",
    )
    .expect("member manifest");

    assert!(prefer_newer_global_from(&nested));
}

#[test]
fn malformed_and_missing_manifest_return_typed_errors() {
    let tmp = kernal_api::fs::TemporaryDirectory::new().expect("tmpdir");
    let p = write_fixture(tmp.path(), "this is = = not valid toml");
    let err = read_soldr_metadata(&p).expect_err("malformed");
    assert!(
        matches!(
            &err,
            SoldrError::ManifestParse {
                kind: "Cargo.toml",
                path,
                ..
            } if path == &p
        ),
        "expected ManifestParse, got {err:?}"
    );
    let msg = err.to_string();
    assert!(msg.contains("parse"), "msg: {msg}");
    assert!(msg.contains("Cargo.toml"), "msg: {msg}");

    let missing = tmp.path().join("does-not-exist").join("Cargo.toml");
    let read_err = read_soldr_metadata(&missing).expect_err("missing manifest");
    assert!(
        matches!(
            &read_err,
            SoldrError::ManifestRead {
                kind: "Cargo.toml",
                path,
                ..
            } if path == &missing
        ),
        "expected ManifestRead, got {read_err:?}"
    );
}

#[test]
fn find_cargo_toml_walks_up() {
    let tmp = kernal_api::fs::TemporaryDirectory::new().expect("tmpdir");
    let p = write_fixture(tmp.path(), "[package]\nname = \"x\"\nversion = \"0\"\n");
    // create a nested subdir
    let nested = tmp.path().join("a").join("b").join("c");
    std::fs::create_dir_all(&nested).expect("mkdir");
    let found = find_cargo_toml(&nested).expect("walked up");
    assert_eq!(found, p);
}

#[test]
fn reads_workspace_linker() {
    let tmp = kernal_api::fs::TemporaryDirectory::new().expect("tmpdir");
    let p = write_fixture(
        tmp.path(),
        r#"
[workspace]

[workspace.metadata.soldr]
linker = "reld"
"#,
    );
    let meta = read_soldr_metadata(&p).expect("parse");
    assert_eq!(meta.linker.as_deref(), Some("reld"));
}

#[test]
fn reads_package_linker_when_no_workspace() {
    let tmp = kernal_api::fs::TemporaryDirectory::new().expect("tmpdir");
    let p = write_fixture(
        tmp.path(),
        r#"
[package]
name = "thing"
version = "0.1.0"

[package.metadata.soldr]
linker = "mold"
"#,
    );
    let meta = read_soldr_metadata(&p).expect("parse");
    assert_eq!(meta.linker.as_deref(), Some("mold"));
}

#[test]
fn no_metadata_linker_is_none() {
    let tmp = kernal_api::fs::TemporaryDirectory::new().expect("tmpdir");
    let p = write_fixture(
        tmp.path(),
        r#"
[package]
name = "thing"
version = "0.1.0"
"#,
    );
    let meta = read_soldr_metadata(&p).expect("parse");
    assert!(meta.linker.is_none());
}

#[test]
fn find_cargo_toml_returns_none_when_missing() {
    let tmp = kernal_api::fs::TemporaryDirectory::new().expect("tmpdir");
    let nested = tmp.path().join("nothing-here");
    std::fs::create_dir_all(&nested).expect("mkdir");
    // tmp is under TEMP which has no Cargo.toml ancestor on a
    // freshly-created TempDir; but the actual filesystem may
    // have one above TEMP. Use the canonical root to verify the
    // None path is reachable in principle.
    // We can't guarantee no Cargo.toml exists above tmpdir on
    // every host, so only assert this is a safe call (no panic).
    let _ = find_cargo_toml(&nested);
}

#[test]
fn lint_table_absent_means_todays_behavior() {
    let tmp = kernal_api::fs::TemporaryDirectory::new().expect("tmpdir");
    let p = write_fixture(tmp.path(), "[workspace]\n");
    let (config, root) = lint_config_from(&p).expect("config");
    assert_eq!(config, LintConfig::default());
    assert_eq!(
        root.as_ref().map(soldr_core::core::WorkspaceRoot::as_path),
        Some(tmp.path())
    );
}

#[test]
fn lint_table_parses_steps_in_order_and_extras() {
    let tmp = kernal_api::fs::TemporaryDirectory::new().expect("tmpdir");
    let p = write_fixture(
        tmp.path(),
        r#"
[workspace]

[workspace.metadata.soldr.lint]
steps = ["dylint", "fmt"]
extra = [["ruff", "check", "."], ["python", "ci/guard.py"]]
"#,
    );
    let (config, _) = lint_config_from(&p).expect("config");
    assert_eq!(config.steps, vec![LintStep::Dylint, LintStep::Fmt]);
    assert_eq!(
        config.extra,
        vec![
            vec!["ruff".to_string(), "check".into(), ".".into()],
            vec!["python".to_string(), "ci/guard.py".into()],
        ]
    );
}

#[test]
fn lint_extra_without_steps_keeps_every_builtin() {
    let tmp = kernal_api::fs::TemporaryDirectory::new().expect("tmpdir");
    let p = write_fixture(
        tmp.path(),
        "[workspace]\n[workspace.metadata.soldr.lint]\nextra = [[\"ruff\"]]\n",
    );
    let (config, _) = lint_config_from(&p).expect("config");
    assert_eq!(config.steps, LintStep::ALL.to_vec());
    assert_eq!(config.extra.len(), 1);
}

#[test]
fn lint_unknown_step_is_a_typed_error() {
    let table = LintMetadata {
        steps: Some(vec!["fmt".into(), "ruff".into()]),
        extra: Vec::new(),
        ..LintMetadata::default()
    };
    assert_eq!(
        table.resolve(),
        Err(LintConfigError::UnknownStep {
            name: "ruff".into()
        })
    );
    let tmp = kernal_api::fs::TemporaryDirectory::new().expect("tmpdir");
    let p = write_fixture(
        tmp.path(),
        "[workspace]\n[workspace.metadata.soldr.lint]\nsteps = [\"fmt\", \"ruff\"]\n",
    );
    let err = lint_config_from(&p).expect_err("unknown step");
    assert!(
        matches!(&err, SoldrError::InvalidConfiguration { message } if message.contains("\"ruff\"")),
        "expected InvalidConfiguration from LintConfigError, got {err:?}"
    );
    let error = err.to_string();
    assert!(error.contains("\"ruff\""), "{error}");
}

#[test]
fn lint_duplicate_step_and_empty_extra_are_rejected() {
    let dup = LintMetadata {
        steps: Some(vec!["fmt".into(), "fmt".into()]),
        extra: Vec::new(),
        ..LintMetadata::default()
    };
    assert_eq!(
        dup.resolve(),
        Err(LintConfigError::DuplicateStep { name: "fmt".into() })
    );
    let empty = LintMetadata {
        steps: None,
        extra: vec![vec![]],
        ..LintMetadata::default()
    };
    assert_eq!(
        empty.resolve(),
        Err(LintConfigError::EmptyExtraCommand { index: 0 })
    );
}

#[test]
fn lint_table_parses_and_validates_dylint_targets() {
    let tmp = kernal_api::fs::TemporaryDirectory::new().expect("tmpdir");
    let p = write_fixture(
        tmp.path(),
        r#"
[workspace]

[workspace.metadata.soldr.lint]
dylint_targets = ["lib", "bins"]
"#,
    );
    let (config, _) = lint_config_from(&p).expect("config");
    assert_eq!(config.steps, LintStep::ALL.to_vec());
    assert_eq!(
        config.dylint_targets,
        Some(vec![DylintTarget::Lib, DylintTarget::Bins])
    );

    let all = LintMetadata {
        steps: None,
        extra: Vec::new(),
        dylint_targets: Some(vec![
            "lib".into(),
            "bins".into(),
            "tests".into(),
            "examples".into(),
            "benches".into(),
            "all-targets".into(),
        ]),
        ..LintMetadata::default()
    }
    .resolve()
    .expect("all supported dylint targets");
    assert_eq!(
        all.dylint_targets.as_deref(),
        Some(DylintTarget::ALL.as_slice())
    );

    assert_eq!(
        LintMetadata {
            dylint_targets: Some(vec![]),
            ..Default::default()
        }
        .resolve(),
        Err(LintConfigError::EmptyDylintTargets)
    );
    assert_eq!(
        LintMetadata {
            dylint_targets: Some(vec!["lib".into(), "bogus".into()]),
            ..Default::default()
        }
        .resolve(),
        Err(LintConfigError::UnknownDylintTarget {
            name: "bogus".into()
        })
    );
    assert_eq!(
        LintMetadata {
            dylint_targets: Some(vec!["lib".into(), "lib".into()]),
            ..Default::default()
        }
        .resolve(),
        Err(LintConfigError::DuplicateDylintTarget { name: "lib".into() })
    );
}

#[test]
fn lint_table_rejects_unknown_keys() {
    let tmp = kernal_api::fs::TemporaryDirectory::new().expect("tmpdir");
    let p = write_fixture(
        tmp.path(),
        "[workspace]\n[workspace.metadata.soldr.lint]\nstep = [\"fmt\"]\n",
    );
    assert!(lint_config_from(&p).is_err());
}

#[test]
fn workspace_metadata_is_resolved_from_member_subdir_with_own_cargo_toml() {
    let tmp = kernal_api::fs::TemporaryDirectory::new().expect("tmpdir");
    write_fixture(
        tmp.path(),
        r#"
[workspace]
members = ["crates/app"]

[workspace.metadata.soldr]
targets = ["x86_64-pc-windows-msvc", "aarch64-apple-darwin"]

[workspace.metadata.soldr.lint]
extra = [["ruff", "check", "."]]
"#,
    );
    let member = tmp.path().join("crates/app");
    std::fs::create_dir_all(&member).expect("member dir");
    write_fixture(&member, "[package]\nname = \"app\"\nversion = \"0.1.0\"\n");

    let targets = declared_targets_from(&member).expect("declared targets");
    assert_eq!(
        targets,
        vec![
            "x86_64-pc-windows-msvc".to_string(),
            "aarch64-apple-darwin".to_string(),
        ],
        "declared_targets_from must walk up past member Cargo.toml to [workspace]"
    );

    let (lint_cfg, root) = lint_config_from(&member).expect("lint config");
    assert_eq!(
        lint_cfg.extra,
        vec![vec![
            "ruff".to_string(),
            "check".to_string(),
            ".".to_string()
        ]],
        "lint_config_from must walk up past member Cargo.toml to [workspace]"
    );
    assert_eq!(
        root.as_ref().map(|r| r.as_path()),
        Some(std::path::absolute(tmp.path()).expect("abs").as_path())
    );
}

#[test]
fn python_pyrighter_settings_deserialize_bool_table_and_legacy_basedpyright() {
    let tmp = kernal_api::fs::TemporaryDirectory::new().expect("tmpdir");

    // Shorthand opt-out: pyrighter = false
    let p_bool_off = write_fixture(
        tmp.path(),
        "[workspace]\n[workspace.metadata.soldr.lint.python]\npyrighter = false\n",
    );
    let (cfg, _) = lint_config_from(&p_bool_off).expect("pyrighter = false");
    assert_eq!(
        cfg.python,
        PythonLintSetting::Overrides(Box::new(PythonLintConfig {
            pyrighter: Some(PyrighterLintSetting::Enabled(false)),
            ..PythonLintConfig::default()
        }))
    );

    // Table override with mode = "off"
    let p_mode_off = write_fixture(
        tmp.path(),
        "[workspace]\n[workspace.metadata.soldr.lint.python.pyrighter]\nmode = \"off\"\n",
    );
    let (cfg, _) = lint_config_from(&p_mode_off).expect("pyrighter mode = off");
    assert_eq!(
        cfg.python,
        PythonLintSetting::Overrides(Box::new(PythonLintConfig {
            pyrighter: Some(PyrighterLintSetting::Overrides(Box::new(
                PyrighterLintConfig {
                    mode: BasedpyrightMode::Off,
                    ..PyrighterLintConfig::default()
                }
            ))),
            ..PythonLintConfig::default()
        }))
    );

    // Explicit legacy basedpyright opt-in leaves pyrighter as None
    let p_legacy = write_fixture(
        tmp.path(),
        "[workspace]\n[workspace.metadata.soldr.lint.python.basedpyright]\nversion = \"1.40.2\"\n",
    );
    let (cfg, _) = lint_config_from(&p_legacy).expect("legacy basedpyright");
    assert_eq!(
        cfg.python,
        PythonLintSetting::Overrides(Box::new(PythonLintConfig {
            pyrighter: None,
            basedpyright: Some(BasedpyrightLintConfig {
                version: "1.40.2".into(),
                ..BasedpyrightLintConfig::default()
            }),
            ..PythonLintConfig::default()
        }))
    );
}
