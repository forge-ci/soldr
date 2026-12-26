use rustc_errors::DiagDecorator;
use rustc_hir::def::Res;
use rustc_hir::{BinOpKind, Expr, ExprKind};
use rustc_lint::{LateContext, LintContext};

use crate::late_pass::{path_ends_with, ExprCtx};

dylint_linting::declare_lint! {
    /// ### What it does
    ///
    /// Rejects direct comparisons (`==`, `!=`, `match`, or string-matching
    /// method calls) against `std::env::consts::OS` or `std::env::consts::ARCH`
    /// in production code outside `soldr-platform` host facts (soldr#5420).
    ///
    /// ### Why is this bad?
    ///
    /// String comparisons against `"windows"`, `"macos"`, `"linux"`, `"x86_64"`,
    /// or `"aarch64"` bypass exhaustiveness checking and duplicate the typed
    /// host-facts facade in `soldr-platform`.
    ///
    /// ### Known good pattern
    ///
    /// Match on `soldr_platform::host::facts::os()` (`HostOs`) and
    /// `soldr_platform::host::facts::arch()` (`HostArch`), or use
    /// `soldr_core::core::TargetTriple::host()`.
    pub BAN_RAW_STD_ENV_CONSTS_CMP,
    Deny,
    "use soldr_platform::host::facts::{HostOs, HostArch} instead of comparing std::env::consts::OS/ARCH"
}

const BOUNDARY_SUFFIXES: &[&str] = &[
    "crates/soldr-core/src/core/target_triple.rs",
    "crates/soldr-platform/src/platform_linux/host/facts.rs",
    "crates/soldr-platform/src/platform_macos/host/facts.rs",
    "crates/soldr-platform/src/platform_win/host/facts.rs",
];

pub(crate) fn check_expr(ctx: &ExprCtx<'_, '_>) {
    if ctx.is_test_crate || !filename_is_in_scope(&ctx.file) {
        return;
    }
    match ctx.expr.kind {
        ExprKind::Binary(op, lhs, rhs) if matches!(op.node, BinOpKind::Eq | BinOpKind::Ne) => {
            if let Some(which) = const_name(ctx.cx, lhs).or_else(|| const_name(ctx.cx, rhs)) {
                emit(ctx.cx, ctx.expr.span, which);
            }
        }
        ExprKind::Match(scrutinee, _, _) => {
            if let Some(which) = expr_contains_env_const(ctx.cx, scrutinee) {
                emit(ctx.cx, ctx.expr.span, which);
            }
        }
        ExprKind::MethodCall(seg, recv, _, _)
            if matches!(
                seg.ident.name.as_str(),
                "eq_ignore_ascii_case" | "contains" | "starts_with" | "ends_with"
            ) =>
        {
            if let Some(which) = const_name(ctx.cx, recv) {
                emit(ctx.cx, ctx.expr.span, which);
            }
        }
        _ => {}
    }
}

fn expr_contains_env_const(cx: &LateContext<'_>, expr: &Expr<'_>) -> Option<&'static str> {
    let expr = expr.peel_drop_temps();
    if let Some(which) = const_name(cx, expr) {
        return Some(which);
    }
    match expr.kind {
        ExprKind::Tup(elems) => elems
            .iter()
            .find_map(|elem| expr_contains_env_const(cx, elem)),
        ExprKind::AddrOf(_, _, inner) => expr_contains_env_const(cx, inner),
        _ => None,
    }
}

fn const_name(cx: &LateContext<'_>, expr: &Expr<'_>) -> Option<&'static str> {
    let expr = expr.peel_drop_temps();
    match expr.kind {
        ExprKind::AddrOf(_, _, inner) => const_name(cx, inner),
        ExprKind::Path(qpath) => {
            let Res::Def(_, def_id) = cx.qpath_res(&qpath, expr.hir_id) else {
                return None;
            };
            let path = cx.get_def_path(def_id);
            if path_ends_with(&path, &["env", "consts", "OS"]) {
                Some("std::env::consts::OS")
            } else if path_ends_with(&path, &["env", "consts", "ARCH"]) {
                Some("std::env::consts::ARCH")
            } else {
                None
            }
        }
        _ => None,
    }
}

fn emit(cx: &LateContext<'_>, span: rustc_span::Span, which: &'static str) {
    let message = format!(
        "raw string comparison against `{which}` bypasses typed host facts; \
         use `soldr_platform::host::facts::{{os, arch, HostOs, HostArch}}` (soldr#5420)"
    );
    cx.opt_span_lint(
        BAN_RAW_STD_ENV_CONSTS_CMP,
        Some(span),
        DiagDecorator(move |diag| {
            diag.primary_message(message);
        }),
    );
}

fn filename_is_in_scope(normalized: &str) -> bool {
    if normalized.starts_with("ui/") || normalized.contains("/ui/") {
        return true;
    }
    let in_crates_src = (normalized.contains("/crates/") || normalized.starts_with("crates/"))
        && normalized.contains("/src/");
    if !in_crates_src {
        return false;
    }
    if BOUNDARY_SUFFIXES
        .iter()
        .any(|suffix| normalized == *suffix || normalized.ends_with(&format!("/{suffix}")))
    {
        return false;
    }
    let is_test_file = normalized.ends_with("_tests.rs")
        || normalized.ends_with("_test.rs")
        || normalized.ends_with("/tests.rs")
        || normalized.contains("/tests/");
    !is_test_file
}

#[test]
fn ui() {
    crate::test_ui("ban_raw_std_env_consts_cmp");
}
