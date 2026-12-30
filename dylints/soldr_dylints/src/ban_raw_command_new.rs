use rustc_errors::DiagDecorator;
use rustc_lint::{LateContext, LintContext};

use crate::late_pass::{path_ends_with, ExprCtx};

crate::declare_lint! {
    /// ### What it does
    ///
    /// Rejects raw `std::process::Command::new` and `tokio::process::Command::new`
    /// calls in production code across all 11 non-platform workspace crates
    /// (`soldr-cli`, `soldr-cli-build`, `soldr-cli-diagnostics`,
    /// `soldr-cli-remote`, `soldr-fetch`, `soldr-core`, `soldr-cache`,
    /// `soldr-daemon`, `soldr-agent`, `soldr-nextest-wrapper`, and `soldr-ui`),
    /// workspace `build.rs` scripts, and non-test `dylints/` sources outside the
    /// registered `ManagedCommand` owner and drained legacy migration allowlist
    /// (soldr#5133, soldr#5662, soldr#5718, soldr#5722).
    ///
    /// ### Why is this bad?
    ///
    /// Raw `Command::new` silently inherits `SOLDR_PORCELAIN`, `RUSTC_WRAPPER` +
    /// `SOLDR_EFFECTIVE_RUSTC_WRAPPER*`, `SOLDR_CACHE_LIFECYCLE`, `MAKEFLAGS`,
    /// skips Windows console-window suppression, and bypasses typed tool manifests.
    ///
    /// ### Known good pattern
    ///
    /// Route subprocess execution through a typed `ToolManifest` /
    /// `PlatformManifest` client (or an explicit `PassthroughCommand` for
    /// reviewed dynamic binaries) instead of constructing raw `Command::new`.
    pub BAN_RAW_COMMAND_NEW,
    Deny,
    "route subprocesses through a typed ToolManifest / PlatformManifest (or PassthroughCommand) instead of raw std::process::Command::new"
}

const BANNED_COMMAND_NEWS: &[&[&str]] = &[
    &["std", "process", "Command", "new"],
    &["tokio", "process", "Command", "new"],
];

/// Drained legacy migration allowlist (soldr#5133, soldr#5662).
/// Must remain empty (`0` entries): all workspace production crates route
/// subprocesses through `ManagedCommand` or typed `ToolManifest` owners.
const UNMIGRATED_RAW_COMMAND_NEW_ALLOWLIST: &[&str] = &[];

/// Registered low-level owner of `ManagedCommand::new`.
const REGISTERED_COMMAND_OWNERS: &[&str] = &["crates/soldr-core/src/core/managed_command.rs"];

pub(crate) fn check_expr(ctx: &ExprCtx<'_, '_>) {
    if ctx.is_test_crate || !filename_is_in_scope(&ctx.file) {
        return;
    }
    let Some(path) = ctx.def_path() else {
        return;
    };
    if BANNED_COMMAND_NEWS
        .iter()
        .any(|banned| path_ends_with(path, banned))
    {
        emit(ctx.cx, ctx.expr.span);
    }
}

fn emit(cx: &LateContext<'_>, span: rustc_span::Span) {
    cx.opt_span_lint(
        BAN_RAW_COMMAND_NEW,
        Some(span),
        DiagDecorator(|diag| {
            diag.primary_message(
                "raw `std::process::Command::new` bypasses child env policy and typed manifests; \
                 use a typed `ToolManifest` / `PlatformManifest` client (or reviewed \
                 `PassthroughCommand` for dynamic binaries) instead (soldr#5133, soldr#5718)",
            );
        }),
    );
}

const TARGET_CRATE_ROOTS: &[&str] = &[
    "crates/soldr-cli",
    "crates/soldr-cli-build",
    "crates/soldr-cli-diagnostics",
    "crates/soldr-fetch",
    "crates/soldr-core",
    "crates/soldr-cache",
    "crates/soldr-cli-remote",
    "crates/soldr-daemon",
    "crates/soldr-agent",
    "crates/soldr-nextest-wrapper",
    "crates/soldr-ui",
];

fn matches_prefix(normalized: &str, prefix: &str) -> bool {
    normalized.starts_with(prefix) || normalized.contains(&format!("/{prefix}"))
}

fn matches_exact_or_suffix(normalized: &str, suffix: &str) -> bool {
    normalized == suffix || normalized.ends_with(&format!("/{suffix}"))
}

