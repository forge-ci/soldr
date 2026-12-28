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

/// soldr#5201: `.github/scripts/test_audit_policy.py` runs the same table.
#[test]
fn shared_policy_cases() {
    #[derive(serde::Deserialize)]
    struct Case {
        event: Option<String>,
        changed: Option<Vec<String>>,
        blocks: bool,
    }
    #[derive(serde::Deserialize)]
    struct Table {
        cases: Vec<Case>,
    }
    let text = include_str!("../../../../ci/audit-policy-cases.json");
    let table: Table = serde_json::from_str(text).expect("parse shared cases");
    assert!(!table.cases.is_empty());
    for case in table.cases {
        assert_eq!(
            finding_blocks(case.event.as_deref(), case.changed.as_deref()),
            case.blocks,
            "event={:?} changed={:?}",
            case.event,
            case.changed
        );
    }
}

use crate::git_fixture::{Fixture, History};

/// soldr#5201: the merge base needs history. A depth-1 clone fails closed; a
/// full-history clone of the same head sees the paths, and a moved manifest
/// counts as a dependency change.
#[kernal_api::rt::tokio::test(crate = "kernal_api::rt::tokio")]
async fn changed_paths_needs_history_and_sees_moved_manifests() {
    let temp = kernal_api::fs::TemporaryDirectory::new().expect("tempdir");
    let origin = temp.path().join("origin");
    std::fs::create_dir_all(origin.join("a")).expect("mkdir");
    let git = Fixture(&origin);
    git.init().await;
    std::fs::write(origin.join("a/Cargo.toml"), "[package]\nname = \"a\"\n").expect("write");
    git.commit("base").await;
    git.branch("pr").await;
    git.move_file("a/Cargo.toml", "a/old-manifest.txt").await;
    git.commit("move").await;
    git.switch("main").await;
    git.empty_commit("main moved on").await;
    let shallow = temp.path().join("shallow");
    git.clone_branch("pr", &shallow, History::Shallow).await;
    assert_eq!(changed_paths_async(&shallow, "origin/main").await, None);

    let full = temp.path().join("full");
    git.clone_branch("pr", &full, History::Full).await;
    let changed = changed_paths_async(&full, "origin/main")
        .await
        .expect("history is present");
    assert_eq!(changed, ["a/Cargo.toml", "a/old-manifest.txt"]);
    assert!(finding_blocks(Some("pull_request"), Some(&changed)));
}
