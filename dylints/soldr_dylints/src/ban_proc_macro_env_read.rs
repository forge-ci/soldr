use rustc_ast::LitKind;
use rustc_errors::DiagDecorator;
use rustc_hir::{Expr, ExprKind, Node};
use rustc_lint::LintContext;
use rustc_span::symbol::Symbol;
use rustc_structures::CrateType;

use crate::late_pass::ExprCtx;

crate::declare_lint! {
    /// ### What it does
    ///
    /// In a proc-macro crate, rejects `std::env::{var, var_os, vars, vars_os}`
    /// unless the call names a variable from `proc_macro_env_approved.txt`
    /// with a string literal.
    ///
    /// ### Why is this bad?
    ///
    /// A proc macro runs inside the compiler. rustc does not see these reads,
    /// so a compile cache cannot know the result depends on the variable and
    /// may return a wrong one (forge-ci/zccache#1806).
    ///
    /// ### Known limits
    ///
    /// Dylint checks only our own crates, never downloaded macros. A helper
    /// library called by a macro is not a proc-macro crate, so it is not
    /// checked; nor is a macro crate's own `--test` build. See
    /// `docs/ban_proc_macro_env_read.md`.
    ///
    /// ### Known good pattern
    ///
    /// Take the value as macro input.
    pub BAN_PROC_MACRO_ENV_READ,
    Deny,
    "proc macros must not read environment variables the compile cache cannot see",
    report_in_external_macro
}

/// The approved names; `NAME*` is a prefix. This file is the only list.
const APPROVED: &str = include_str!("proc_macro_env_approved.txt");

#[derive(Clone, Copy)]
enum EnvReader {
    /// `var` / `var_os`: reads the one variable it is given.
    One,
    /// `vars` / `vars_os`: reads the whole environment.
    All,
}

pub(crate) fn check_expr(ctx: &ExprCtx<'_, '_>) {
    // Matching the path, not the call, also catches function references.
    if !matches!(ctx.expr.kind, ExprKind::Path(..))
        || !ctx.cx.tcx.crate_types().contains(&CrateType::ProcMacro)
    {
        return;
    }
    let Some((reader, function)) = ctx.def_path().and_then(env_reader) else {
        return;
    };
    let call = enclosing_call(ctx);
    let problem = match (reader, call) {
        (EnvReader::All, _) => format!("`std::env::{function}` reads every variable"),
        (EnvReader::One, None) => {
            format!("`std::env::{function}` used as a value hides which variable is read")
        }
        (EnvReader::One, Some((_, arguments))) => match arguments.first().and_then(literal) {
            None => format!("`std::env::{function}` is given a name that is not a string literal"),
            Some(name) if is_approved(name.as_str()) => return,
            Some(name) => format!("`{name}` is not an approved variable"),
        },
    };
    let span = call.map_or(ctx.expr.span, |(call, _)| call.span);
    ctx.cx.opt_span_lint(
        BAN_PROC_MACRO_ENV_READ,
        Some(span),
        DiagDecorator(move |diag| {
            diag.primary_message(format!(
                "undeclared environment read in a proc macro: {problem}"
            ));
            diag.note(
                "a proc macro runs inside the compiler, where rustc cannot see this read, \
                 so a cached result can be wrong (forge-ci/zccache#1806)",
            );
            diag.help(
                "take the value as macro input, or get the name approved in \
                 dylints/soldr_dylints/src/proc_macro_env_approved.txt",
            );
        }),
    );
}

fn env_reader(path: &[Symbol]) -> Option<(EnvReader, &'static str)> {
    let [krate, module, function] = path else {
        return None;
    };
    if krate.as_str() != "std" || module.as_str() != "env" {
        return None;
    }
    match function.as_str() {
        "var" => Some((EnvReader::One, "var")),
        "var_os" => Some((EnvReader::One, "var_os")),
        "vars" => Some((EnvReader::All, "vars")),
        "vars_os" => Some((EnvReader::All, "vars_os")),
        _ => None,
    }
}

/// The call whose callee is this expression, with its arguments.
fn enclosing_call<'tcx>(ctx: &ExprCtx<'_, 'tcx>) -> Option<(&'tcx Expr<'tcx>, &'tcx [Expr<'tcx>])> {
    let Node::Expr(parent) = ctx.cx.tcx.parent_hir_node(ctx.expr.hir_id) else {
        return None;
    };
    match parent.kind {
        ExprKind::Call(callee, arguments) if callee.hir_id == ctx.expr.hir_id => {
            Some((parent, arguments))
        }
        _ => None,
    }
}

fn literal(argument: &Expr<'_>) -> Option<Symbol> {
    match argument.kind {
        ExprKind::Lit(literal) => match literal.node {
            LitKind::Str(name, _) => Some(name),
            _ => None,
        },
        _ => None,
    }
}

fn is_approved(name: &str) -> bool {
    APPROVED
        .lines()
        .map(str::trim)
        .filter(|entry| !entry.is_empty() && !entry.starts_with('#'))
        .any(|entry| match entry.strip_suffix('*') {
            Some(prefix) => name.starts_with(prefix),
            None => name == entry,
        })
}

#[test]
fn ui() {
    crate::test_ui("ban_proc_macro_env_read");
}

#[test]
fn approves_listed_names_only() {
    for name in [
        "CARGO_PKG_NAME",
        "CARGO_CRATE_NAME",
        "CARGO_BIN_NAME",
        "CARGO_PRIMARY_PACKAGE",
    ] {
        assert!(is_approved(name), "{name}");
    }
    for name in [
        "",
        "#",
        "CARGO_PKG",
        "CARGO_BIN_NAME_X",
        "CARGO_MANIFEST_DIR",
        "MY_SETTING",
    ] {
        assert!(!is_approved(name), "{name}");
    }
}
