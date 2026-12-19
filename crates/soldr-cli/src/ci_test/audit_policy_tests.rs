//! soldr#4134: ci-test's `cargo-audit` stage follows soldr#3785.

use super::*;

fn paths(values: &[&str]) -> Vec<String> {
    values.iter().map(|value| (*value).to_string()).collect()
}

#[test]
fn manifests_are_recognised_at_any_depth_and_separator() {
    assert!(is_dependency_manifest("Cargo.lock"));
    assert!(is_dependency_manifest("crates/soldr-cli/Cargo.toml"));
    assert!(is_dependency_manifest(r"crates\soldr-cli\Cargo.toml"));
    assert!(!is_dependency_manifest("crates/soldr-cli/src/lib.rs"));
    assert!(!is_dependency_manifest("docs/Cargo.toml.md"));
}

#[test]
fn non_pull_request_events_always_block() {
    for event in ["push", "schedule", "workflow_dispatch"] {
        assert!(finding_blocks(Some(event), Some(&paths(&["README.md"]))));
    }
}

#[test]
fn pull_request_touching_no_manifest_reports_only() {
    let changed = paths(&["crates/soldr-cli/src/lib.rs"]);
    assert!(!finding_blocks(Some("pull_request"), Some(&changed)));
    assert!(!finding_blocks(None, Some(&changed)));
}

#[test]
fn pull_request_owning_a_manifest_blocks() {
    let changed = paths(&["src/lib.rs", "Cargo.lock"]);
    assert!(finding_blocks(Some("pull_request"), Some(&changed)));
}

#[test]
fn an_uncomputable_diff_fails_closed() {
    assert!(finding_blocks(Some("pull_request"), None));
    assert!(finding_blocks(None, None));
}

#[test]
fn failing_audit_that_does_not_block_maps_to_success() {
    assert_eq!(effective_exit_code(AUDIT_STAGE, 1, || false), 0);
    assert_eq!(effective_exit_code(AUDIT_STAGE, 1, || true), 1);
}

#[test]
fn passing_audit_and_other_stages_never_consult_the_policy() {
    let never = || -> bool { panic!("policy consulted") };
    assert_eq!(effective_exit_code(AUDIT_STAGE, 0, never), 0);
    assert_eq!(effective_exit_code("cargo-deny-bans", 3, never), 3);
    assert_eq!(effective_exit_code("cargo-machete", 0, never), 0);
}
