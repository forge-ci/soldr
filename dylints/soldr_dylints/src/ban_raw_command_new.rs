use rustc_errors::DiagDecorator;
use rustc_lint::{LateContext, LintContext};

use crate::late_pass::{path_ends_with, ExprCtx};

crate::declare_lint! {
    /// ### What it does
    ///
    /// Rejects raw `std::process::Command::new` calls in production code under
    /// `crates/soldr-cli/src/`, `crates/soldr-cli-build/src/`, and
    /// `crates/soldr-fetch/src/` outside the shrinking legacy migration allowlist
    /// (soldr#5133).
    ///
    /// ### Why is this bad?
    ///
    /// Raw `Command::new` silently inherits `SOLDR_PORCELAIN`, `RUSTC_WRAPPER` +
    /// `SOLDR_EFFECTIVE_RUSTC_WRAPPER*`, `SOLDR_CACHE_LIFECYCLE`, `MAKEFLAGS`,
    /// and skips Windows console-window suppression.
    ///
    /// ### Known good pattern
    ///
    /// Use `soldr_core::core::ManagedCommand::new(program, ChildEnvPolicy::...)`.
    pub BAN_RAW_COMMAND_NEW,
    Deny,
    "require ManagedCommand::new(program, ChildEnvPolicy::...) instead of raw std::process::Command::new"
}

const BANNED_COMMAND_NEWS: &[&[&str]] = &[
    &["std", "process", "Command", "new"],
    &["tokio", "process", "Command", "new"],
];

/// Shrink-only allowlist of legacy production files not yet migrated to
/// `ManagedCommand` (soldr#5133). New files and already-migrated files must
/// NEVER be added here; remove entries as files migrate.
const UNMIGRATED_RAW_COMMAND_NEW_ALLOWLIST: &[&str] = &[
    "crates/soldr-cli/src/binaries.rs",
    "crates/soldr-cli/src/blaze_cmd.rs",
    "crates/soldr-cli/src/blessed_build.rs",
    "crates/soldr-cli/src/broker_spawn.rs",
    "crates/soldr-cli/src/build_from_source_cmd.rs",
    "crates/soldr-cli/src/cache/snapshot.rs",
    "crates/soldr-cli/src/cache/snapshot_erofs.rs",
    "crates/soldr-cli/src/cargo_front_door/component_install.rs",
    "crates/soldr-cli/src/cargo_front_door/debug_trace.rs",
    "crates/soldr-cli/src/cargo_front_door/history_and_timeout.rs",
    "crates/soldr-cli/src/cargo_front_door/nextest_wrapper_prebuild.rs",
    "crates/soldr-cli/src/cargo_front_door/no_cache_detach.rs",
    "crates/soldr-cli/src/cargo_front_door/output_capture.rs",
    "crates/soldr-cli/src/cargo_front_door/provision.rs",
    "crates/soldr-cli/src/cargo_front_door/run_prepare.rs",
    "crates/soldr-cli/src/cargo_front_door/subcommand_bootstrap.rs",
    "crates/soldr-cli/src/cc_cmd.rs",
    "crates/soldr-cli/src/codegen.rs",
    "crates/soldr-cli/src/docker_cross.rs",
    "crates/soldr-cli/src/doctor.rs",
    "crates/soldr-cli/src/dylint_driver.rs",
    "crates/soldr-cli/src/dylint_toolchain_compiler.rs",
    "crates/soldr-cli/src/exec_cmd.rs",
    "crates/soldr-cli/src/gc/auto_reclaim.rs",
    "crates/soldr-cli/src/gc/cargo_native.rs",
    "crates/soldr-cli/src/gc/rustup_toolchain.rs",
    "crates/soldr-cli/src/ld_cmd.rs",
    "crates/soldr-cli/src/linker.rs",
    "crates/soldr-cli/src/linker_shim.rs",
    "crates/soldr-cli/src/linker_shim/rustc_lld.rs",
    "crates/soldr-cli/src/multicall.rs",
    "crates/soldr-cli/src/optimize_detect.rs",
    "crates/soldr-cli/src/pair_cmd.rs",
    "crates/soldr-cli/src/probe_cache.rs",
    "crates/soldr-cli/src/remote_build/auto.rs",
    "crates/soldr-cli/src/remote_build/auto/test_local.rs",
    "crates/soldr-cli/src/remote_build/auto/test_runtime.rs",
    "crates/soldr-cli/src/remote_build/server.rs",
    "crates/soldr-cli/src/replay_nextest.rs",
    "crates/soldr-cli/src/soldr_main_external.rs",
    "crates/soldr-cli/src/system_toolchain_pin.rs",
    "crates/soldr-cli/src/tailnet_cmd.rs",
    "crates/soldr-cli/src/toolchain.rs",
    "crates/soldr-cli/src/toolchain_doctor.rs",
    "crates/soldr-cli/src/toolchain_ensure.rs",
    "crates/soldr-cli/src/toolchain_lower.rs",
    "crates/soldr-cli/src/toolchain_lower_cache.rs",
    "crates/soldr-cli/src/toolchain_provision.rs",
    "crates/soldr-cli/src/toolchain_readiness.rs",
    "crates/soldr-cli/src/toolchain_run.rs",
    "crates/soldr-cli/src/toolchain_std_libs.rs",
    "crates/soldr-cli/src/trampoline.rs",
    "crates/soldr-cli/src/version_trampoline.rs",
    "crates/soldr-cli/src/wrapper.rs",
];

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
                "raw `std::process::Command::new` bypasses child env policy; use \
                 `soldr_core::core::ManagedCommand::new(program, ChildEnvPolicy::...)` \
                 (soldr#5133)",
            );
        }),
    );
}

fn filename_is_in_scope(normalized: &str) -> bool {
    let is_ui_fixture = normalized.starts_with("ui/") || normalized.contains("/ui/");
    if is_ui_fixture {
        return true;
    }
    let in_target_crate = [
        "crates/soldr-cli/src/",
        "crates/soldr-cli-build/src/",
        "crates/soldr-fetch/src/",
    ]
    .iter()
    .any(|prefix| normalized.starts_with(prefix) || normalized.contains(&format!("/{prefix}")));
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
        .any(|allowed| normalized == *allowed || normalized.ends_with(&format!("/{allowed}")))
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
        "crates/soldr-cli/src/cargo_front_door/darwin_embed.rs",
        "crates/soldr-cli/src/ci_test/execute.rs",
        "crates/soldr-cli/src/ci_test/python_suite.rs",
        "crates/soldr-cli/src/cook_indexing.rs",
        "crates/soldr-cli/src/gc/auto.rs",
        "crates/soldr-cli/src/lint_gate.rs",
        "crates/soldr-cli/src/lint_steps.rs",
        "crates/soldr-cli/src/lint_steps_parallel.rs",
        "crates/soldr-cli/src/wheel_bundle.rs",
    ] {
        assert!(
            !UNMIGRATED_RAW_COMMAND_NEW_ALLOWLIST.contains(&migrated),
            "migrated file `{migrated}` must never be allowlisted"
        );
    }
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
