//! Enforce the async typed command boundary across Rust external tool crates
//! (`soldr#5548`, `soldr#5661`, `forge-ci/ci.yml#737`).
//!
//! Covered roots:
//! - `crates/soldr-core/src/core/tools/`
//! - `crates/soldr-cache/src/cache_lib/tools/`
//! - `crates/soldr-fetch/src/fetch/tools/`
//! - `crates/soldr-cli-build/src/tools/`
//! - `crates/soldr-platform/src/platform/ops/` (client modules: `mod.rs`,
//!   `container.rs`, `host.rs`, `process.rs`, `shell.rs`)
//!
//! 1. Production code under every covered root (outside test-only
//!    `fs_fixture.rs` / `#[cfg(test)]`) must never invoke
//!    synchronous process waits (`wait::output_for`, `wait::status_for`,
//!    `wait::wait_for`, `wait::block_on_for`), non-cancellable thread shims
//!    (`spawn_blocking(`), blocking sleeps (`std::thread::sleep`), or build
//!    nested Tokio runtimes (`Runtime::new`, `Builder::new_current_thread`,
//!    `Builder::new_multi_thread`).
//! 2. Pure manifests (`manifest.rs`, `*_manifest.rs`) must never perform blocking
//!    filesystem canonicalization (`canonicalize(`) — defer it to the async
//!    execution layer.
//! 3. Migrated async tool clients must expose zero synchronous public command
//!    methods (every operation method is `pub async fn`).
//! 4. Zero `#[allow(` suppressions inside covered tool roots.

use std::path::{Path, PathBuf};

use crate::common;

/// Tool crate roots where every production source file must satisfy the async
/// boundary without `wait::output_for`, `wait::status_for`, or `spawn_blocking`.
const ASYNC_TOOL_ROOTS: &[&str] = &[
    "crates/soldr-core/src/core/tools",
    "crates/soldr-cache/src/cache_lib/tools",
    "crates/soldr-fetch/src/fetch/tools",
    "crates/soldr-cli-build/src/tools",
];

/// Platform typed-ops client modules (kept separate from `ops/exec.rs`, which
/// sits below `soldr-core` and adapts the synchronous stub `CommandRunner` trait).
const PLATFORM_OPS_CLIENT_MODULES: &[&str] = &[
    "crates/soldr-platform/src/platform/ops/mod.rs",
    "crates/soldr-platform/src/platform/ops/container.rs",
    "crates/soldr-platform/src/platform/ops/host.rs",
    "crates/soldr-platform/src/platform/ops/process.rs",
    "crates/soldr-platform/src/platform/ops/shell.rs",
    "crates/soldr-platform/src/platform/ops/systemd.rs",
];

/// Migrated async tool client modules whose public command methods must all be
/// `pub async fn`.
const ASYNC_CLIENT_MODULES: &[&str] = &[
    "crates/soldr-core/src/core/tools/gdb/mod.rs",
    "crates/soldr-core/src/core/tools/git/batch.rs",
    "crates/soldr-core/src/core/tools/git/fixture.rs",
    "crates/soldr-core/src/core/tools/git/repository.rs",
    "crates/soldr-core/src/core/tools/git/checkout.rs",
    "crates/soldr-core/src/core/tools/cargo_stream/mod.rs",
    "crates/soldr-core/src/core/tools/rustfmt/mod.rs",
    "crates/soldr-core/src/core/tools/perf/mod.rs",
    "crates/soldr-core/src/core/tools/soldr_ui/mod.rs",
    "crates/soldr-cache/src/cache_lib/tools/archive/mod.rs",
    "crates/soldr-cache/src/cache_lib/tools/btrfs/mod.rs",
    "crates/soldr-cache/src/cache_lib/tools/erofs/mod.rs",
    "crates/soldr-cache/src/cache_lib/tools/native/mod.rs",
    "crates/soldr-fetch/src/fetch/tools/aria2/mod.rs",
    "crates/soldr-fetch/src/fetch/tools/binary_probe/mod.rs",
    "crates/soldr-fetch/src/fetch/tools/curl/mod.rs",
    "crates/soldr-fetch/src/fetch/tools/rustup_init/mod.rs",
    "crates/soldr-fetch/src/fetch/tools/uv_env/mod.rs",
    "crates/soldr-fetch/src/fetch/tools/xcrun/mod.rs",
    "crates/soldr-cli-build/src/tools/prooft/mod.rs",
    "crates/soldr-cli-build/src/tools/python/mod.rs",
    "crates/soldr-cli-build/src/tools/release/mod.rs",
    "crates/soldr-cli-build/src/tools/soldr/mod.rs",
    "crates/soldr-cli-build/src/tools/uv/mod.rs",
];

/// Pure non-command constructors, builders, planners, decoders, and value
/// accessors permitted as synchronous `pub fn` inside migrated async client modules.
const PURE_SYNC_CLIENT_METHODS: &[&str] = &[
    "new",
    "with_options",
    "with_deadline",
    "with_cancellation",
    "with_output_limits",
    "with_runner",
    "for_snapshot",
    "for_attestation",
    "binary",
    "redacted_summary",
    "default_interpreter_candidates",
    "as_str",
    "parse",
    "parse_soldr_version",
    "parse_python_version",
    "parse_uv_version",
    "decode_verify_json",
    "decode_inspect_json",
    "decode_emit_json",
];

