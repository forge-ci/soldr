use rustc_errors::DiagDecorator;
use rustc_lint::LintContext;

use crate::late_pass::ExprCtx;

crate::declare_lint! {
    /// ### What it does
    ///
    /// Rejects direct HTTP client operations in the production code of every
    /// Soldr crate. The modules in `EXCEPTIONS` own timeout policy, streaming,
    /// typed failures and hashing. Everything else calls their helpers, so a
    /// retry loop outside them cannot hide why a request failed (soldr#6008).
    pub BAN_RAW_NETWORK_ACCESS,
    Deny,
    "require production network I/O to use fetch::stream_download"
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
    "with_resolver",
    "open_websocket",
    "get",
    "execute",
    "post_json",
    "read",
    "next_chunk",
    "into_json",
    "into_bytes",
];

/// The methods that only read a response.
const BODY_METHODS: &[&str] = &["read", "next_chunk", "into_json", "into_bytes"];

/// What a file may do with the HTTP client.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Permit {
    Nothing,
    /// Read a response body that a boundary module handed over.
    ReadBody,
    /// Build clients and send requests. Also code the lint does not cover.
    Client,
}

/// Exact module paths from the repository root, each with its reason.
const EXCEPTIONS: &[(&str, Permit)] = &[
    // The boundary: control requests and streamed asset requests.
    (
        "crates/soldr-fetch/src/fetch/stream_download.rs",
        Permit::Client,
    ),
    // The boundary for the Forge and remote build services.
    (
        "crates/soldr-fetch/src/fetch/stream_download/forge_http.rs",
        Permit::Client,
    ),
    // The boundary's Range downloader, split out for size (soldr#2320).
    (
        "crates/soldr-fetch/src/fetch/segmented_download.rs",
        Permit::Client,
    ),
    // Builds the proxy's client, which asks a given DNS server instead of the host's.
    (
        "crates/soldr-fetch/src/fetch/stream_download/proxy/host.rs",
        Permit::Client,
    ),
    // Authenticated snapshot transfers with their own size limits (soldr#4708).
    (
        "crates/soldr-fetch/src/fetch/snapshot_transfer.rs",
        Permit::Client,
    ),
    // Writes the artifact stream that `RemoteBuildHttpClient` returns.
    (
        "crates/soldr-cli/src/remote_build/artifacts.rs",
        Permit::ReadBody,
    ),
    // Parses the live build stream that `RemoteBuildHttpClient` returns.
    (
        "crates/soldr-cli/src/remote_build/control.rs",
        Permit::ReadBody,
    ),
];

pub(crate) fn check_expr(ctx: &ExprCtx<'_, '_>) {
    if ctx.is_test_crate {
        return;
    }
    let permit = permit_for(&ctx.file);
    if permit == Permit::Client {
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
    if permit == Permit::ReadBody && BODY_METHODS.contains(&method) {
        return;
    }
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

fn permit_for(filename: &str) -> Permit {
    if let Some(module) = production_module(filename) {
        let exception = EXCEPTIONS.iter().find(|(path, _)| *path == module);
        return exception.map_or(Permit::Nothing, |(_, permit)| *permit);
    }
    if filename.starts_with("ui/") || filename.contains("/ui/") {
        Permit::Nothing
    } else {
        Permit::Client
    }
}

/// `filename` from the repository root, if it is production code of a Soldr
/// crate. `tests/` and `examples/` directories are outside `src/`.
fn production_module(filename: &str) -> Option<&str> {
    let start = match filename.rfind("/crates/soldr-") {
        Some(slash) => slash + 1,
        None => filename.starts_with("crates/soldr-").then_some(0)?,
    };
    let module = &filename[start..];
    module.split('/').nth(2).filter(|part| *part == "src")?;
    Some(module)
}

#[test]
fn ui() {
    crate::test_ui("ban_raw_network_access");
}

#[test]
fn every_crate_is_in_scope_and_exceptions_match_the_whole_path() {
    for (filename, permit) in [
        (
            "/repo/crates/soldr-cli/src/cache/snapshot_remote.rs",
            Permit::Nothing,
        ),
        ("crates/soldr-daemon/src/daemon/server.rs", Permit::Nothing),
        (
            "/repo/crates/soldr-fetch/src/fetch/stream_download.rs",
            Permit::Client,
        ),
        // The same file name in another crate is not an exception.
        (
            "/repo/crates/soldr-cli/src/fetch/stream_download.rs",
            Permit::Nothing,
        ),
        (
            "/repo/crates/soldr-cli/src/remote_build/control.rs",
            Permit::ReadBody,
        ),
        ("/repo/crates/soldr-fetch/examples/bench.rs", Permit::Client),
        ("/repo/crates/soldr-cli/tests/fetch/main.rs", Permit::Client),
        ("/repo/_vender/kernal-api/src/http.rs", Permit::Client),
    ] {
        assert_eq!(permit_for(filename), permit, "{filename}");
    }
}

#[test]
fn every_exception_names_a_file_that_exists() {
    let root = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("../..");
    for (module, _) in EXCEPTIONS {
        let found = root.join(module).is_file();
        assert!(found, "remove the exception for {module}");
    }
}
