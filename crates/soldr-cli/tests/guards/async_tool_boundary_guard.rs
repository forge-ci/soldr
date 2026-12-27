//! Enforce the async typed command boundary inside `crates/soldr-core/src/core/tools/`
//! (`soldr#5548`, `forge-ci/ci.yml#737`).
//!
//! 1. Production code under `crates/soldr-core/src/core/tools/` (outside test-only
//!    `fixture.rs` / `#[cfg(test)]`) must never invoke synchronous process waits
//!    (`wait::output_for`, `wait::status_for`, `wait::wait_for`, `wait::block_on_for`),
//!    blocking sleeps (`std::thread::sleep`), or build nested Tokio runtimes
//!    (`Runtime::new`, `Builder::new_current_thread`, `Builder::new_multi_thread`).
//! 2. Pure manifests (`manifest.rs`, `*_manifest.rs`) must never perform blocking
//!    filesystem canonicalization (`canonicalize(`) — defer it to the async
//!    execution layer.
//! 3. Migrated async tool clients (`git/repository.rs`, `cargo_stream/mod.rs`) must
//!    expose zero synchronous public command methods (every operation method is
//!    `pub async fn`).
//! 4. Zero `#[allow(` suppressions inside `crates/soldr-core/src/core/tools/`.

use std::path::{Path, PathBuf};

use crate::common;

/// Pure non-command constructors, builders, and value accessors permitted as
/// synchronous `pub fn` inside migrated async client modules.
const PURE_SYNC_CLIENT_METHODS: &[&str] = &[
    "new",
    "with_options",
    "with_deadline",
    "with_cancellation",
    "with_output_limits",
    "for_snapshot",
    "for_attestation",
    "cat_file_batch_command",
    "as_str",
    "parse",
];

const FORBIDDEN_SYNC_CALLS: &[(&str, &str)] = &[
    (
        "wait::output_for(",
        "synchronous wait::output_for is forbidden under core/tools; use execute_async",
    ),
    (
        "wait::status_for(",
        "synchronous wait::status_for is forbidden under core/tools; use execute_async",
    ),
    (
        "wait::wait_for(",
        "synchronous wait::wait_for is forbidden under core/tools; use async child.wait()",
    ),
    (
        "wait::block_on_for(",
        "blocking block_on_for is forbidden inside core/tools library code",
    ),
    (
        "wait::block_on_handle_for(",
        "blocking block_on_handle_for is forbidden inside core/tools library code",
    ),
    (
        "std::thread::sleep(",
        "blocking std::thread::sleep is forbidden under core/tools; use tokio::time",
    ),
    (
        "Runtime::new(",
        "nested Tokio Runtime::new is forbidden inside core/tools library code",
    ),
    (
        "Builder::new_current_thread(",
        "nested Tokio runtime construction is forbidden inside core/tools library code",
    ),
    (
        "Builder::new_multi_thread(",
        "nested Tokio runtime construction is forbidden inside core/tools library code",
    ),
];

fn audit_production_tools_source(rel_path: &str, raw_source: &str) -> Vec<String> {
    let scoped = crate::cfg_test_strip::strip_cfg_test_items(raw_source);
    let mut violations = Vec::new();
    let is_manifest = rel_path.ends_with("/manifest.rs") || rel_path.ends_with("_manifest.rs");

    for (idx, raw_line) in scoped.lines().enumerate() {
        let lineno = idx + 1;
        let code = raw_line.split("//").next().unwrap_or("");
        for (needle, reason) in FORBIDDEN_SYNC_CALLS {
            if code.contains(needle) {
                violations.push(format!("{rel_path}:{lineno}: {reason} (`{needle}`)"));
            }
        }
        if code.contains("#[allow(") {
            violations.push(format!(
                "{rel_path}:{lineno}: bare `#[allow(...)]` suppression is forbidden in core/tools (soldr#5548)"
            ));
        }
        if is_manifest && code.contains("canonicalize(") {
            violations.push(format!(
                "{rel_path}:{lineno}: blocking `canonicalize(` is forbidden inside pure manifest; defer via `deferred_trust_root()` (soldr#5548)"
            ));
        }
    }
    violations
}