const FORBIDDEN_SYNC_CALLS: &[(&str, &str)] = &[
    (
        "wait::output_for(",
        "synchronous wait::output_for is forbidden in tool crates; use async_transport::execute_command_async",
    ),
    (
        "wait::status_for(",
        "synchronous wait::status_for is forbidden in tool crates; use async_transport::execute_status_async",
    ),
    (
        "wait::wait_for(",
        "synchronous wait::wait_for is forbidden in tool crates; use async child.wait()",
    ),
    (
        "wait::block_on_for(",
        "blocking block_on_for is forbidden inside tool library code",
    ),
    (
        "wait::block_on_handle_for(",
        "blocking block_on_handle_for is forbidden inside tool library code",
    ),
    (
        "spawn_blocking(",
        "non-cancellable spawn_blocking command shim is forbidden in tool crates; use async_transport",
    ),
    (
        "std::thread::sleep(",
        "blocking std::thread::sleep is forbidden in tool crates; use tokio::time",
    ),
    (
        "Runtime::new(",
        "nested Tokio Runtime::new is forbidden inside tool library code",
    ),
    (
        "Builder::new_current_thread(",
        "nested Tokio runtime construction is forbidden inside tool library code",
    ),
    (
        "Builder::new_multi_thread(",
        "nested Tokio runtime construction is forbidden inside tool library code",
    ),
];

fn is_pure_sync_client_method(fn_name: &str) -> bool {
    PURE_SYNC_CLIENT_METHODS.contains(&fn_name) || fn_name.starts_with("plan_")
}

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
                "{rel_path}:{lineno}: bare `#[allow(...)]` suppression is forbidden in tool crates (soldr#5548, soldr#5661)"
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
        if fn_name.is_empty() || is_pure_sync_client_method(&fn_name) {
            continue;
        }
        violations.push(format!(
            "{rel_path}:{lineno}: synchronous public method `pub fn {fn_name}` in migrated async \
             tool client; expose `pub async fn {fn_name}` instead (soldr#5548, soldr#5661)"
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
    let root = common::workspace_root();
    let mut files = Vec::new();
    for rel_root in ASYNC_TOOL_ROOTS {
        let dir = root.join(rel_root);
        assert!(
            dir.is_dir(),
            "expected async tool crate root to exist: {rel_root}"
        );
        collect_rs_files(&dir, &mut files);
    }
    for rel_file in PLATFORM_OPS_CLIENT_MODULES {
        let path = root.join(rel_file);
        assert!(
            path.is_file(),
            "expected platform ops client module to exist: {rel_file}"
        );
        files.push(path);
    }
    files.sort();
    files.dedup();

    let mut violations = Vec::new();
    for path in files {
        let rel = path
            .strip_prefix(&root)
            .unwrap_or(&path)
            .to_string_lossy()
            .replace('\\', "/");
        if rel.ends_with("_tests.rs") || rel.ends_with("/fs_fixture.rs") {
            continue;
        }
        let text = std::fs::read_to_string(&path).expect("read tools source");
        violations.extend(audit_production_tools_source(&rel, &text));

        if ASYNC_CLIENT_MODULES.contains(&rel.as_str()) {
            violations.extend(audit_async_client_public_methods(&rel, &text));
        }
    }

    assert!(
        violations.is_empty(),
        "Async tool boundary guard failed (soldr#5548, soldr#5661):\n  - {}",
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
                let _ = tokio::task::spawn_blocking(move || ());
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
        .any(|v| v.contains("spawn_blocking(")));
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
            pub fn plan_command(&self) -> Command { todo!() }
            pub async fn worktree_state(&self) -> Result<WorktreeState, GitError> {
                todo!()
            }
        }
    "#;
    assert!(audit_async_client_public_methods("tools/git/repository.rs", good_client).is_empty());
    assert!(audit_production_tools_source("tools/git/repository.rs", good_client).is_empty());
}

#[test]
fn red_to_green_rejects_leaked_cat_file_batch_and_sync_fixture() {
    let leaked_batch = r#"
        impl Git<'_> {
            pub fn cat_file_batch_command(&self) -> std::process::Command { todo!() }
        }
    "#;
    assert!(
        audit_async_client_public_methods(
            "crates/soldr-core/src/core/tools/git/repository.rs",
            leaked_batch
        )
        .iter()
        .any(|v| v.contains("pub fn cat_file_batch_command")),
        "expected leaked cat_file_batch_command to be rejected"
    );

    let sync_fixture = r#"
        impl Fixture<'_> {
            fn run(&self) {
                let _ = crate::platform::wait::output_for(&mut command, crate::platform::wait::PROBE);
            }
            pub fn init(&self) {}
        }
    "#;
    assert!(
        audit_production_tools_source(
            "crates/soldr-core/src/core/tools/git/fixture.rs",
            sync_fixture
        )
        .iter()
        .any(|v| v.contains("wait::output_for(")),
        "expected sync wait::output_for in git/fixture.rs to be rejected"
    );
    assert!(
        audit_async_client_public_methods(
            "crates/soldr-core/src/core/tools/git/fixture.rs",
            sync_fixture
        )
        .iter()
        .any(|v| v.contains("pub fn init")),
        "expected sync pub fn init in git/fixture.rs to be rejected"
    );

    let async_fixture = r#"
        impl Fixture<'_> {
            pub async fn init(&self) {
                let _ = execute_async(&manifest, req, &policy).await;
            }
        }
    "#;
    assert!(audit_production_tools_source(
        "crates/soldr-core/src/core/tools/git/fixture.rs",
        async_fixture
    )
    .is_empty());
    assert!(audit_async_client_public_methods(
        "crates/soldr-core/src/core/tools/git/fixture.rs",
        async_fixture
    )
    .is_empty());
}
