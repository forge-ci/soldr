use rustc_ast::LitKind;
use rustc_errors::DiagDecorator;
use rustc_hir::def::Res;
use rustc_hir::{Expr, ExprKind};
use rustc_lint::{LateContext, LintContext};
use rustc_span::symbol::Symbol;

use crate::late_pass::{path_ends_with, ExprCtx};

dylint_linting::declare_lint! {
    /// ### What it does
    ///
    /// Rejects direct mutation of `RUSTC_WRAPPER`, `SOLDR_EFFECTIVE_RUSTC_WRAPPER`,
    /// or `SOLDR_EFFECTIVE_RUSTC_WRAPPER_ORIGIN` on a child command outside
    /// `crates/soldr-core/src/core/wrapper_identity.rs` (soldr#5133).
    ///
    /// ### Why is this bad?
    ///
    /// Clearing or changing `RUSTC_WRAPPER` without updating its private mirror
    /// (`SOLDR_EFFECTIVE_RUSTC_WRAPPER` + `SOLDR_EFFECTIVE_RUSTC_WRAPPER_ORIGIN`)
    /// trips Soldr's wrapper-coherence guard (`soldr#2545`) or silently invalidates
    /// warm Cargo fingerprints.
    ///
    /// ### Known good pattern
    ///
    /// Construct child commands with `ManagedCommand::new(program, ChildEnvPolicy::...)`
    /// or call `wrapper_identity::{set_owned_rustc_wrapper, remove_owned_rustc_wrapper,
    /// pin_caller_bare_soldr_wrapper}`.
    pub BAN_DIRECT_RUSTC_WRAPPER_ENV_MUTATION,
    Deny,
    "seal RUSTC_WRAPPER and SOLDR_EFFECTIVE_RUSTC_WRAPPER* mutations behind wrapper_identity"
}

const SEALED_ENV_VARIANTS: &[&str] = &[
    "RustcWrapper",
    "SoldrEffectiveRustcWrapper",
    "SoldrEffectiveRustcWrapperOrigin",
];

const SEALED_ENV_STRINGS: &[&str] = &[
    "RUSTC_WRAPPER",
    "SOLDR_EFFECTIVE_RUSTC_WRAPPER",
    "SOLDR_EFFECTIVE_RUSTC_WRAPPER_ORIGIN",
];

const ENV_MUTATION_METHODS: &[&[&str]] = &[
    &["CommandEnvExt", "env_key"],
    &["CommandEnvExt", "env_remove_key"],
    &["ManagedCommand", "env_key"],
    &["ManagedCommand", "env_remove_key"],
    &["Command", "env"],
    &["Command", "env_remove"],
];

pub(crate) fn check_expr(ctx: &ExprCtx<'_, '_>) {
    if ctx.is_test_crate || !filename_is_in_scope(&ctx.file) {
        return;
    }
    match ctx.expr.kind {
        ExprKind::MethodCall(_seg, _recv, args, _) => {
            let Some(path) = ctx.def_path() else {
                return;
            };
            if !is_env_mutation_path(path) {
                return;
            }
            if let Some(first_arg) = args.first() {
                if let Some(key_name) = sealed_key_arg(ctx.cx, first_arg) {
                    emit(ctx.cx, ctx.expr.span, key_name);
                }
            }
        }
        ExprKind::Call(callee, args) => {
            let ExprKind::Path(qpath) = callee.kind else {
                return;
            };
            let Res::Def(_, def_id) = ctx.cx.qpath_res(&qpath, callee.hir_id) else {
                return;
            };
            let def_path = ctx.cx.get_def_path(def_id);
            if !is_env_mutation_path(&def_path) {
                return;
            }
            // UFCS form takes `(command, key, [value])`, so inspect arg[1].
            if let Some(key_arg) = args.get(1) {
                if let Some(key_name) = sealed_key_arg(ctx.cx, key_arg) {
                    emit(ctx.cx, ctx.expr.span, key_name);
                }
            }
        }
        _ => {}
    }
}

