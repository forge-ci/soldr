use rustc_errors::DiagDecorator;
use rustc_lint::LintContext;

use crate::late_pass::ExprCtx;

dylint_linting::declare_lint! {
    /// ### What it does
    ///
    /// Rejects direct HTTP transport operations in production soldr-fetch
    /// code. The `fetch::stream_download` / `fetch::segmented_download`
    /// boundary is the one blessed place that owns timeout policy, streaming,
    /// retry-compatible diagnostics, and hashing (see `is_boundary_file`).
    pub BAN_RAW_NETWORK_ACCESS,
    Deny,
    "require production fetch network I/O to use fetch::stream_download"
}

const BANNED_REQWEST_METHODS: &[&str] = &[
    "builder",
    "new",
    "get",
    "post",
    "put",
    "patch",
    "delete",
    "head",
    "request",
    "send",
    "execute",
    "text",
    "bytes",
    "chunk",
    "bytes_stream",
    "json",
];

const BANNED_KERNAL_HTTP_METHODS: &[&str] = &[
    "new",
    "with_protocol",
    "open_websocket",
    "get",
    "execute",
    "post_json",
    "read",
    "next_chunk",
    "into_json",
    "into_bytes",
];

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
    let transport = match path {
        [root, ..] if root.as_str() == "reqwest" && BANNED_REQWEST_METHODS.contains(&method) => {
            "reqwest"
        }
        [root, module, ..]
            if root.as_str() == "kernal_api"
                && module.as_str() == "http"
                && BANNED_KERNAL_HTTP_METHODS.contains(&method) =>
        {
            "kernal_api::http"
        }
        _ => return,
    };
    ctx.cx.opt_span_lint(
        BAN_RAW_NETWORK_ACCESS,
        Some(ctx.expr.span),
        DiagDecorator(move |diag| {
            diag.primary_message(format!(
                "{transport} `{method}` bypasses fetch::stream_download; use its control or asset request helpers"
            ));
        }),
    );
}

fn filename_is_in_scope(filename: &str) -> bool {
    if filename.starts_with("ui/") || filename.contains("/ui/") {
        return true;
    }
    let is_fetch_source = filename.contains("/crates/soldr-fetch/src/")
        || filename.starts_with("crates/soldr-fetch/src/");
    is_fetch_source && !is_boundary_file(filename)
}

/// The blessed fetch network boundary: the files that own timeout policy,
/// streaming, retry-compatible diagnostics, and hashing, and are therefore
/// allowed to call the HTTP client directly. Originally a single file; the segmented
/// downloader (soldr#2320) was extracted into its own module and test
/// helpers to stay under the per-file line ceiling (soldr#1966), so the
/// boundary now spans those files too. Matching on the path suffix keeps
/// both `/crates/.../fetch/x.rs` and a bare `fetch/x.rs` in scope.
fn is_boundary_file(filename: &str) -> bool {
    const BOUNDARY_SUFFIXES: &[&str] = &[
        "fetch/stream_download.rs",
        "fetch/stream_download/forge_http.rs",
        "fetch/segmented_download.rs",
        "fetch/segmented_download_tests.rs",
        "fetch/segmented_download_tests_extra.rs",
    ];
    BOUNDARY_SUFFIXES
        .iter()
        .any(|&suffix| filename.ends_with(suffix))
}

#[test]
fn ui() {
    crate::test_ui("ban_raw_network_access");
}
