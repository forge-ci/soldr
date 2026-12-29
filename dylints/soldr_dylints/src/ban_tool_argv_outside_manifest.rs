use rustc_errors::DiagDecorator;
use rustc_lint::{LateContext, LintContext};

use crate::late_pass::{path_ends_with, ExprCtx};

crate::declare_lint! {
    /// ### What it does
    ///
    /// Rejects compiler-resolved process constructors and argv-mutation calls
    /// (`Command::new`, `ManagedCommand::new`, `Command::arg`, `Command::args`)
    /// inside all 5 shipped Rust tool roots (`soldr-core/src/core/tools/<tool>/`,
    /// `soldr-cache/src/cache_lib/tools/<tool>/`, `soldr-fetch/src/fetch/tools/<tool>/`,
    /// `soldr-cli-build/src/tools/<tool>/`, and `soldr-platform/src/platform/ops/`)
    /// outside `manifest.rs` and `*_manifest.rs`, and across all production
    /// modules in `crates/soldr-cli/src/` (soldr#5524, soldr#5660, soldr#5724).
    ///
    /// ### Why is this bad?
    ///
    /// Typed tool clients must express operations through typed request enums
    /// rendered exclusively by each tool's compiled `ToolManifest` or
    /// `PlatformManifest`. Allowing `.arg(...)` / `.args(...)` or
    /// `Command::new(...)` inside client methods re-introduces ad-hoc stringly
    /// CLI protocols and bypasses manifest golden argv tests.
    ///
    /// ### Known good pattern
    ///
    /// Add a typed request variant in `manifest.rs` (or `*_manifest.rs`), render
    /// argv inside `ToolManifest::render` (or `PlatformManifest::render`), and
    /// delegate execution from the client module via the shared transport.
    pub BAN_TOOL_ARGV_OUTSIDE_MANIFEST,
    Deny,
    "keep process construction and argv assembly strictly inside tool manifest.rs / *_manifest.rs (soldr#5524, soldr#5660)"
}

const BANNED_PATHS: &[&[&str]] = &[
    &["std", "process", "Command", "new"],
    &["std", "process", "Command", "arg"],
    &["std", "process", "Command", "args"],
    &["tokio", "process", "Command", "new"],
    &["tokio", "process", "Command", "arg"],
    &["tokio", "process", "Command", "args"],
    &["ManagedCommand", "new"],
    &["ManagedCommand", "arg"],
    &["ManagedCommand", "args"],
];

const TOOL_SUBDIR_ROOTS: &[&str] = &[
    "crates/soldr-core/src/core/tools/",
    "crates/soldr-cache/src/cache_lib/tools/",
    "crates/soldr-fetch/src/fetch/tools/",
    "crates/soldr-cli-build/src/tools/",
];

const PLATFORM_OPS_ROOT: &str = "crates/soldr-platform/src/platform/ops/";

const CLI_SRC_ROOT: &str = "crates/soldr-cli/src/";

pub(crate) fn check_expr(ctx: &ExprCtx<'_, '_>) {
    if !filename_is_in_scope(&ctx.file, ctx.is_test_crate) {
        return;
    }
    let Some(path) = ctx.def_path() else {
        return;
    };
    if let Some(banned) = BANNED_PATHS
        .iter()
        .find(|banned| path_ends_with(path, banned))
    {
        emit(
            ctx.cx,
            ctx.expr.span,
            &banned.join("::"),
            ctx.file.contains(CLI_SRC_ROOT),
        );
    }
}

fn emit(cx: &LateContext<'_>, span: rustc_span::Span, api: &str, in_cli_src: bool) {
    cx.opt_span_lint(
        BAN_TOOL_ARGV_OUTSIDE_MANIFEST,
        Some(span),
        DiagDecorator(|diag| {
            if in_cli_src {
                diag.primary_message(format!(
                    "`{api}` is forbidden in `crates/soldr-cli/src/` production code; route \
                     through a typed `ToolManifest` or reviewed `PassthroughCommand` with \
                     complete pre-finalized argv (soldr#5724)"
                ));
            } else {
                diag.primary_message(format!(
                    "`{api}` is forbidden inside typed tool modules outside `manifest.rs` / \
                     `*_manifest.rs`; render argv inside `ToolManifest::render` or \
                     `PlatformManifest::render` (soldr#5524, soldr#5660)"
                ));
            }
        }),
    );
}

fn is_allowed_manifest_filename(normalized: &str) -> bool {
    let base = normalized.rsplit('/').next().unwrap_or(normalized);
    base == "manifest.rs"
        || base.ends_with("_manifest.rs")
        || base == "manifest_tests.rs"
        || base.ends_with("_manifest_tests.rs")
        || base == "manifest_conformance_tests.rs"
        || base.ends_with("_manifest_conformance_tests.rs")
}

fn filename_is_in_scope(normalized: &str, is_test_crate: bool) -> bool {
    if is_allowed_manifest_filename(normalized) {
        return false;
    }
    let is_ui_fixture = normalized.starts_with("ui/") || normalized.contains("/ui/");
    if is_ui_fixture {
        return true;
    }
    if is_test_crate {
        return false;
    }
    for prefix in TOOL_SUBDIR_ROOTS {
        if let Some(pos) = normalized.find(prefix) {
            let tail = &normalized[pos + prefix.len()..];
            // Only files inside a `<tool>/` subdirectory are scoped; root `mod.rs`
            // and shared transport modules own `ToolManifest` and `execute`.
            if tail.contains('/') {
                return true;
            }
        }
    }
    if let Some(pos) = normalized.find(PLATFORM_OPS_ROOT) {
        let tail = &normalized[pos + PLATFORM_OPS_ROOT.len()..];
        // `platform/ops/mod.rs` owns `InvocationPlan::to_command`;
        // test-only modules (`*_tests.rs`, `tests.rs`) are excluded.
        if tail != "mod.rs" && !tail.ends_with("_tests.rs") && tail != "tests.rs" {
            return true;
        }
    }
    if let Some(pos) = normalized.find(CLI_SRC_ROOT) {
        let tail = &normalized[pos + CLI_SRC_ROOT.len()..];
        let base = tail.rsplit('/').next().unwrap_or(tail);
        if !base.ends_with("_tests.rs") && base != "tests.rs" && tail != "test_search_path.rs" {
            return true;
        }
    }
    false
}

