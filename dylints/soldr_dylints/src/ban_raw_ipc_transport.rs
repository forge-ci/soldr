use rustc_errors::DiagDecorator;
use rustc_lint::LintContext;

use crate::late_pass::ExprCtx;

dylint_linting::declare_lint! {
    /// ### What it does
    ///
    /// Rejects raw local-socket and named-pipe constructors outside Soldr's
    /// blessed IPC transport adapters.
    pub BAN_RAW_IPC_TRANSPORT,
    Deny,
    "require Soldr IPC construction to use blessed internal transport adapters"
}

pub(crate) fn check_expr(ctx: &ExprCtx<'_, '_>) {
    if !filename_is_in_scope(&ctx.file) || filename_is_blessed_adapter(&ctx.file) {
        return;
    }
    let Some(def_path) = ctx.def_path() else {
        return;
    };
    let path = def_path
        .iter()
        .map(|symbol| symbol.as_str().to_string())
        .collect::<Vec<_>>();
    let Some(api) = raw_ipc_api(&path) else {
        return;
    };

    ctx.cx.opt_span_lint(
        BAN_RAW_IPC_TRANSPORT,
        Some(ctx.expr.span),
        DiagDecorator(move |diag| {
            diag.primary_message(format!(
                "raw IPC constructor `{api}` bypasses Soldr's blessed transport boundary; call the platform-neutral internal IPC facade"
            ));
        }),
    );
}

fn raw_ipc_api(path: &[String]) -> Option<String> {
    let method = path.last()?.as_str();
    let has = |part: &str| path.iter().any(|item| item == part);

    let raw = (has("interprocess")
        && (((has("ListenerOptions") || has("ConnectOptions")) && method == "new")
            || (has("Stream") && method == "connect")
            || (has("DuplexPipeStream")
                && matches!(method, "connect" | "connect_by_path_with_wait_mode"))))
        || (has("std")
            && (has("UnixListener") || has("UnixStream") || has("UnixDatagram"))
            && matches!(method, "bind" | "connect"))
        || (has("tokio")
            && ((has("UnixListener") || has("UnixStream") || has("UnixDatagram"))
                && matches!(method, "bind" | "connect")
                || (has("ServerOptions") || has("ClientOptions")) && method == "new"));
    raw.then(|| path.join("::"))
}

fn filename_is_in_scope(filename: &str) -> bool {
    let filename = filename.replace('\\', "/");
    if filename.starts_with("ui/") || filename.contains("/ui/") {
        return true;
    }
    let is_production = (filename.contains("/crates/soldr-")
        || filename.starts_with("crates/soldr-"))
        && filename.contains("/src/");
    let is_test = filename.ends_with("/tests.rs") || filename.contains("/tests/");
    is_production && !is_test
}

fn filename_is_blessed_adapter(filename: &str) -> bool {
    let filename = filename.replace('\\', "/");
    let filename = format!("/{}", filename.trim_start_matches('/'));
    [
        "/crates/soldr-platform/src/platform_win/ipc/",
        "/crates/soldr-platform/src/platform_linux/ipc/",
        "/crates/soldr-platform/src/platform_macos/ipc/",
    ]
    .iter()
    .any(|directory| filename.contains(directory))
}

#[test]
fn ui() {
    crate::test_ui("ban_raw_ipc_transport");
}

#[test]
fn classifies_supported_raw_constructor_families() {
    for path in [
        vec!["interprocess", "ListenerOptions", "new"],
        vec!["interprocess", "ConnectOptions", "new"],
        vec!["interprocess", "Stream", "connect"],
        vec!["interprocess", "DuplexPipeStream", "connect"],
        vec![
            "interprocess",
            "DuplexPipeStream",
            "connect_by_path_with_wait_mode",
        ],
        vec!["std", "UnixListener", "bind"],
        vec!["std", "UnixStream", "connect"],
        vec!["std", "UnixDatagram", "bind"],
        vec!["tokio", "UnixListener", "bind"],
        vec!["tokio", "UnixStream", "connect"],
        vec!["tokio", "UnixDatagram", "connect"],
        vec!["tokio", "ServerOptions", "new"],
        vec!["tokio", "ClientOptions", "new"],
    ] {
        let path = path.into_iter().map(str::to_owned).collect::<Vec<_>>();
        assert!(raw_ipc_api(&path).is_some(), "missed {path:?}");
    }
}

#[test]
fn blessed_adapter_scope_is_exact() {
    assert!(filename_is_in_scope(
        "/repo/crates/soldr-cache/src/future_ipc.rs"
    ));
    assert!(filename_is_blessed_adapter(
        "/repo/crates/soldr-platform/src/platform_linux/ipc/connect.rs"
    ));
    assert!(filename_is_blessed_adapter(
        "crates/soldr-platform/src/platform_macos/ipc/listener.rs"
    ));
    assert!(filename_is_blessed_adapter(
        "/repo/crates/soldr-platform/src/platform_win/ipc/control.rs"
    ));
    assert!(filename_is_blessed_adapter(
        r"crates\soldr-platform\src\platform_win\ipc\broker.rs"
    ));
    assert!(!filename_is_blessed_adapter(
        "/repo/crates/soldr-platform/src/platform_linux/process/inspect.rs"
    ));
    assert!(!filename_is_blessed_adapter(
        "/repo/crates/soldr-daemon/src/daemon/session_endpoint.rs"
    ));
}
