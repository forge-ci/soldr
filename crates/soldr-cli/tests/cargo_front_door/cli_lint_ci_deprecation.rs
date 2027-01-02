//! soldr#4340 / soldr#5885: plain `soldr lint` automatically runs both the
//! built-in CI policy scan and the repository's `ci.toml`-pinned `ci-lint`
//! check, while `soldr lint ci` is retired with a migration error.

use crate::common;
use soldr_cli::core::CommandEnvExt as _;
use std::path::Path;
use std::process::{Command, Output};

/// A workspace whose CI script violates `canonical-cargo-invocation`.
fn fixture(violating: bool) -> kernal_api::fs::TemporaryDirectory {
    let dir = kernal_api::fs::TemporaryDirectory::new().unwrap();
    let root = dir.path();
    let pin = soldr_cli::fetch::known_tools::DYLINT_DRIVER_NIGHTLY;
    std::fs::write(
        root.join("rust-toolchain.toml"),
        format!("[toolchain]\nchannel='{pin}'\n"),
    )
    .unwrap();
    std::fs::create_dir_all(root.join(".git")).unwrap();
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
        .env_remove_key(soldr_cli::core::EnvKey::CargoNetOffline)
        .env_remove_key(soldr_cli::core::EnvKey::SoldrAttestOffline)
        .output()
        .expect("run soldr")
}

fn text(bytes: &[u8]) -> String {
    String::from_utf8_lossy(bytes).into_owned()
}

