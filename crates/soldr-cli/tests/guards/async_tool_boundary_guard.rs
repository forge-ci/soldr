//! Enforce the async typed command boundary across Rust external tool crates
//! (`soldr#5548`, `soldr#5661`, `soldr#5718`, `forge-ci/ci.yml#737`).
//!
//! Covered roots (all 5 shipped Rust tool roots, auto-discovered):
//! - `crates/soldr-core/src/core/tools/`
//! - `crates/soldr-cache/src/cache_lib/tools/`
//! - `crates/soldr-fetch/src/fetch/tools/`
//! - `crates/soldr-cli-build/src/tools/`
//! - `crates/soldr-platform/src/platform/ops/` (client modules: `container.rs`,
//!   `host.rs`, `process.rs`, `shell.rs`, `systemd.rs`, and any future ops
//!   client module)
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
//! 3. Every auto-discovered non-manifest tool client module across all 5 roots
//!    must expose zero synchronous public command methods (every operation
//!    method is `pub async fn`).
//! 4. Public tool client methods returning `std::process::Command` /
//!    `ManagedCommand` (`render_*`, `daemon_start_command`, `plan_* -> Command`)
//!    are locked by an exact zero-slack bidirectional ratchet while sibling
//!    `soldr#5729` drains them to `0`.
//! 5. Zero `#[allow(` suppressions inside covered tool roots.

use std::collections::BTreeMap;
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

/// Platform typed-ops root (auto-discovers client modules while skipping
/// `ops/exec.rs`, which sits below `soldr-core` and adapts the synchronous
/// stub `CommandRunner` trait, and `ops/mod.rs` / `*_parsers.rs`).
const PLATFORM_OPS_ROOT: &str = "crates/soldr-platform/src/platform/ops";

/// Previously omitted `soldr-core` tool client modules that auto-discovery MUST
/// always cover (`soldr#5718`).
const REQUIRED_DISCOVERED_CORE_CLIENTS: &[&str] = &[
    "crates/soldr-core/src/core/tools/cargo/mod.rs",
    "crates/soldr-core/src/core/tools/dylint/mod.rs",
    "crates/soldr-core/src/core/tools/passthrough/mod.rs",
    "crates/soldr-core/src/core/tools/rustc/mod.rs",
    "crates/soldr-core/src/core/tools/rustup/mod.rs",
    "crates/soldr-core/src/core/tools/tailscale/mod.rs",
];

/// Exact zero-slack bidirectional ratchet for pre-existing public tool client
/// methods returning `std::process::Command` / `ManagedCommand` (`soldr#5718`;
/// drained to `0` by sibling `soldr#5729`).
///
/// Keyed by `(rel_path, fn_name, exact_occurrence_count)`.
/// - Adding a new `Command`-returning public client method fails immediately.
/// - Removing or sealing an existing method without lowering/removing its entry
///   fails immediately so slack can never accumulate.
const LEAKED_COMMAND_BUILDER_BASELINE: &[(&str, &str, usize)] = &[
    (
        "crates/soldr-cli-build/src/tools/prooft/mod.rs",
        "plan_emit",
        1,
    ),
    (
        "crates/soldr-cli-build/src/tools/prooft/mod.rs",
        "plan_probe",
        1,
    ),
    (
        "crates/soldr-cli-build/src/tools/python/mod.rs",
        "plan_command",
        1,
    ),
    (
        "crates/soldr-cli-build/src/tools/release/mod.rs",
        "plan_command",
        3,
    ),
    (
        "crates/soldr-cli-build/src/tools/soldr/mod.rs",
        "plan_command",
        1,
    ),
    (
        "crates/soldr-cli-build/src/tools/uv/mod.rs",
        "plan_command",
        1,
    ),
    (
        "crates/soldr-core/src/core/tools/gdb/mod.rs",
        "plan_batch_backtrace_all",
        1,
    ),
    (
        "crates/soldr-core/src/core/tools/passthrough/mod.rs",
        "render_command",
        1,
    ),
    (
        "crates/soldr-core/src/core/tools/passthrough/mod.rs",
        "render_empty",
        1,
    ),
    (
        "crates/soldr-core/src/core/tools/passthrough/mod.rs",
        "render_os_strings",
        1,
    ),
    (
        "crates/soldr-core/src/core/tools/passthrough/mod.rs",
        "render_prefixed_strings",
        1,
    ),
    (
        "crates/soldr-core/src/core/tools/passthrough/mod.rs",
        "render_request",
        1,
    ),
    (
        "crates/soldr-core/src/core/tools/passthrough/mod.rs",
        "render_str_slices",
        1,
    ),
    (
        "crates/soldr-core/src/core/tools/passthrough/mod.rs",
        "render_strings",
        1,
    ),
    (
        "crates/soldr-core/src/core/tools/perf/mod.rs",
        "plan_record_pid",
        1,
    ),
    (
        "crates/soldr-core/src/core/tools/perf/mod.rs",
        "plan_script_input",
        1,
    ),
    (
        "crates/soldr-core/src/core/tools/rustfmt/mod.rs",
        "plan_command",
        1,
    ),
    (
        "crates/soldr-core/src/core/tools/soldr_ui/mod.rs",
        "plan_request",
        1,
    ),
    (
        "crates/soldr-core/src/core/tools/tailscale/mod.rs",
        "daemon_start_command",
        1,
    ),
];