fn is_env_mutation_path(path: &[Symbol]) -> bool {
    ENV_MUTATION_METHODS
        .iter()
        .any(|suffix| path_ends_with(path, suffix))
}

const SEALED_ENV_CONSTS: &[&str] = &["EFFECTIVE_WRAPPER_ENV", "EFFECTIVE_WRAPPER_ORIGIN_ENV"];

fn sealed_key_arg(cx: &LateContext<'_>, expr: &Expr<'_>) -> Option<&'static str> {
    let expr = expr.peel_drop_temps();
    match expr.kind {
        ExprKind::AddrOf(_, _, inner) => sealed_key_arg(cx, inner),
        ExprKind::Path(qpath) => {
            let Res::Def(_, def_id) = cx.qpath_res(&qpath, expr.hir_id) else {
                return None;
            };
            let def_path = cx.get_def_path(def_id);
            let last = def_path.last()?.as_str();
            if let Some(const_name) = SEALED_ENV_CONSTS.iter().copied().find(|c| *c == last) {
                return Some(const_name);
            }
            let parent = def_path.get(def_path.len().checked_sub(2)?)?.as_str();
            if parent == "EnvKey" {
                SEALED_ENV_VARIANTS
                    .iter()
                    .copied()
                    .find(|candidate| *candidate == last)
            } else {
                None
            }
        }
        ExprKind::MethodCall(seg, recv, [], _) if seg.ident.as_str() == "name" => {
            sealed_key_arg(cx, recv)
        }
        ExprKind::Call(callee, [inner]) => {
            let ExprKind::Path(qpath) = callee.kind else {
                return None;
            };
            let Res::Def(_, def_id) = cx.qpath_res(&qpath, callee.hir_id) else {
                return None;
            };
            let def_path = cx.get_def_path(def_id);
            if path_ends_with(&def_path, &["OsStr", "new"]) {
                sealed_key_arg(cx, inner)
            } else {
                None
            }
        }
        ExprKind::Lit(lit) => {
            if let LitKind::Str(sym, _) = lit.node {
                let text = sym.as_str();
                SEALED_ENV_STRINGS
                    .iter()
                    .copied()
                    .find(|candidate| *candidate == text)
            } else {
                None
            }
        }
        _ => None,
    }
}

fn emit(cx: &LateContext<'_>, span: rustc_span::Span, key_name: &str) {
    let message = format!(
        "direct mutation of `{key_name}` bypasses the sealed wrapper identity mirror; \
         use `ManagedCommand::new(..., ChildEnvPolicy::...)` or \
         `wrapper_identity::{{set_owned_rustc_wrapper, remove_owned_rustc_wrapper}}` (soldr#5133)"
    );
    cx.opt_span_lint(
        BAN_DIRECT_RUSTC_WRAPPER_ENV_MUTATION,
        Some(span),
        DiagDecorator(move |diag| {
            diag.primary_message(message);
        }),
    );
}

fn filename_is_in_scope(normalized: &str) -> bool {
    let is_ui_fixture = normalized.starts_with("ui/") || normalized.contains("/ui/");
    if is_ui_fixture {
        return true;
    }
    let in_crates_src = normalized.contains("/crates/") && normalized.contains("/src/");
    let in_crates_src_rel = normalized.starts_with("crates/") && normalized.contains("/src/");
    if !(in_crates_src || in_crates_src_rel) {
        return false;
    }
    if normalized.ends_with("crates/soldr-core/src/core/wrapper_identity.rs") {
        return false;
    }
    let is_test_file = normalized.ends_with("_tests.rs")
        || normalized.ends_with("/tests.rs")
        || normalized.contains("/tests/");
    !is_test_file
}

#[test]
fn ui() {
    crate::test_ui("ban_direct_rustc_wrapper_env_mutation");
}