fn write_fake_uvx(tools: &Path, log: &Path, exit_code: i32, message: &str) {
    std::fs::create_dir_all(tools).expect("create fake tools dir");
    let uvx = common::fake_script_path(tools, "uvx");
    let script = if matches!(
        soldr_platform::host::facts::os(),
        soldr_platform::host::facts::HostOs::Windows
    ) {
        format!(
            "@echo off\r\necho %*>>\"{}\"\r\necho {} 1>&2\r\nexit /b {}\r\n",
            log.display(),
            message,
            exit_code
        )
    } else {
        format!(
            "#!/bin/sh\nprintf '%s\\n' \"$*\" >> '{}'\nprintf '%s\\n' '{}' >&2\nexit {}\n",
            log.display(),
            message,
            exit_code
        )
    };
    common::write_fake_script(&uvx, &script);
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
fn plain_soldr_lint_ci_format_json_matches_ci_only_report() {
    let dir = fixture(true);
    let new = soldr(dir.path(), &["lint", "--ci-format", "json"]);
    let ci_only = soldr(dir.path(), &["lint", "--ci-only", "--ci-format", "json"]);
    assert_eq!(new.status.code(), Some(1));
    assert_eq!(ci_only.status.code(), Some(1));
    let report: serde_json::Value = serde_json::from_slice(&new.stdout).unwrap();
    assert_eq!(report["ok"], serde_json::Value::Bool(false));
    assert_eq!(text(&new.stdout), text(&ci_only.stdout));
}

#[test]
fn retired_lint_ci_fails_loudly_with_migration_hint() {
    for args in [&["lint", "ci"][..], &["lint", "ci", "--format", "json"][..]] {
        let dir = fixture(false);
        let output = soldr(dir.path(), args);
        let stderr = text(&output.stderr);
        assert_ne!(output.status.code(), Some(0), "stderr: {stderr}");
        assert!(stderr.contains("retired"), "stderr: {stderr}");
        assert!(stderr.contains("soldr lint"), "stderr: {stderr}");
        assert!(stderr.contains("--only ci"), "stderr: {stderr}");
    }
}

/// soldr#4347: `soldr lint --ci-only` is the built-in scan alone -- no cargo
/// step and no external network call.
#[test]
fn ci_only_runs_the_scan_alone_with_json_report() {
    for (violating, code) in [(false, 0), (true, 1)] {
        let dir = fixture(violating);
        let output = soldr(dir.path(), &["lint", "--ci-only", "--ci-format", "json"]);
        let stderr = text(&output.stderr);
        assert_eq!(output.status.code(), Some(code), "stderr: {stderr}");
        let report: serde_json::Value = serde_json::from_slice(&output.stdout).unwrap();
        assert_eq!(report["ok"], serde_json::Value::Bool(!violating));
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

/// soldr#5885 (RED -> GREEN): plain `soldr lint` in a repo with `ci.toml`
/// automatically runs the `ci.toml`-pinned `ci-lint` check and fails on a
/// workflow/policy violation without any separate `soldr lint ci` or
/// `soldr lint gate` invocation; `--only ci`, `--skip ci`, and
/// `--ci-only` control stage selection cleanly.
#[test]
fn plain_soldr_lint_automatically_runs_ci_toml_pinned_ci_lint_and_respects_filters() {
    let dir = fixture(false);
    let pin = "forge-ci/ci.yml@0123456789abcdef0123456789abcdef01234567";
    std::fs::write(
        dir.path().join("ci.toml"),
        format!("schema = 3\nlinter = \"{pin}\"\n"),
    )
    .unwrap();
    let tools = dir.path().join("tools");
    let uvx_log = dir.path().join("uvx.log");
    write_fake_uvx(
        &tools,
        &uvx_log,
        1,
        "[GEN-039] VIOLATION .github/workflows/ci.yml",
    );

    // Plain `soldr lint` runs `ci-lint precheck --local --repo .` and fails before compiling.
    let output = Command::new(common::soldr_bin())
        .args(["--no-cache", "lint", "--check"])
        .current_dir(dir.path())
        .env_key(
            soldr_cli::core::EnvKey::SoldrCacheDir,
            dir.path().join(".soldr-cache"),
        )
        .env_key(
            soldr_cli::core::EnvKey::Path,
            common::prepend_to_path(&tools),
        )
        .env_remove_key(soldr_cli::core::EnvKey::Ci)
        .env_remove_key(soldr_cli::core::EnvKey::CargoNetOffline)
        .env_remove_key(soldr_cli::core::EnvKey::SoldrAttestOffline)
        .output()
        .expect("run plain soldr lint");
    let stderr = text(&output.stderr);
    assert_eq!(output.status.code(), Some(1), "stderr: {stderr}");
    assert!(stderr.contains("[GEN-039] VIOLATION"), "stderr: {stderr}");
    assert!(
        !dir.path().join("target").exists(),
        "ci-lint failure must fail fast before compiling"
    );
    let logged = std::fs::read_to_string(&uvx_log).expect("uvx invocation log");
    assert!(
        logged.contains(&format!(
            "--from git+https://github.com/{pin} --with pyyaml ci-lint precheck --local --repo ."
        )),
        "unexpected uvx args: {logged}"
    );

    // `soldr lint --only ci` with passing `ci-lint` and `local-gate.toml` runs `local-gate lint`.
    std::fs::write(dir.path().join("local-gate.toml"), "[gate]\n").unwrap();
    let gate_log = dir.path().join("uvx-gate.log");
    write_fake_uvx(&tools, &gate_log, 0, "local-gate lint: 0 violation(s)");
    let only_ci = Command::new(common::soldr_bin())
        .args(["--no-cache", "lint", "--only", "ci"])
        .current_dir(dir.path())
        .env_key(
            soldr_cli::core::EnvKey::SoldrCacheDir,
            dir.path().join(".soldr-cache"),
        )
        .env_key(
            soldr_cli::core::EnvKey::Path,
            common::prepend_to_path(&tools),
        )
        .env_remove_key(soldr_cli::core::EnvKey::Ci)
        .env_remove_key(soldr_cli::core::EnvKey::CargoNetOffline)
        .env_remove_key(soldr_cli::core::EnvKey::SoldrAttestOffline)
        .output()
        .expect("run soldr lint --only ci");
    assert_eq!(
        only_ci.status.code(),
        Some(0),
        "stderr: {}",
        text(&only_ci.stderr)
    );
    let gate_logged = std::fs::read_to_string(&gate_log).expect("uvx gate log");
    assert!(
        gate_logged.contains(&format!(
            "--from git+https://github.com/{pin} --with pyyaml ci-lint local-gate lint --repo ."
        )),
        "unexpected uvx local-gate args: {gate_logged}"
    );
    assert!(
        !dir.path().join("target").exists(),
        "--only ci must never compile Cargo targets"
    );
}

#[test]
fn ci_only_skips_the_external_linter_even_with_a_pin() {
    let dir = fixture(false);
    let tools = dir.path().join("tools");
    std::fs::write(
        dir.path().join("ci.toml"),
        "linter = 'forge-ci/ci.yml@0123456789abcdef0123456789abcdef01234567'\n",
    )
    .unwrap();
    let skip_log = dir.path().join("uvx-skip.log");
    write_fake_uvx(&tools, &skip_log, 1, "should not run");
    let skipped = Command::new(common::soldr_bin())
        .args(["--no-cache", "lint", "--ci-only"])
        .current_dir(dir.path())
        .env_key(
            soldr_cli::core::EnvKey::SoldrCacheDir,
            dir.path().join(".soldr-cache"),
        )
        .env_key(
            soldr_cli::core::EnvKey::Path,
            common::prepend_to_path(&tools),
        )
        .env_remove_key(soldr_cli::core::EnvKey::Ci)
        .output()
        .expect("run soldr lint --ci-only");
    assert_eq!(
        skipped.status.code(),
        Some(0),
        "stderr: {}",
        text(&skipped.stderr)
    );
    assert!(!skip_log.exists(), "--ci-only must not invoke uvx");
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
    let output = soldr(
        dir.path(),
        &["lint", "gate", "--dry-run", "verify", "--trust"],
    );
    let stdout = text(&output.stdout);
    assert_eq!(output.status.code(), Some(0), "{}", text(&output.stderr));
    assert!(
        stdout.contains(
            "uvx --with pyyaml --from git+https://github.com/zackees/ci.yml@0123456789abcdef0123456789abcdef01234567 ci-lint local-gate verify --trust"
        ),
        "{stdout}"
    );

    std::fs::write(dir.path().join("ci.toml"), "schema = 3\n").unwrap();
    let output = soldr(dir.path(), &["lint", "gate", "--dry-run", "lanes"]);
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
fn lint_gate_rejects_explicit_and_implicit_runs() {
    let dir = fixture(false);
    for args in [
        &["lint", "gate", "--dry-run"][..],
        &["lint", "gate", "--dry-run", "--lane", "x"][..],
        &["lint", "gate", "--dry-run", "run", "--no-stamp"][..],
        &["lint", "gate", "local-gate", "run"][..],
        &["lint", "gate", "lint"][..],
    ] {
        let output = soldr(dir.path(), args);
        assert!(!output.status.success());
        assert!(text(&output.stderr).contains("use `soldr lint`"));
    }
}

#[test]
fn lint_gate_forwards_an_explicit_subcommand_once() {
    let dir = fixture(false);
    for args in [
        &["lint", "gate", "--dry-run", "verify", "--trust"][..],
        &["lint", "gate", "--dry-run", "local-gate", "check-push"][..],
    ] {
        let output = soldr(dir.path(), args);
        assert_eq!(output.status.code(), Some(0), "{}", text(&output.stderr));
        let stdout = text(&output.stdout);
        let expected = if args[3] == "verify" {
            "ci-lint local-gate verify --trust"
        } else {
            "ci-lint local-gate check-push"
        };
        assert!(stdout.trim_end().ends_with(expected), "{stdout}");
        assert_eq!(stdout.matches("local-gate").count(), 1, "{stdout}");
    }
}

#[test]
fn stable_project_fails_before_ci_scan_even_in_a_nested_member() {
    let dir = fixture(false);
    std::fs::write(
        dir.path().join("rust-toolchain.toml"),
        "[toolchain]\nchannel='1.100.1'\n",
    )
    .unwrap();
    let output = soldr(&dir.path().join("crates/a"), &["lint", "--only", "ci"]);
    assert!(!output.status.success());
    let stderr = text(&output.stderr);
    for detail in [
        "Cargo.toml",
        "soldr-toolchain",
        "1.100.1",
        "nightly-2026-11-13",
    ] {
        assert!(stderr.contains(detail), "{stderr}");
    }
}

fn git(root: &Path, args: &[&str]) {
    let output = Command::new("git")
        .args(["-c", "user.name=t", "-c", "user.email=t@example.invalid"])
        .args([
            "-c",
            "commit.gpgsign=false",
            "-c",
            "core.hooksPath=/dev/null",
        ])
        .args(args)
        .current_dir(root)
        .output()
        .expect("run git");
    assert!(
        output.status.success(),
        "git {args:?}: {}",
        text(&output.stderr)
    );
}

/// soldr#5337: with the real pinned `ci-lint`, `soldr lint` fails on a new
/// direct linter call and names the command that replaces it. The repository's
/// default branch is `master`: a base fixed at `origin/main` let every call
/// through there.
#[test]
#[ignore = "network-touching; opt in with SOLDR_TEST_NETWORK=1 and --run-ignored all"]
fn a_new_legacy_linter_call_fails_soldr_lint() {
    if soldr_cli::core::EnvKey::SoldrTestNetwork.get_os().is_none() {
        eprintln!("skipping: SOLDR_TEST_NETWORK not set");
        return;
    }
    let dir = kernal_api::fs::TemporaryDirectory::new().unwrap();
    let root = dir.path();
    // No ci.toml: soldr uses its compiled-in pin.
    std::fs::create_dir_all(root.join(".github/workflows")).unwrap();
    std::fs::create_dir_all(root.join("tools")).unwrap();
    std::fs::write(root.join("tools/old.sh"), "soldr cargo clippy\n").unwrap();
    git(root, &["init", "-q", "-b", "master"]);
    git(root, &["add", "-A"]);
    git(root, &["commit", "-q", "-m", "base"]);
    git(
        root,
        &["remote", "add", "origin", "https://example.invalid/r.git"],
    );
    git(root, &["update-ref", "refs/remotes/origin/master", "HEAD"]);

    let lint = || {
        let output = soldr(root, &["lint", "--check", "--only", "ci-lint"]);
        let all = text(&output.stdout) + &text(&output.stderr);
        (output.status.code(), all)
    };
    let (code, report) = lint();
    assert_eq!(code, Some(0), "an existing call only warns: {report}");
    assert!(report.contains("tools/old.sh"), "{report}");

    for (call, replacement) in [
        (
            "soldr cargo clippy",
            "soldr lint rust --check --only clippy",
        ),
        (
            "soldr dylint --with-clippy=lib,bins",
            "soldr lint rust --check --only clippy --only dylint",
        ),
        (
            "cargo fmt --all --check",
            "soldr lint rust --check --only fmt",
        ),
    ] {
        std::fs::write(root.join("tools/new.sh"), format!("{call}\n")).unwrap();
        let (code, report) = lint();
        assert_eq!(code, Some(1), "{call}: {report}");
        assert!(report.contains("GEN-039"), "{call}: {report}");
        assert!(report.contains("tools/new.sh:1"), "{call}: {report}");
        assert!(report.contains(replacement), "{call}: {report}");
    }

    std::fs::write(
        root.join("tools/new.sh"),
        "soldr cargo clippy  # ci-lint: allow GEN-039 measures the command\n",
    )
    .unwrap();
    let (code, report) = lint();
    assert_eq!(code, Some(0), "{report}");
}
