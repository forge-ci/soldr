use rustc_errors::DiagDecorator;
use rustc_hir::{Item, ItemKind};
use rustc_lint::{LateContext, LintContext};
use rustc_span::symbol::Symbol;

use crate::late_pass::{normalized_filename, path_ends_with, ExprCtx};

dylint_linting::declare_lint! {
    /// ### What it does
    ///
    /// Rejects production child-process execution in Soldr's daemon crate
    /// unless it goes through `running-process`.
    ///
    /// Constructing and configuring `std::process::Command` remains allowed.
    /// Executing it directly, setting Windows creation flags, or calling raw
    /// platform process-creation APIs does not.
    pub BAN_RAW_PROCESS_CREATION,
    Deny,
    "require running-process as the daemon process-creation boundary"
}

const BANNED_METHOD_SUFFIXES: &[&[&str]] = &[
    &["std", "process", "Command", "spawn"],
    &["std", "process", "Command", "output"],
    &["std", "process", "Command", "status"],
    &["tokio", "process", "Command", "spawn"],
    &["tokio", "process", "Command", "output"],
    &["tokio", "process", "Command", "status"],
];

const RAW_PROCESS_FUNCTIONS: &[&str] = &[
    "CreateProcessA",
    "CreateProcessW",
    "CreateProcessAsUserA",
    "CreateProcessAsUserW",
    "CreateProcessWithLogonW",
    "CreateProcessWithTokenW",
    "posix_spawn",
    "posix_spawnp",
    "fork",
    "vfork",
    "execv",
    "execve",
    "execvp",
    "execvpe",
    "execl",
    "execlp",
    "execle",
];

/// Method calls and resolved paths. Associated functions can be invoked with
/// UFCS or stored as function items; resolved paths cover both forms, while
/// a Call-only matcher can be bypassed mechanically.
pub(crate) fn check_expr(ctx: &ExprCtx<'_, '_>) {
    if !filename_is_in_scope(&ctx.file) {
        return;
    }
    let Some(path) = ctx.def_path() else {
        return;
    };
    check_resolved_path(ctx.cx, ctx.expr.span, path);
}

/// A raw process-creation function declared in an `extern` block.
pub(crate) fn check_item<'tcx>(cx: &LateContext<'tcx>, item: &'tcx Item<'tcx>) {
    let ItemKind::ForeignMod { items, .. } = item.kind else {
        return;
    };
    if !filename_is_in_scope(&normalized_filename(cx, item.span)) {
        return;
    }
    let declared: Vec<Symbol> = items
        .iter()
        .map(|id| cx.tcx.hir_foreign_item(*id).ident.name)
        .collect();
    if let Some(name) = RAW_PROCESS_FUNCTIONS
        .iter()
        .find(|name| declared.iter().any(|symbol| symbol.as_str() == **name))
    {
        emit_raw_platform(cx, item.span, name);
    }
}

fn check_resolved_path(cx: &LateContext<'_>, span: rustc_span::Span, path: &[Symbol]) {
    if let Some(banned) = BANNED_METHOD_SUFFIXES
        .iter()
        .find(|banned| path_ends_with(path, banned))
    {
        emit(
            cx,
            span,
            format!(
                "`{}` bypasses running-process; configure the command, then execute it with \
                 `running_process::spawn` or `running_process::spawn_daemon*`",
                banned.join("::")
            ),
        );
        return;
    }

    if path.last().map(|symbol| symbol.as_str()) == Some("creation_flags") {
        emit(
            cx,
            span,
            "`CommandExt::creation_flags` duplicates running-process's Windows console and \
             containment policy; remove the flag and execute through running-process"
                .to_string(),
        );
        return;
    }

    let Some(name) = path.last().map(Symbol::as_str) else {
        return;
    };
    if RAW_PROCESS_FUNCTIONS.contains(&name) {
        emit_raw_platform(cx, span, name);
    }
}

fn emit_raw_platform(cx: &LateContext<'_>, span: rustc_span::Span, name: &str) {
    emit(
        cx,
        span,
        format!(
            "raw platform process API `{name}` bypasses running-process; remove the declaration or \
             call and use `running_process::spawn` or `running_process::spawn_daemon*`"
        ),
    );
}

fn emit(cx: &LateContext<'_>, span: rustc_span::Span, message: String) {
    cx.opt_span_lint(
        BAN_RAW_PROCESS_CREATION,
        Some(span),
        DiagDecorator(move |diag| {
            diag.primary_message(message);
        }),
    );
}

fn filename_is_in_scope(normalized: &str) -> bool {
    let is_ui_fixture = normalized.starts_with("ui/") || normalized.contains("/ui/");
    let is_daemon_source = normalized.contains("/crates/soldr-daemon/src/")
        || normalized.starts_with("crates/soldr-daemon/src/");
    let is_test_fixture = is_daemon_source && normalized.contains("/tests/");
    is_ui_fixture || (is_daemon_source && !is_test_fixture)
}

/// soldr#5365: workspace sources reach the lint as workspace-relative paths,
/// so the daemon's `tests/` folders must be exempt in that form too.
#[test]
fn daemon_test_folders_are_exempt_for_relative_and_absolute_paths() {
    for root in ["", "/work/soldr/"] {
        let test =
            format!("{root}crates/soldr-daemon/src/daemon/lifecycle/tests/signal_targets.rs");
        assert!(!filename_is_in_scope(&test), "{test}");
        let production = format!("{root}crates/soldr-daemon/src/daemon/lifecycle/mod.rs");
        assert!(filename_is_in_scope(&production), "{production}");
    }
}

#[test]
fn ui() {
    crate::test_ui("ban_raw_process_creation");
}