fn filename_is_in_scope(normalized: &str) -> bool {
    let is_ui_fixture = normalized.starts_with("ui/") || normalized.contains("/ui/");
    if is_ui_fixture {
        return true;
    }
    if REGISTERED_COMMAND_OWNERS
        .iter()
        .any(|owner| matches_exact_or_suffix(normalized, owner))
    {
        return false;
    }
    let in_target_crate = TARGET_CRATE_ROOTS.iter().any(|root| {
        matches_prefix(normalized, &format!("{root}/src/"))
            || matches_exact_or_suffix(normalized, &format!("{root}/build.rs"))
    }) || matches_prefix(normalized, "dylints/");
    if !in_target_crate {
        return false;
    }
    let is_test_file = normalized.ends_with("_tests.rs")
        || normalized.ends_with("/tests.rs")
        || normalized.contains("/tests/");
    if is_test_file {
        return false;
    }
    !UNMIGRATED_RAW_COMMAND_NEW_ALLOWLIST
        .iter()
        .any(|allowed| matches_exact_or_suffix(normalized, allowed))
}

#[test]
fn ui() {
    crate::test_ui("ban_raw_command_new");
}

#[test]
fn allowlist_has_no_stale_entries_and_excludes_migrated_modules() {
    let repo_root = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
        .parent()
        .and_then(|p| p.parent())
        .expect("repo root");
    for migrated in [
        "crates/soldr-cli/src/verdict/key.rs",
        "crates/soldr-cli/src/verdict/context.rs",
        "crates/soldr-cli/src/lint_cmd.rs",
        "crates/soldr-cli-build/src/global_upgrade.rs",
        "crates/soldr-cli/src/cargo_front_door/canonical_runtime.rs",
        "crates/soldr-cli/src/dylint_driver/local_build.rs",
        "crates/soldr-cli/src/dylint_library_store_metadata.rs",
        "crates/soldr-cli/src/fetch_overlap.rs",
        "crates/soldr-cli/src/pyo3_detect.rs",
        "crates/soldr-cli/src/blessed_build/links_provider.rs",
        "crates/soldr-cli/src/install/acquire.rs",
        "crates/soldr-cli/src/lint_attest_plan.rs",
        "crates/soldr-fetch/src/fetch/uv_env.rs",
        "crates/soldr-cli/src/cargo_front_door/cook_sibling_seed.rs",
        "crates/soldr-cli/src/gc/inventory_sync.rs",
        "crates/soldr-cli/src/install/remote_ref.rs",
        "crates/soldr-cli/src/lint_attest.rs",
        "crates/soldr-cli/src/lint_shell.rs",
        "crates/soldr-cli/src/remote_build/auto/remote_only.rs",
        "crates/soldr-fetch/src/fetch/apple_sdk.rs",
        "crates/soldr-fetch/src/fetch/mod.rs",
        "crates/soldr-fetch/src/fetch/rustup_init.rs",
        "crates/soldr-cli-build/src/msvc_host.rs",
        "crates/soldr-cli/src/cache/snapshot_erofs.rs",
        "crates/soldr-cli/src/cargo_front_door/darwin_embed.rs",
        "crates/soldr-cli/src/ci_test/execute.rs",
        "crates/soldr-cli/src/ci_test/python_suite.rs",
        "crates/soldr-cli/src/cook_indexing.rs",
        "crates/soldr-cli/src/docker_cross.rs",
        "crates/soldr-cli/src/doctor.rs",
        "crates/soldr-cli/src/gc/auto.rs",
        "crates/soldr-cli/src/lint_gate.rs",
        "crates/soldr-cli/src/lint_steps.rs",
        "crates/soldr-cli/src/lint_steps_parallel.rs",
        "crates/soldr-cli/src/optimize_detect.rs",
        "crates/soldr-cli/src/pair_cmd.rs",
        "crates/soldr-cli/src/tailnet_cmd.rs",
        "crates/soldr-cli/src/wheel_bundle.rs",
        "crates/soldr-cli/src/blaze_cmd.rs",
        "crates/soldr-cli/src/broker_spawn.rs",
        "crates/soldr-cli/src/cargo_front_door/debug_trace.rs",
        "crates/soldr-cli/src/cargo_front_door/history_and_timeout.rs",
        "crates/soldr-cli/src/cargo_front_door/no_cache_detach.rs",
        "crates/soldr-cli/src/cargo_front_door/output_capture.rs",
        "crates/soldr-cli/src/cargo_front_door/run_prepare.rs",
        "crates/soldr-cli/src/cargo_front_door/subcommand_bootstrap.rs",
        "crates/soldr-cli/src/cc_cmd.rs",
        "crates/soldr-cli/src/exec_cmd.rs",
        "crates/soldr-cli/src/ld_cmd.rs",
        "crates/soldr-cli/src/linker.rs",
        "crates/soldr-cli/src/linker_shim.rs",
        "crates/soldr-cli/src/multicall.rs",
        "crates/soldr-cli/src/probe_cache.rs",
        "crates/soldr-cli/src/remote_build/auto.rs",
        "crates/soldr-cli/src/remote_build/auto/test_local.rs",
        "crates/soldr-cli/src/remote_build/auto/test_runtime.rs",
        "crates/soldr-cli/src/remote_build/server.rs",
        "crates/soldr-cli/src/replay_nextest.rs",
        "crates/soldr-cli/src/soldr_main_external.rs",
        "crates/soldr-cli/src/toolchain.rs",
        "crates/soldr-cli/src/toolchain_doctor.rs",
        "crates/soldr-cli/src/toolchain_ensure.rs",
        "crates/soldr-cli/src/toolchain_run.rs",
        "crates/soldr-cli/src/trampoline.rs",
        "crates/soldr-cli/src/version_trampoline.rs",
        "crates/soldr-cli/src/wrapper.rs",
        "crates/soldr-core/src/core/env.rs",
        "crates/soldr-core/src/core/tool_output.rs",
        "crates/soldr-core/src/defender.rs",
        "crates/soldr-core/src/self_relocate.rs",
        "crates/soldr-core/src/test_util.rs",
        "crates/soldr-cli-remote/src/attest_snapshot.rs",
        "crates/soldr-daemon/src/daemon/breach_forensics.rs",
        "crates/soldr-agent/src/checks.rs",
        "crates/soldr-nextest-wrapper/src/dump.rs",
        "crates/soldr-nextest-wrapper/src/memory.rs",
        "crates/soldr-nextest-wrapper/src/main.rs",
        "crates/soldr-ui/src/process.rs",
    ] {
        assert!(
            !UNMIGRATED_RAW_COMMAND_NEW_ALLOWLIST.contains(&migrated),
            "migrated file `{migrated}` must never be allowlisted"
        );
    }
    assert!(
        UNMIGRATED_RAW_COMMAND_NEW_ALLOWLIST.is_empty(),
        "BAN_RAW_COMMAND_NEW allowlist is drained to 0; never re-add legacy entries (soldr#5662)"
    );
    for entry in UNMIGRATED_RAW_COMMAND_NEW_ALLOWLIST {
        let full = repo_root.join(entry);
        let text = std::fs::read_to_string(&full)
            .unwrap_or_else(|e| panic!("allowlist entry `{entry}` missing: {e}"));
        let has_raw_command_new = text.lines().any(|line| {
            let code = line.split("//").next().unwrap_or("");
            let mut rest = code;
            while let Some(idx) = rest.find("Command::new") {
                let prev = code[..code.len() - rest.len() + idx].chars().next_back();
                if !prev.is_some_and(|c| c.is_ascii_alphanumeric() || c == '_') {
                    return true;
                }
                rest = &rest[idx + "Command::new".len()..];
            }
            false
        });
        assert!(
            has_raw_command_new,
            "stale allowlist entry `{entry}` no longer uses raw Command::new; remove it!"
        );
    }
}

