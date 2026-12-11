use rustc_errors::DiagDecorator;
use rustc_lint::LintContext;

use crate::late_pass::ExprCtx;

dylint_linting::declare_lint! {
    /// ### What it does
    ///
    /// Rejects direct conversion of local-socket display paths into
    /// `interprocess` names in Soldr production code. All bind and dial paths
    /// must share running-process's canonical conversion boundary so Windows
    /// `\\.\pipe\...` paths cannot acquire the namespace prefix twice.
    pub BAN_RAW_LOCAL_SOCKET_NAME,
    Deny,
    "require the canonical running-process local-socket name adapter"
}

pub(crate) fn check_expr(ctx: &ExprCtx<'_, '_>) {
    if !filename_is_in_scope(&ctx.file) {
        return;
    }
    let Some(path) = ctx.def_path() else {
        return;
    };
    let Some(method) = path.last().map(|symbol| symbol.as_str()) else {
        return;
    };
    if !matches!(method, "to_ns_name" | "to_fs_name")
        || !path.iter().any(|part| part.as_str() == "interprocess")
    {
        return;
    }

    ctx.cx.opt_span_lint(
        BAN_RAW_LOCAL_SOCKET_NAME,
        Some(ctx.expr.span),
        DiagDecorator(move |diag| {
            diag.primary_message(format!(
                "interprocess `{method}` can normalize an endpoint differently at bind and dial; use `running_process::broker::server::singleton_bind::wrap_socket_name`"
            ));
        }),
    );
}

fn filename_is_in_scope(filename: &str) -> bool {
    let filename = filename.replace('\\', "/");
    if filename.starts_with("ui/") || filename.contains("/ui/") {
        return true;
    }
    let is_soldr = filename.contains("/crates/soldr-cli/src/")
        || filename.starts_with("crates/soldr-cli/src/")
        || filename.contains("/crates/soldr-daemon/src/")
        || filename.starts_with("crates/soldr-daemon/src/");
    let is_test_module = filename.ends_with("/tests.rs") || filename.contains("/tests/");
    !is_test_module && is_soldr
}

#[test]
fn ui() {
    crate::test_ui("ban_raw_local_socket_name");
}

#[test]
fn scope_covers_soldr_production_but_not_test_fixtures() {
    assert!(filename_is_in_scope(
        "/src/crates/soldr-daemon/src/daemon/server.rs"
    ));
    assert!(!filename_is_in_scope(
        "/src/crates/soldr-daemon/src/daemon/tests.rs"
    ));
}