fn audit_async_client_public_methods(rel_path: &str, raw_source: &str) -> Vec<String> {
    let scoped = crate::cfg_test_strip::strip_cfg_test_items(raw_source);
    let mut violations = Vec::new();
    for (idx, raw_line) in scoped.lines().enumerate() {
        let lineno = idx + 1;
        let code = raw_line.split("//").next().unwrap_or("").trim();
        let Some(after_pub_fn) = code.strip_prefix("pub fn ") else {
            continue;
        };
        let fn_name: String = after_pub_fn
            .chars()
            .take_while(|c| c.is_ascii_alphanumeric() || *c == '_')
            .collect();
        if fn_name.is_empty() || PURE_SYNC_CLIENT_METHODS.contains(&fn_name.as_str()) {
            continue;
        }
        violations.push(format!(
            "{rel_path}:{lineno}: synchronous public method `pub fn {fn_name}` in migrated async \
             tool client; expose `pub async fn {fn_name}` instead (soldr#5548)"
        ));
    }
    violations
}

fn collect_rs_files(dir: &Path, out: &mut Vec<PathBuf>) {
    let Ok(entries) = std::fs::read_dir(dir) else {
        return;
    };
    for entry in entries.flatten() {
        let path = entry.path();
        if path.is_dir() {
            collect_rs_files(&path, out);
        } else if path.extension().is_some_and(|ext| ext == "rs") {
            out.push(path);
        }
    }
}

#[test]
fn core_tools_enforces_async_boundary_and_pure_manifests() {
    let tools_root = common::workspace_root().join("crates/soldr-core/src/core/tools");
    if !tools_root.is_dir() {
        return;
    }

    let mut files = Vec::new();
    collect_rs_files(&tools_root, &mut files);
    files.sort();

    let mut violations = Vec::new();
    for path in files {
        let rel = path
            .strip_prefix(common::workspace_root())
            .unwrap_or(&path)
            .to_string_lossy()
            .replace('\\', "/");
        if rel.ends_with("_tests.rs") || rel.ends_with("/fixture.rs") {
            continue;
        }
        let text = std::fs::read_to_string(&path).expect("read tools source");
        violations.extend(audit_production_tools_source(&rel, &text));

        if rel == "crates/soldr-core/src/core/tools/git/repository.rs"
            || rel == "crates/soldr-core/src/core/tools/git/checkout.rs"
            || rel == "crates/soldr-core/src/core/tools/cargo_stream/mod.rs"
        {
            violations.extend(audit_async_client_public_methods(&rel, &text));
        }
    }

    assert!(
        violations.is_empty(),
        "Async tool boundary guard failed (soldr#5548):\n  - {}",
        violations.join("\n  - ")
    );
}

#[test]
fn red_to_green_rejects_sync_public_methods_blocking_waits_and_manifest_canonicalize() {
    let bad_client = r#"
        impl Git<'_> {
            pub fn new(root: &Path) -> Self { todo!() }
            pub fn worktree_state(&self) -> Result<WorktreeState, GitError> {
                let _ = wait::output_for(&mut cmd, PROBE);
                std::thread::sleep(Duration::from_millis(1));
                let _rt = Runtime::new();
                todo!()
            }
        }
    "#;
    let client_violations =
        audit_async_client_public_methods("tools/git/repository.rs", bad_client);
    assert!(
        client_violations
            .iter()
            .any(|v| v.contains("pub fn worktree_state")),
        "expected sync public method violation, got {client_violations:?}"
    );
    let sync_violations = audit_production_tools_source("tools/git/repository.rs", bad_client);
    assert!(sync_violations
        .iter()
        .any(|v| v.contains("wait::output_for(")));
    assert!(sync_violations
        .iter()
        .any(|v| v.contains("std::thread::sleep(")));
    assert!(sync_violations.iter().any(|v| v.contains("Runtime::new(")));

    let bad_manifest = r#"
        pub(super) fn configured(root: &Path) {
            let _ = root.canonicalize();
        }
    "#;
    let manifest_violations = audit_production_tools_source("tools/git/manifest.rs", bad_manifest);
    assert!(
        manifest_violations
            .iter()
            .any(|v| v.contains("canonicalize(")),
        "expected manifest canonicalize violation, got {manifest_violations:?}"
    );

    let good_client = r#"
        impl Git<'_> {
            pub fn new(root: &Path) -> Self { todo!() }
            pub async fn worktree_state(&self) -> Result<WorktreeState, GitError> {
                todo!()
            }
        }
    "#;
    assert!(audit_async_client_public_methods("tools/git/repository.rs", good_client).is_empty());
    assert!(audit_production_tools_source("tools/git/repository.rs", good_client).is_empty());
}
