//! Unit tests for `lint_attest_scope` (LINT-09 / soldr#5767).

use super::*;

fn fixture_workspace() -> kernal_api::fs::TemporaryDirectory {
    let dir = kernal_api::fs::TemporaryDirectory::new().unwrap();
    fs::create_dir_all(dir.path().join("crates/soldr-cli/src")).unwrap();
    fs::write(
        dir.path().join("crates/soldr-cli/Cargo.toml"),
        "[package]\nname = \"soldr-cli\"\nversion = \"0.1.0\"\n",
    )
    .unwrap();
    fs::create_dir_all(dir.path().join("crates/soldr-platform/src")).unwrap();
    fs::write(
        dir.path().join("crates/soldr-platform/Cargo.toml"),
        "[package]\nname = \"soldr-platform\"\nversion = \"0.1.0\"\n",
    )
    .unwrap();
    dir
}

/// LINT-09 (soldr#5767): editing non-compiling gate/policy files such as
/// `ci/local_gate.py`, `local-gate.toml`, `ci.toml`, or `deny.toml` must
/// skip the 8 cross-target Dylint passes while still refusing the
/// `rust/all/unchanged` fast path.
#[test]
fn lint_09_gate_and_policy_only_changes_skip_cross_dylint() {
    let dir = fixture_workspace();
    let rules = RustLaneRules::parse(include_str!("../../../local-gate.toml"));
    for policy_file in [
        "ci/local_gate.py",
        "local-gate.toml",
        "ci.toml",
        "deny.toml",
        "ci/push_rust_lint.py",
        "ci/rust_attestation.py",
        "ci-attestations.yml",
    ] {
        assert!(
            is_rust_input(policy_file, rules.as_ref()),
            "{policy_file} must still require the Rust lane (never rust/all/unchanged)"
        );
        let reason =
            cross_dylint_skip_reason(dir.path(), &[policy_file.to_owned()], rules.as_ref());
        assert!(
            reason
                .as_deref()
                .is_some_and(|msg| msg.starts_with("cross dylint: SKIPPED")),
            "policy-only change `{policy_file}` must skip cross-target Dylint, got {reason:?}"
        );
    }

    // Combining a policy file with a non-platform crate edit still skips cross-target Dylint.
    let mixed = cross_dylint_skip_reason(
        dir.path(),
        &[
            "ci/local_gate.py".into(),
            "crates/soldr-cli/src/lib.rs".into(),
        ],
        rules.as_ref(),
    );
    assert!(
        mixed
            .as_deref()
            .is_some_and(|msg| msg.contains("soldr-cli")),
        "mixed policy + non-platform crate must skip cross-target Dylint, got {mixed:?}"
    );

    // Actual Rust-compile inputs still force cross-target Dylint (fail-closed).
    for compile_file in [
        "Cargo.toml",
        "Cargo.lock",
        "rust-toolchain.toml",
        "crates/soldr-platform/src/lib.rs",
        "dylints/soldr_dylints/src/lib.rs",
        "src/soldr/_env.py",
    ] {
        assert_eq!(
            cross_dylint_skip_reason(dir.path(), &[compile_file.to_owned()], rules.as_ref()),
            None,
            "compile input `{compile_file}` must NOT skip cross-target Dylint"
        );
    }
}