/// Pure non-command constructors, builders, value accessors, and string/path
/// helpers permitted as synchronous `pub fn` inside auto-discovered async tool
/// client modules. Never permits `Command`-returning builders (`soldr#5718`).
const PURE_SYNC_CLIENT_METHODS: &[&str] = &[
    // Constructors & option builders
    "new",
    "ambient",
    "release",
    "from_os_str",
    "from_path",
    "from_program",
    "from_cargo_args",
    "no_deps_from_cargo_args",
    "for_snapshot",
    "for_attestation",
    "with_options",
    "with_deadline",
    "with_cancellation",
    "with_output_limits",
    "with_runner",
    "with_login_mode",
    "with_program_override",
    "with_positional_args",
    "with_current_dir",
    "with_env_policy",
    "with_stream_policy",
    // Pure value accessors, predicates, and formatting/quoting helpers
    "as_str",
    "as_path",
    "binary",
    "kind",
    "program",
    "path",
    "safe_path",
    "uuid",
    "cores",
    "attributes",
    "script",
    "is_nightly",
    "is_subvolume",
    "is_ambient_temp_or_fs_root",
    "matches_channel",
    "release_and_commit",
    "release_and_host",
    "to_dotted",
    "default_interpreter_candidates",
    "redacted_summary",
    "redacted_login_argv",
    "rendered_args",
    "mutation_rendered_args",
    "prepend_paths",
    "value",
    "normalize_origin_url",
    "find_git_worktree_root",
    "posix_shell_quote",
    "powershell_single_quote",
    "powershell_arg_array_literal",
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

#[derive(Debug, Clone, PartialEq, Eq)]
struct PublicFnSig {
    line: usize,
    is_async: bool,
    name: String,
    return_type: String,
}

#[derive(Debug, Default, PartialEq, Eq)]
struct RatchetOutcome {
    exceeded: Vec<String>,
    stale: Vec<String>,
}

fn contains_standalone_ident(text: &str, ident: &str) -> bool {
    let mut rest = text;
    while let Some(pos) = rest.find(ident) {
        let abs = text.len() - rest.len() + pos;
        let before = text[..abs].chars().next_back();
        let after = text[abs + ident.len()..].chars().next();
        let left_ok = !before.is_some_and(|c| c.is_ascii_alphanumeric() || c == '_');
        let right_ok = !after.is_some_and(|c| c.is_ascii_alphanumeric() || c == '_');
        if left_ok && right_ok {
            return true;
        }
        rest = &rest[pos + ident.len()..];
    }
    false
}

fn return_type_leaks_command(return_type: &str) -> bool {
    contains_standalone_ident(return_type, "Command")
        || contains_standalone_ident(return_type, "ManagedCommand")
}

fn is_pure_data_plan_return(return_type: &str) -> bool {
    !return_type_leaks_command(return_type)
        && (contains_standalone_ident(return_type, "InvocationPlan")
            || contains_standalone_ident(return_type, "RenderedArgv"))
}

fn is_pure_sync_client_method(fn_name: &str, return_type: &str) -> bool {
    if return_type_leaks_command(return_type) {
        return false;
    }
    if PURE_SYNC_CLIENT_METHODS.contains(&fn_name) {
        return true;
    }
    if fn_name == "parse" || fn_name.starts_with("parse_") || fn_name.starts_with("decode_") {
        return true;
    }
    fn_name.starts_with("plan_") && is_pure_data_plan_return(return_type)
}

fn is_manifest_file(rel_path: &str) -> bool {
    let base = rel_path.rsplit('/').next().unwrap_or(rel_path);
    base == "manifest.rs"
        || base.ends_with("_manifest.rs")
        || base == "manifest_tests.rs"
        || base.ends_with("_manifest_tests.rs")
        || base == "manifest_conformance_tests.rs"
        || base.ends_with("_manifest_conformance_tests.rs")
}

/// Auto-discover whether `rel_path` is a non-manifest tool client module under
/// any of the 5 shipped Rust tool roots (`soldr#5718`).
fn is_tool_client_module(rel_path: &str) -> bool {
    let base = rel_path.rsplit('/').next().unwrap_or(rel_path);
    if is_manifest_file(rel_path)
        || base.ends_with("_tests.rs")
        || base == "tests.rs"
        || base == "fs_fixture.rs"
    {
        return false;
    }
    for root in ASYNC_TOOL_ROOTS {
        let prefix = format!("{root}/");
        if let Some(tail) = rel_path.strip_prefix(&prefix) {
            // Only modules inside a `<tool>/` subdirectory are tool clients;
            // root `mod.rs` and `async_transport*.rs` own shared transport primitives.
            return tail.contains('/');
        }
    }
    let ops_prefix = format!("{PLATFORM_OPS_ROOT}/");
    if let Some(tail) = rel_path.strip_prefix(&ops_prefix) {
        return tail != "mod.rs" && tail != "exec.rs" && !base.ends_with("_parsers.rs");
    }
    false
}

fn extract_public_fn_signatures(raw_source: &str) -> Vec<PublicFnSig> {
    let scoped = crate::cfg_test_strip::strip_cfg_test_items(raw_source);
    let lines: Vec<&str> = scoped.lines().collect();
    let mut out = Vec::new();
    for (idx, raw_line) in lines.iter().enumerate() {
        let code = raw_line.split("//").next().unwrap_or("").trim();
        let (is_async, after_fn) = if let Some(rest) = code.strip_prefix("pub async fn ") {
            (true, rest)
        } else if let Some(rest) = code.strip_prefix("pub fn ") {
            (false, rest)
        } else {
            continue;
        };
        let fn_name: String = after_fn
            .chars()
            .take_while(|c| c.is_ascii_alphanumeric() || *c == '_')
            .collect();
        if fn_name.is_empty() {
            continue;
        }
        let mut sig_parts = Vec::new();
        for candidate in &lines[idx..(idx + 16).min(lines.len())] {
            let trimmed = candidate.split("//").next().unwrap_or("").trim();
            sig_parts.push(trimmed);
            if trimmed.contains('{') || trimmed.contains(';') {
                break;
            }
        }
        let joined = sig_parts.join(" ");
        let header = joined
            .split(['{', ';'])
            .next()
            .unwrap_or(&joined)
            .split(" where ")
            .next()
            .unwrap_or(&joined);
        let return_type = header
            .split_once("->")
            .map(|(_, ret)| ret.trim().to_owned())
            .unwrap_or_default();
        out.push(PublicFnSig {
            line: idx + 1,
            is_async,
            name: fn_name,
            return_type,
        });
    }
    out
}

fn audit_production_tools_source(rel_path: &str, raw_source: &str) -> Vec<String> {
    let scoped = crate::cfg_test_strip::strip_cfg_test_items(raw_source);
    let mut violations = Vec::new();
    if matches!(
        rel_path,
        "crates/soldr-core/src/core/tools/cargo/mod.rs"
            | "crates/soldr-core/src/core/tools/dylint/mod.rs"
            | "crates/soldr-core/src/core/tools/rustc/mod.rs"
            | "crates/soldr-core/src/core/tools/rustup/mod.rs"
    ) && !scoped.lines().any(|line| line.trim() == "mod manifest;")
    {
        violations.push(format!(
            "{rel_path}: toolchain manifest must stay private (#5729)"
        ));
    }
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

/// Audit synchronous public methods on an auto-discovered tool client module.
/// Methods returning `Command`/`ManagedCommand` are accounted for separately by
/// the zero-slack `LEAKED_COMMAND_BUILDER_BASELINE` ratchet.
fn audit_async_client_public_methods(rel_path: &str, raw_source: &str) -> Vec<String> {
    let mut violations = Vec::new();
    for sig in extract_public_fn_signatures(raw_source) {
        if sig.is_async || return_type_leaks_command(&sig.return_type) {
            continue;
        }
        if is_pure_sync_client_method(&sig.name, &sig.return_type) {
            continue;
        }
        violations.push(format!(
            "{rel_path}:{}: synchronous public method `pub fn {}` in auto-discovered async \
             tool client; expose `pub async fn {}` instead (soldr#5548, soldr#5661, soldr#5718)",
            sig.line, sig.name, sig.name
        ));
    }
    violations
}

/// Collect exact `(rel_path, fn_name) -> count` of public client methods whose
/// return type leaks `std::process::Command` or `ManagedCommand`.
fn collect_leaked_command_builders(
    rel_path: &str,
    raw_source: &str,
    out: &mut BTreeMap<(String, String), usize>,
) {
    for sig in extract_public_fn_signatures(raw_source) {
        if return_type_leaks_command(&sig.return_type) {
            *out.entry((rel_path.to_owned(), sig.name)).or_insert(0) += 1;
        }
    }
}

fn evaluate_leaked_command_ratchet(
    actual: &BTreeMap<(String, String), usize>,
    baseline: &BTreeMap<(&str, &str), usize>,
) -> RatchetOutcome {
    let mut outcome = RatchetOutcome::default();
    for ((file, fn_name), &count) in actual {
        let expected = baseline
            .get(&(file.as_str(), fn_name.as_str()))
            .copied()
            .unwrap_or(0);
        if count > expected {
            outcome.exceeded.push(format!(
                "  {file}::{fn_name}: found {count} leaked `-> Command` public builder(s) \
                 (baseline: {expected})"
            ));
        } else if count < expected {
            outcome.stale.push(format!(
                "  {file}::{fn_name}: found {count} leaked `-> Command` public builder(s), \
                 below baseline {expected} — lower or remove `(\"{file}\", \"{fn_name}\", {expected})`"
            ));
        }
    }
    for (&(file, fn_name), &expected) in baseline {
        if !actual.contains_key(&(file.to_owned(), fn_name.to_owned())) && expected > 0 {
            outcome.stale.push(format!(
                "  {file}::{fn_name}: baseline expects {expected} leaked `-> Command` public \
                 builder(s) but found 0 — remove the stale entry"
            ));
        }
    }
    outcome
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
    let ops_dir = root.join(PLATFORM_OPS_ROOT);
    assert!(
        ops_dir.is_dir(),
        "expected platform ops root to exist: {PLATFORM_OPS_ROOT}"
    );
    collect_rs_files(&ops_dir, &mut files);
    files.sort();
    files.dedup();

    let mut discovered_clients = Vec::new();
    let mut violations = Vec::new();
    let mut actual_leaked: BTreeMap<(String, String), usize> = BTreeMap::new();

    for path in files {
        let rel = path
            .strip_prefix(&root)
            .unwrap_or(&path)
            .to_string_lossy()
            .replace('\\', "/");
        if rel.ends_with("_tests.rs")
            || rel.ends_with("/tests.rs")
            || rel.ends_with("/fs_fixture.rs")
            || rel == format!("{PLATFORM_OPS_ROOT}/exec.rs")
        {
            continue;
        }
        let text = std::fs::read_to_string(&path).expect("read tools source");
        violations.extend(audit_production_tools_source(&rel, &text));

        if is_tool_client_module(&rel) {
            discovered_clients.push(rel.clone());
            violations.extend(audit_async_client_public_methods(&rel, &text));
            collect_leaked_command_builders(&rel, &text, &mut actual_leaked);
        }
    }

    for required in REQUIRED_DISCOVERED_CORE_CLIENTS {
        assert!(
            discovered_clients.iter().any(|c| c == required),
            "auto-discovery missed required tool client module `{required}` (soldr#5718)"
        );
    }

    assert!(
        violations.is_empty(),
        "Async tool boundary guard failed (soldr#5548, soldr#5661, soldr#5718):\n  - {}",
        violations.join("\n  - ")
    );

    let baseline: BTreeMap<(&str, &str), usize> = LEAKED_COMMAND_BUILDER_BASELINE
        .iter()
        .map(|&(file, fn_name, count)| ((file, fn_name), count))
        .collect();
    assert_eq!(
        baseline.len(),
        LEAKED_COMMAND_BUILDER_BASELINE.len(),
        "duplicate entry in LEAKED_COMMAND_BUILDER_BASELINE"
    );
    let ratchet = evaluate_leaked_command_ratchet(&actual_leaked, &baseline);
    assert!(
        ratchet.exceeded.is_empty(),
        "Leaked `-> Command` public tool builder ratchet exceeded (soldr#5718):\n{}\n\n\
         Do NOT expose new `pub fn ... -> Command` builders on tool clients; expose a \
         `pub async fn` returning a decoded typed result instead.",
        ratchet.exceeded.join("\n")
    );
    assert!(
        ratchet.stale.is_empty(),
        "Leaked `-> Command` public tool builder ratchet has stale entries (soldr#5718):\n{}\n\n\
         Lower or remove entries in `LEAKED_COMMAND_BUILDER_BASELINE` in \
         `crates/soldr-cli/tests/guards/async_tool_boundary_guard.rs` so slack cannot accumulate.",
        ratchet.stale.join("\n")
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
            pub fn plan_disk_free(&self) -> InvocationPlan { todo!() }
            pub fn plan_argv(&self) -> RenderedArgv { todo!() }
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
    let mut leaked = BTreeMap::new();
    collect_leaked_command_builders(
        "crates/soldr-core/src/core/tools/git/repository.rs",
        leaked_batch,
        &mut leaked,
    );
    let outcome = evaluate_leaked_command_ratchet(&leaked, &BTreeMap::new());
    assert!(
        outcome
            .exceeded
            .iter()
            .any(|v| v.contains("cat_file_batch_command")),
        "expected leaked cat_file_batch_command to fail ratchet, got: {outcome:?}"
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

#[test]
fn red_to_green_auto_discovers_core_tools_and_rejects_sync_and_leaked_command_builders() {
    // Auto-discovery covers all 6 previously omitted soldr-core tools plus future tools,
    // while skipping manifests, shared transports, and tests.
    for client in [
        "crates/soldr-core/src/core/tools/cargo/mod.rs",
        "crates/soldr-core/src/core/tools/dylint/mod.rs",
        "crates/soldr-core/src/core/tools/rustc/mod.rs",
        "crates/soldr-core/src/core/tools/rustup/mod.rs",
        "crates/soldr-core/src/core/tools/tailscale/mod.rs",
        "crates/soldr-core/src/core/tools/passthrough/mod.rs",
        "crates/soldr-core/src/core/tools/future_tool/mod.rs",
        "crates/soldr-platform/src/platform/ops/host.rs",
        "crates/soldr-platform/src/platform/ops/future_ops.rs",
    ] {
        assert!(
            is_tool_client_module(client),
            "expected `{client}` to be auto-discovered as a tool client module"
        );
    }
    for skipped in [
        "crates/soldr-core/src/core/tools/mod.rs",
        "crates/soldr-core/src/core/tools/async_transport.rs",
        "crates/soldr-core/src/core/tools/cargo/manifest.rs",
        "crates/soldr-core/src/core/tools/git/fixture_manifest.rs",
        "crates/soldr-core/src/core/tools/git/repository_tests.rs",
        "crates/soldr-platform/src/platform/ops/mod.rs",
        "crates/soldr-platform/src/platform/ops/exec.rs",
        "crates/soldr-platform/src/platform/ops/host_parsers.rs",
        "crates/soldr-platform/src/platform/ops/ops_tests.rs",
    ] {
        assert!(
            !is_tool_client_module(skipped),
            "expected `{skipped}` to be skipped by tool client auto-discovery"
        );
    }

    // RED -> GREEN across all 6 previously omitted soldr-core tools:
    // adding a sync `pub fn` or a new `pub fn ... -> Command` (even named `plan_*`)
    // fails; exposing `pub async fn` returning a typed result passes.
    let bad_source = r#"
        impl ToolClient {
            pub fn run_probe(&self) -> Result<String, ToolError> { todo!() }
            pub fn plan_custom_cmd(&self) -> Command { todo!() }
            pub fn render_extra(&self) -> Result<std::process::Command, ToolError> { todo!() }
        }
    "#;
    let good_source = r#"
        impl ToolClient {
            pub async fn run_probe(&self) -> Result<TypedProbe, ToolError> { todo!() }
            pub fn plan_argv(&self) -> RenderedArgv { todo!() }
        }
    "#;
    let empty_baseline = BTreeMap::new();
    for module in REQUIRED_DISCOVERED_CORE_CLIENTS {
        let sync_v = audit_async_client_public_methods(module, bad_source);
        assert!(
            sync_v.iter().any(|v| v.contains("pub fn run_probe")),
            "expected sync pub fn violation for {module}, got: {sync_v:?}"
        );
        let mut leaked = BTreeMap::new();
        collect_leaked_command_builders(module, bad_source, &mut leaked);
        let ratchet = evaluate_leaked_command_ratchet(&leaked, &empty_baseline);
        assert!(
            ratchet
                .exceeded
                .iter()
                .any(|v| v.contains("plan_custom_cmd")),
            "expected leaked plan_custom_cmd -> Command violation for {module}, got: {ratchet:?}"
        );
        assert!(
            ratchet.exceeded.iter().any(|v| v.contains("render_extra")),
            "expected leaked render_extra -> Result<Command, _> violation for {module}, got: {ratchet:?}"
        );

        assert!(
            audit_async_client_public_methods(module, good_source).is_empty(),
            "expected async typed method to pass for {module}"
        );
        let mut clean_leaked = BTreeMap::new();
        collect_leaked_command_builders(module, good_source, &mut clean_leaked);
        assert!(
            clean_leaked.is_empty(),
            "expected async typed method to have 0 leaked Command builders for {module}"
        );
    }
}

#[test]
fn red_to_green_leaked_command_ratchet_is_bidirectional_zero_slack() {
    let baseline: BTreeMap<(&str, &str), usize> = [
        ("tools/a/mod.rs", "render_request"),
        ("tools/b/mod.rs", "plan_command"),
    ]
    .into_iter()
    .zip([1usize, 2usize])
    .collect();

    let exact: BTreeMap<(String, String), usize> = [
        (("tools/a/mod.rs".into(), "render_request".into()), 1),
        (("tools/b/mod.rs".into(), "plan_command".into()), 2),
    ]
    .into_iter()
    .collect();
    assert_eq!(
        evaluate_leaked_command_ratchet(&exact, &baseline),
        RatchetOutcome::default()
    );

    let grown: BTreeMap<(String, String), usize> = [
        (("tools/a/mod.rs".into(), "render_request".into()), 1),
        (("tools/b/mod.rs".into(), "plan_command".into()), 3),
        (("tools/c/mod.rs".into(), "plan_new".into()), 1),
    ]
    .into_iter()
    .collect();
    let g = evaluate_leaked_command_ratchet(&grown, &baseline);
    assert_eq!(g.exceeded.len(), 2);
    assert!(g.stale.is_empty());

    let shrunk: BTreeMap<(String, String), usize> =
        [(("tools/b/mod.rs".into(), "plan_command".into()), 1)]
            .into_iter()
            .collect();
    let s = evaluate_leaked_command_ratchet(&shrunk, &baseline);
    assert!(s.exceeded.is_empty());
    assert_eq!(s.stale.len(), 2);
}

#[test]
fn toolchain_manifest_is_private_and_builders_have_zero_baseline() {
    for tool in ["cargo", "dylint", "rustc", "rustup"] {
        let module = format!("crates/soldr-core/src/core/tools/{tool}/mod.rs");
        assert!(audit_production_tools_source(&module, "mod manifest;").is_empty());
        assert!(!audit_production_tools_source(&module, "pub mod manifest;").is_empty());
        assert!(!LEAKED_COMMAND_BUILDER_BASELINE
            .iter()
            .any(|(path, _, _)| *path == module));
        let mut leaked = BTreeMap::new();
        collect_leaked_command_builders(
            &module,
            "pub fn render_request(&self) -> Command { todo!() }",
            &mut leaked,
        );
        assert_eq!(leaked.len(), 1);
    }
}