#[test]
fn scope_covers_all_workspace_production_crates_except_registered_owners() {
    for covered in [
        "crates/soldr-cli/src/wrapper.rs",
        "crates/soldr-cli/build.rs",
        "crates/soldr-cli-build/src/msvc_host.rs",
        "crates/soldr-cli-diagnostics/src/lib.rs",
        "crates/soldr-fetch/src/fetch/mod.rs",
        "crates/soldr-fetch/build.rs",
        "crates/soldr-core/src/self_relocate.rs",
        "crates/soldr-core/build.rs",
        "crates/soldr-cache/src/cache_lib/save.rs",
        "crates/soldr-cli-remote/src/attest_snapshot.rs",
        "crates/soldr-daemon/src/daemon/breach_forensics.rs",
        "crates/soldr-agent/src/checks.rs",
        "crates/soldr-nextest-wrapper/src/main.rs",
        "crates/soldr-nextest-wrapper/src/dump.rs",
        "crates/soldr-nextest-wrapper/src/memory.rs",
        "crates/soldr-ui/src/process.rs",
        "dylints/soldr_dylints/src/late_pass.rs",
    ] {
        assert!(
            filename_is_in_scope(covered),
            "production crate file `{covered}` must be in BAN_RAW_COMMAND_NEW scope"
        );
    }
    assert!(
        !filename_is_in_scope("crates/soldr-core/src/core/managed_command.rs"),
        "ManagedCommand owner must be exempted"
    );
    assert!(
        !filename_is_in_scope("crates/soldr-platform/src/platform/ops/mod.rs"),
        "platform owner crate must remain exempted"
    );
    assert!(
        !filename_is_in_scope("crates/soldr-platform/build.rs"),
        "platform build.rs must remain exempted"
    );
    assert!(
        !filename_is_in_scope("crates/soldr-cli/tests/fixtures/windows-msvc-default/build.rs"),
        "test fixture build.rs must remain exempted"
    );
    assert!(
        !filename_is_in_scope("crates/soldr-core/src/core/tool_output_tests.rs"),
        "test files must remain exempted"
    );
}

