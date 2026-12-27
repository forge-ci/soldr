use rustc_errors::DiagDecorator;
use rustc_lint::{LateContext, LintContext};

use crate::late_pass::{path_ends_with, ExprCtx};

crate::declare_lint! {
    /// ### What it does
    ///
    /// Rejects compiler-resolved process constructors and argv-mutation calls
    /// (`Command::new`, `ManagedCommand::new`, `Command::arg`, `Command::args`)
    /// inside `crates/soldr-core/src/core/tools/<tool>/` outside `manifest.rs`
    /// and `*_manifest.rs` (soldr#5524).
    ///
    /// ### Why is this bad?
    ///
    /// Typed tool clients must express operations through typed request enums
    /// rendered exclusively by each tool's compiled `ToolManifest`. Allowing
    /// `.arg(...)` / `.args(...)` or `Command::new(...)` inside client methods
    /// re-introduces ad-hoc stringly CLI protocols and bypasses manifest golden
    /// argv tests.
    ///
    /// ### Known good pattern
    ///
    /// Add a typed request variant in `manifest.rs` (or `*_manifest.rs`), render
    /// argv inside `ToolManifest::render`, and delegate execution from the
    /// client module via `crate::core::tools::execute(&self.manifest, req)`.
    pub BAN_TOOL_ARGV_OUTSIDE_MANIFEST,
    Deny,
    "keep process construction and argv assembly strictly inside tool manifest.rs / *_manifest.rs (soldr#5524)"
}

const BANNED_PATHS: &[&[&str]] = &[
    &["std", "process", "Command", "new"],
    &["std", "process", "Command", "arg"],
    &["std", "process", "Command", "args"],
    &["tokio", "process", "Command", "new"],
    &["tokio", "process", "Command", "arg"],
    &["tokio", "process", "Command", "args"],
    &["ManagedCommand", "new"],
];

pub(crate) fn check_expr(ctx: &ExprCtx<'_, '_>) {
    if !filename_is_in_scope(&ctx.file) {
        return;
    }
    let Some(path) = ctx.def_path() else {
        return;
    };
    if let Some(banned) = BANNED_PATHS
        .iter()
        .find(|banned| path_ends_with(path, banned))
    {
        emit(ctx.cx, ctx.expr.span, &banned.join("::"));
    }
}

fn emit(cx: &LateContext<'_>, span: rustc_span::Span, api: &str) {
    cx.opt_span_lint(
        BAN_TOOL_ARGV_OUTSIDE_MANIFEST,
        Some(span),
        DiagDecorator(|diag| {
            diag.primary_message(format!(
                "`{api}` is forbidden inside `crates/soldr-core/src/core/tools/<tool>/` outside \
                 `manifest.rs` / `*_manifest.rs`; render argv inside `ToolManifest::render` \
                 (soldr#5524)"
            ));
        }),
    );
}

fn is_allowed_manifest_filename(normalized: &str) -> bool {
    let base = normalized.rsplit('/').next().unwrap_or(normalized);
    base == "manifest.rs"
        || base.ends_with("_manifest.rs")
        || base == "manifest_tests.rs"
        || base.ends_with("_manifest_tests.rs")
}

fn filename_is_in_scope(normalized: &str) -> bool {
    if is_allowed_manifest_filename(normalized) {
        return false;
    }
    let is_ui_fixture = normalized.starts_with("ui/") || normalized.contains("/ui/");
    if is_ui_fixture {
        return true;
    }
    const PREFIX: &str = "crates/soldr-core/src/core/tools/";
    let Some(pos) = normalized.find(PREFIX) else {
        return false;
    };
    let tail = &normalized[pos + PREFIX.len()..];
    // Only files inside a `<tool>/` subdirectory are scoped; `tools/mod.rs`
    // owns the shared `ToolManifest` trait and `execute` transport.
    tail.contains('/')
}

#[test]
fn ui() {
    crate::test_ui("ban_tool_argv_outside_manifest");
}

#[test]
fn scope_rules_allow_manifests_and_tools_root_but_lint_client_modules() {
    assert!(!filename_is_in_scope(
        "crates/soldr-core/src/core/tools/mod.rs"
    ));
    assert!(!filename_is_in_scope(
        "crates/soldr-core/src/core/tools/git/manifest.rs"
    ));
    assert!(!filename_is_in_scope(
        "crates/soldr-core/src/core/tools/git/fixture_manifest.rs"
    ));
    assert!(!filename_is_in_scope(
        "crates/soldr-core/src/core/tools/git/checkout_manifest.rs"
    ));
    assert!(!filename_is_in_scope("crates/soldr-core/src/core/other.rs"));
    assert!(filename_is_in_scope(
        "crates/soldr-core/src/core/tools/git/mod.rs"
    ));
    assert!(filename_is_in_scope(
        "crates/soldr-core/src/core/tools/git/repository.rs"
    ));
    assert!(filename_is_in_scope(
        "crates/soldr-core/src/core/tools/git/fixture.rs"
    ));
    assert!(filename_is_in_scope(
        "crates/soldr-core/src/core/tools/cargo/mod.rs"
    ));
}