#[test]
fn ui() {
    crate::test_ui("ban_tool_argv_outside_manifest");
}

#[test]
fn scope_rules_cover_all_five_tool_roots_and_allow_manifests_and_transports() {
    // Shared transports and manifests are allowed across all 5 roots.
    for allowed in [
        "crates/soldr-core/src/core/tools/mod.rs",
        "crates/soldr-core/src/core/tools/async_transport.rs",
        "crates/soldr-core/src/core/tools/git/manifest.rs",
        "crates/soldr-core/src/core/tools/git/fixture_manifest.rs",
        "crates/soldr-core/src/core/tools/git/checkout_manifest.rs",
        "crates/soldr-core/src/core/tools/git/manifest_conformance_tests.rs",
        "crates/soldr-core/src/core/tools/cargo_stream/manifest.rs",
        "crates/soldr-core/src/core/tools/cargo_stream/manifest_conformance_tests.rs",
        "crates/soldr-core/src/core/other.rs",
        "crates/soldr-cache/src/cache_lib/tools/mod.rs",
        "crates/soldr-cache/src/cache_lib/tools/archive/manifest.rs",
        "crates/soldr-cache/src/cache_lib/tools/btrfs/manifest.rs",
        "crates/soldr-fetch/src/fetch/tools/mod.rs",
        "crates/soldr-fetch/src/fetch/tools/curl/manifest.rs",
        "crates/soldr-fetch/src/fetch/tools/aria2/manifest.rs",
        "crates/soldr-cli-build/src/tools/mod.rs",
        "crates/soldr-cli-build/src/tools/uv/manifest.rs",
        "crates/soldr-cli-build/src/tools/release/manifest.rs",
        "crates/soldr-platform/src/platform/ops/mod.rs",
        "crates/soldr-platform/src/platform/ops/ops_tests.rs",
        "crates/soldr-cli/src/lint_cmd_tests.rs",
        "crates/soldr-cli/src/verdict/tests.rs",
        "crates/soldr-cli/src/test_search_path.rs",
    ] {
        assert!(
            !filename_is_in_scope(allowed, false),
            "expected `{allowed}` to be out of scope"
        );
    }

    // Client modules across all 5 tool roots are in scope for production builds.
    for scoped in [
        "crates/soldr-core/src/core/tools/git/mod.rs",
        "crates/soldr-core/src/core/tools/git/repository.rs",
        "crates/soldr-core/src/core/tools/git/checkout.rs",
        "crates/soldr-core/src/core/tools/cargo_stream/mod.rs",
        "crates/soldr-cache/src/cache_lib/tools/archive/mod.rs",
        "crates/soldr-cache/src/cache_lib/tools/btrfs/mod.rs",
        "crates/soldr-cache/src/cache_lib/tools/erofs/mod.rs",
        "crates/soldr-cache/src/cache_lib/tools/native/mod.rs",
        "crates/soldr-fetch/src/fetch/tools/aria2/mod.rs",
        "crates/soldr-fetch/src/fetch/tools/curl/mod.rs",
        "crates/soldr-fetch/src/fetch/tools/xcrun/mod.rs",
        "crates/soldr-cli-build/src/tools/prooft/mod.rs",
        "crates/soldr-cli-build/src/tools/python/mod.rs",
        "crates/soldr-cli-build/src/tools/release/mod.rs",
        "crates/soldr-cli-build/src/tools/soldr/mod.rs",
        "crates/soldr-cli-build/src/tools/uv/mod.rs",
        "crates/soldr-platform/src/platform/ops/container.rs",
        "crates/soldr-platform/src/platform/ops/host.rs",
        "crates/soldr-platform/src/platform/ops/process.rs",
        "crates/soldr-platform/src/platform/ops/shell.rs",
        "crates/soldr-platform/src/platform/ops/systemd.rs",
        "crates/soldr-platform/src/platform/ops/exec.rs",
        "crates/soldr-cli/src/cargo_front_door/fast_fmt.rs",
        "crates/soldr-cli/src/cargo_front_door/run_prepare.rs",
        "crates/soldr-cli/src/install/acquire.rs",
        "crates/soldr-cli/src/remote_build/server.rs",
        "crates/soldr-cli/src/verdict/key.rs",
    ] {
        assert!(
            filename_is_in_scope(scoped, false),
            "expected `{scoped}` to be in scope"
        );
        assert!(
            !filename_is_in_scope(scoped, true),
            "expected `{scoped}` to skip `--test` harness crates"
        );
    }

    // UI fixtures stay in scope regardless of test-crate flag, except *_manifest.rs.
    assert!(filename_is_in_scope(
        "ui/ban_tool_argv_outside_manifest/disallowed_fn_ptr_alias.rs",
        false
    ));
    assert!(!filename_is_in_scope(
        "ui/ban_tool_argv_outside_manifest/allowed_manifest.rs",
        false
    ));
}
