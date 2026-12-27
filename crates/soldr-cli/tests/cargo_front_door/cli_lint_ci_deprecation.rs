//! soldr#4340: plain `soldr lint` runs the CI policy scan (the attestation
//! entry point), and the deprecated `soldr lint ci` warns once on stderr and
//! forwards to the same scan with an unchanged report and exit code.

use crate::common;
use soldr_cli::core::CommandEnvExt as _;
use std::path::Path;
use std::process::{Command, Output};

/// A workspace whose CI script violates `canonical-cargo-invocation`.
fn fixture(violating: bool) -> kernal_api::fs::TemporaryDirectory {
    let dir = kernal_api::fs::TemporaryDirectory::new().unwrap();
    let root = dir.path();
    std::fs::write(
        root.join("Cargo.toml"),
        "[workspace]\nmembers = ['crates/*']\n\
         [workspace.metadata.soldr.cargo]\nenforce = 'refuse'\n",
    )
    .unwrap();
    for name in ["a", "b"] {
        let member = root.join("crates").join(name);
        std::fs::create_dir_all(member.join("src")).unwrap();
        std::fs::write(
            member.join("Cargo.toml"),
            format!("[package]\nname = '{name}'\nversion = '0.1.0'\n"),
        )
        .unwrap();
        std::fs::write(member.join("src/lib.rs"), "").unwrap();
    }
    std::fs::create_dir_all(root.join("ci")).unwrap();
    if violating {
        std::fs::write(root.join("ci/test.py"), "run(\"soldr cargo test -p a\")\n").unwrap();
    }
    dir
}

fn soldr(root: &Path, args: &[&str]) -> Output {
    Command::new(common::soldr_bin())
        .args(args)
        .current_dir(root)
        .env_key(
            soldr_cli::core::EnvKey::SoldrCacheDir,
            root.join(".soldr-cache"),
        )
        .env_remove_key(soldr_cli::core::EnvKey::Ci)
        .output()
        .expect("run soldr")
}

fn text(bytes: &[u8]) -> String {
    String::from_utf8_lossy(bytes).into_owned()
}

#[test]
fn plain_soldr_lint_fails_on_a_ci_policy_violation_before_compiling() {
    let dir = fixture(true);
    let output = soldr(dir.path(), &["lint"]);
    let stderr = text(&output.stderr);
    assert_eq!(output.status.code(), Some(1), "stderr: {stderr}");
    assert!(stderr.contains("canonical-cargo-invocation"), "{stderr}");
    assert!(stderr.contains("ci/test.py"), "{stderr}");
}

#[test]
fn plain_soldr_lint_ci_format_json_is_the_lint_ci_report() {
    let dir = fixture(true);
    let new = soldr(dir.path(), &["lint", "--ci-format", "json"]);
    let old = soldr(dir.path(), &["lint", "ci", "--format", "json"]);
    assert_eq!(new.status.code(), Some(1));
    assert_eq!(old.status.code(), Some(1));
    let report: serde_json::Value = serde_json::from_slice(&new.stdout).unwrap();
    assert_eq!(report["ok"], serde_json::Value::Bool(false));
    assert_eq!(text(&new.stdout), text(&old.stdout));
}

#[test]
fn deprecated_lint_ci_warns_once_and_keeps_its_report_and_exit_code() {
    for (violating, code) in [(false, 0), (true, 1)] {
        let dir = fixture(violating);
        let output = soldr(dir.path(), &["lint", "ci", "--format", "json"]);
        let stderr = text(&output.stderr);
        assert_eq!(output.status.code(), Some(code), "stderr: {stderr}");
        let warnings: Vec<&str> = stderr
            .lines()
            .filter(|line| line.contains("`soldr lint ci` is deprecated"))
            .collect();
        assert_eq!(warnings.len(), 1, "{stderr}");
        assert!(
            warnings[0].contains("use `soldr lint --ci-format json`"),
            "{stderr}"
        );
        let report: serde_json::Value = serde_json::from_slice(&output.stdout).unwrap();
        assert_eq!(report["ok"], serde_json::Value::Bool(!violating));
    }
}

/// soldr#4347: `soldr lint --ci-only` is the scan alone -- the `lint ci`
/// report and exit code, no deprecation notice, and no cargo step.
#[test]
fn ci_only_runs_the_scan_alone_with_the_lint_ci_report() {
    for (violating, code) in [(false, 0), (true, 1)] {
        let dir = fixture(violating);
        let new = soldr(dir.path(), &["lint", "--ci-only", "--ci-format", "json"]);
        let old = soldr(dir.path(), &["lint", "ci", "--format", "json"]);
        let stderr = text(&new.stderr);
        assert_eq!(new.status.code(), Some(code), "stderr: {stderr}");
        assert_eq!(text(&new.stdout), text(&old.stdout));
        assert!(!stderr.contains("deprecated"), "{stderr}");
        assert!(!dir.path().join("target").exists(), "a cargo step ran");
    }
}

#[test]
fn ci_only_rejects_cargo_scope() {
    let dir = fixture(false);
    let output = soldr(dir.path(), &["lint", "--ci-only", "-p", "a"]);
    assert_ne!(output.status.code(), Some(0), "{}", text(&output.stderr));
    assert!(text(&output.stderr).contains("--ci-only"));
}

/// soldr#4347: `soldr lint gate --dry-run` resolves the ci.yml pin from
/// `ci.toml`, and the compiled-in default when ci.toml has none.
#[test]
fn lint_gate_dry_run_resolves_the_ci_toml_pin_then_the_default() {
    let dir = fixture(false);
    std::fs::write(
        dir.path().join("ci.toml"),
        "schema = 3\nlinter  = \"zackees/ci.yml@0123456789abcdef0123456789abcdef01234567\"\n",
    )
    .unwrap();
    let output = soldr(dir.path(), &["lint", "gate", "--dry-run", "--lane", "x"]);
    let stdout = text(&output.stdout);
    assert_eq!(output.status.code(), Some(0), "{}", text(&output.stderr));
    assert!(
        stdout.contains(
            "uvx --with pyyaml --from git+https://github.com/zackees/ci.yml@0123456789abcdef0123456789abcdef01234567 ci-lint local-gate run --lane x"
        ),
        "{stdout}"
    );

    std::fs::write(dir.path().join("ci.toml"), "schema = 3\n").unwrap();
    let output = soldr(dir.path(), &["lint", "gate", "--dry-run"]);
    let stdout = text(&output.stdout);
    let stderr = text(&output.stderr);
    assert_eq!(output.status.code(), Some(0), "{stderr}");
    assert!(stderr.contains("compiled-in default"), "{stderr}");
    assert!(
        stdout.contains("git+https://github.com/forge-ci/ci.yml@"),
        "{stdout}"
    );
}

#[test]
fn lint_gate_forwards_an_explicit_subcommand_once() {
    let dir = fixture(false);
    for args in [
        &["lint", "gate", "--dry-run", "run", "--no-stamp"][..],
        &["lint", "gate", "--dry-run", "local-gate", "check-push"][..],
    ] {
        let output = soldr(dir.path(), args);
        assert_eq!(output.status.code(), Some(0), "{}", text(&output.stderr));
        let stdout = text(&output.stdout);
        let expected = if args[3] == "run" {
            "ci-lint local-gate run --no-stamp"
        } else {
            "ci-lint local-gate check-push"
        };
        assert!(stdout.trim_end().ends_with(expected), "{stdout}");
        assert_eq!(stdout.matches("local-gate").count(), 1, "{stdout}");
    }
}