#[cfg(test)]
pub(crate) fn parse_workspace_members(cargo_toml: &str) -> Vec<String> {
    let mut in_workspace = false;
    let mut in_members = false;
    let mut members = Vec::new();
    for raw_line in cargo_toml.lines() {
        let code = raw_line.split('#').next().unwrap_or("").trim();
        if code.is_empty() {
            continue;
        }
        if code.starts_with('[') && code.ends_with(']') {
            in_workspace = code == "[workspace]";
            in_members = false;
            continue;
        }
        if !in_workspace {
            continue;
        }
        let slice = if in_members {
            code
        } else if let Some(rest) = code.strip_prefix("members") {
            let Some(after_eq) = rest.trim_start().strip_prefix('=') else {
                continue;
            };
            let Some(after_bracket) = after_eq.trim_start().strip_prefix('[') else {
                continue;
            };
            in_members = true;
            after_bracket
        } else {
            continue;
        };
        let (segment, closed) = match slice.find(']') {
            Some(end) => (&slice[..end], true),
            None => (slice, false),
        };
        let mut rest = segment;
        while let Some(start) = rest.find('"') {
            rest = &rest[start + 1..];
            let Some(end) = rest.find('"') else {
                break;
            };
            let item = rest[..end].trim();
            if !item.is_empty() {
                members.push(item.to_owned());
            }
            rest = &rest[end + 1..];
        }
        if closed {
            in_members = false;
        }
    }
    members
}

#[test]
fn workspace_cargo_toml_covers_every_non_platform_member() {
    let repo_root = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
        .parent()
        .and_then(|p| p.parent())
        .expect("repo root");
    let cargo_toml =
        std::fs::read_to_string(repo_root.join("Cargo.toml")).expect("read workspace Cargo.toml");
    let members = parse_workspace_members(&cargo_toml);
    assert!(
        members.len() >= 12,
        "expected all workspace crates in Cargo.toml, found {}: {members:?}",
        members.len()
    );
    let non_platform: Vec<&str> = members
        .iter()
        .map(String::as_str)
        .filter(|member| *member != "crates/soldr-platform")
        .collect();
    assert_eq!(
        non_platform.len(),
        members.len() - 1,
        "expected crates/soldr-platform in workspace members: {members:?}"
    );
    for member in non_platform {
        let probe_file = format!("{member}/src/lib.rs");
        assert!(
            filename_is_in_scope(&probe_file),
            "non-platform workspace member `{member}` is NOT covered by BAN_RAW_COMMAND_NEW \
             (`filename_is_in_scope({probe_file:?}) == false`); add `{member}` to \
             TARGET_CRATE_ROOTS in dylints/soldr_dylints/src/ban_raw_command_new.rs (soldr#5718, soldr#5722)"
        );
        let build_script = format!("{member}/build.rs");
        assert!(
            filename_is_in_scope(&build_script),
            "non-platform workspace member build script `{build_script}` is NOT covered by \
             BAN_RAW_COMMAND_NEW (soldr#5718)"
        );
    }
}
