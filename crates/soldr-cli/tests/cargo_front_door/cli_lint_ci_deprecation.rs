//! soldr#4340: plain `soldr lint` runs the CI policy scan (the attestation
//! entry point), and the deprecated `soldr lint ci` warns once on stderr and
//! forwards to the same scan with an unchanged report and exit code.

use crate::common;
use std::path::Path;
use std::process::{Command, Output};

/// A workspace whose CI script violates `canonical-cargo-invocation`.
fn fixture(violating: bool) -> tempfile::TempDir {
    let dir = tempfile::tempdir().unwrap();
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
    std::fs::create_dir(root.join("ci")).unwrap();
    if violating {
        std::fs::write(root.join("ci/test.py"), "run(\"soldr cargo test -p a\")\n").unwrap();
    }
    dir
}

fn soldr(root: &Path, args: &[&str]) -> Output {
    Command::new(common::soldr_bin())
        .args(args)
        .current_dir(root)
        .env("SOLDR_CACHE_DIR", root.join(".soldr-cache"))
        .env_remove("CI")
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
