use rustc_ast::LitKind;
use rustc_errors::DiagDecorator;
use rustc_hir::{BinOpKind, Expr, ExprKind, Pat, PatExprKind, PatKind};
use rustc_lint::{LateContext, LintContext};

use crate::late_pass::ExprCtx;

dylint_linting::declare_lint! {
    /// ### What it does
    ///
    /// Rejects raw target-triple string matching (`.contains`, `.starts_with`,
    /// `.ends_with`, `.eq_ignore_ascii_case`, `==`, `!=`, or `match` arms
    /// against known target-triple tokens/literals) in production code outside
    /// `soldr-core`'s `TargetTriple` parser (soldr#5420).
    ///
    /// ### Why is this bad?
    ///
    /// Ad-hoc substring checks on target triples silently misclassify ABI
    /// variants (`-gnullvm`, `-gnux32`) and duplicate platform knowledge across
    /// crates instead of parsing once at the edge.
    ///
    /// ### Known good pattern
    ///
    /// Parse at the boundary into `soldr_core::core::TargetTriple` and use its
    /// typed predicates (`.is_windows_msvc()`, `.is_linux_musl()`, `.is_darwin()`,
    /// `.is_aarch64()`, `.exe_suffix()`, etc.).
    pub BAN_RAW_TARGET_TRIPLE_STRING_OPS,
    Deny,
    "use soldr_core::core::TargetTriple predicates instead of raw target-triple string ops"
}

const TARGET_TRIPLE_LITERALS: &[&str] = &[
    "x86_64-pc-windows-msvc",
    "aarch64-pc-windows-msvc",
    "x86_64-pc-windows-gnu",
    "aarch64-pc-windows-gnu",
    "x86_64-apple-darwin",
    "aarch64-apple-darwin",
    "x86_64-unknown-linux-gnu",
    "aarch64-unknown-linux-gnu",
    "x86_64-unknown-linux-musl",
    "aarch64-unknown-linux-musl",
];

const TARGET_TRIPLE_SUBSTRINGS: &[&str] = &[
    "pc-windows-msvc",
    "pc-windows-gnu",
    "-pc-windows-",
    "-windows-msvc",
    "-windows-gnu",
    "apple-darwin",
    "unknown-linux-gnu",
    "unknown-linux-musl",
    "-unknown-linux-",
    "-linux-gnu",
    "-linux-musl",
    "x86_64-pc-windows",
    "aarch64-pc-windows",
    "x86_64-apple-darwin",
    "aarch64-apple-darwin",
    "x86_64-unknown-linux",
    "aarch64-unknown-linux",
];

const ARCH_PREFIXES: &[&str] = &["x86_64-", "aarch64-", "x86_64", "aarch64"];

const BOUNDARY_SUFFIXES: &[&str] = &[
    "crates/soldr-core/src/core/target_triple.rs",
    "crates/soldr-core/src/core/canonical_targets.rs",
    "crates/soldr-platform/src/platform_linux/host/facts.rs",
    "crates/soldr-platform/src/platform_macos/host/facts.rs",
    "crates/soldr-platform/src/platform_win/host/facts.rs",
];

pub(crate) fn check_expr(ctx: &ExprCtx<'_, '_>) {
    if ctx.is_test_crate || !filename_is_in_scope(&ctx.file) {
        return;
    }
    match ctx.expr.kind {
        ExprKind::MethodCall(seg, _recv, args, _) => {
            let method = seg.ident.name.as_str();
            if !matches!(
                method,
                "contains" | "starts_with" | "ends_with" | "eq_ignore_ascii_case"
            ) {
                return;
            }
            let Some(arg) = args.first() else {
                return;
            };
            let Some(text) = str_literal(arg) else {
                return;
            };
            if is_banned_method_pattern(method, &text) {
                emit(ctx.cx, ctx.expr.span, &text);
            }
        }
        ExprKind::Binary(op, lhs, rhs) if matches!(op.node, BinOpKind::Eq | BinOpKind::Ne) => {
            for side in [lhs, rhs] {
                if let Some(text) = str_literal(side) {
                    if is_target_triple_literal(&text) {
                        emit(ctx.cx, ctx.expr.span, &text);
                        return;
                    }
                }
            }
        }
        ExprKind::Match(_scrutinee, arms, _) => {
            for arm in arms {
                check_pat(ctx.cx, arm.pat);
            }
        }
        _ => {}
    }
}

fn check_pat(cx: &LateContext<'_>, pat: &Pat<'_>) {
    match pat.kind {
        PatKind::Expr(pat_expr) => {
            if let PatExprKind::Lit { lit, .. } = pat_expr.kind {
                if let LitKind::Str(sym, _) = lit.node {
                    let text = sym.as_str();
                    if is_target_triple_literal(text) {
                        emit(cx, pat.span, text);
                    }
                }
            }
        }
        PatKind::Or(pats) | PatKind::Tuple(pats, _) => {
            for sub in pats {
                check_pat(cx, sub);
            }
        }
        PatKind::Ref(sub, _, _) => check_pat(cx, sub),
        PatKind::Binding(_, _, _, Some(sub)) => check_pat(cx, sub),
        _ => {}
    }
}

fn str_literal(expr: &Expr<'_>) -> Option<String> {
    let expr = expr.peel_drop_temps();
    match expr.kind {
        ExprKind::AddrOf(_, _, inner) => str_literal(inner),
        ExprKind::Lit(lit) => match lit.node {
            LitKind::Str(sym, _) => Some(sym.as_str().to_owned()),
            _ => None,
        },
        _ => None,
    }
}

fn is_target_triple_literal(text: &str) -> bool {
    TARGET_TRIPLE_LITERALS.contains(&text)
}

fn is_banned_method_pattern(method: &str, text: &str) -> bool {
    if is_target_triple_literal(text) {
        return true;
    }
    if TARGET_TRIPLE_SUBSTRINGS
        .iter()
        .any(|needle| text.contains(needle))
    {
        return true;
    }
    method == "starts_with" && ARCH_PREFIXES.contains(&text)
}

fn emit(cx: &LateContext<'_>, span: rustc_span::Span, literal: &str) {
    let message = format!(
        "raw target-triple string check `{literal:?}` bypasses `TargetTriple`; \
         parse once at the edge with `soldr_core::core::TargetTriple::from_triple` \
         and use typed predicates (soldr#5420)"
    );
    cx.opt_span_lint(
        BAN_RAW_TARGET_TRIPLE_STRING_OPS,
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
    crate::test_ui("ban_raw_target_triple_string_ops");
}
