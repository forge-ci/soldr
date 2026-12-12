use rustc_errors::DiagDecorator;
use rustc_hir::def::Res;
use rustc_hir::{Expr, ExprKind, LetStmt, PatKind};
use rustc_lint::{LateContext, LateLintPass, LintContext};
use rustc_span::{symbol::Symbol, FileName, RemapPathScopeComponents};

dylint_linting::declare_lint! {
    /// ### What it does
    ///
    /// Rejects raw concurrency primitives that can wait without a bound --
    /// `std::sync::{Mutex, RwLock}` acquisition, `Condvar::wait`, and the
    /// `tokio::sync` / `parking_lot` lock equivalents -- outside Soldr's
    /// `soldr_platform::sync` boundary module.
    ///
    /// ### Why is this bad?
    ///
    /// A raw wait that never ends is invisible. On 2026-10-16 a lock guard
    /// held across a blocking child wait wedged the soldr daemon for half an
    /// hour while every build on the host stalled, and nothing named the
    /// culprit (soldr#3836). `soldr_platform::sync` offers two flavors: a
    /// critical section (`lock()` / `read()` / `write()`) whose every wait and
    /// hold is registered and aborts with the call sites once it exceeds the
    /// hold limit, and a timeout flavor (`lock_for` / `read_for` /
    /// `write_for`) that returns `LockTimeout`.
    pub BAN_RAW_SYNC_PRIMITIVE,
    Deny,
    "use soldr_platform::sync bounded-wait locks instead of raw concurrency primitives"
}

dylint_linting::declare_lint! {
    /// Rejects production rendezvous `Barrier` (`std::sync::Barrier`,
    /// `tokio::sync::Barrier`, `soldr_platform::wait::Barrier`) outside tests
    /// (`soldr#4768`, `RUST-037`). Cyclic barriers deadlock when any caller
    /// times out or a bounded pool oversubscribes; use monotonic joins or
    /// channel completion instead.
    pub BAN_PRODUCTION_BARRIER,
    Deny,
    "ban production rendezvous Barrier; use monotonic thread join or channel completion"
}

dylint_linting::declare_lint! {
    /// Rejects unstructured `rayon::ThreadPool::spawn`, `rayon::ThreadPool::spawn_fifo`,
    /// `rayon::spawn`, and `rayon::spawn_fifo` in production code (`soldr#4768`,
    /// `RUST-037`), preventing bounded-pool oversubscription deadlocks.
    pub BAN_BLOCKING_IN_RAYON,
    Deny,
    "ban unstructured rayon::ThreadPool::spawn and rayon::spawn in production code"
}

dylint_linting::declare_lint! {
    /// Rejects 24-hour `wait::LONG_CHILD` / `wait::WHOLE_COMMAND` budgets on
    /// internal synchronization waits (`join_for`, `recv_for`, `send_for`,
    /// `Barrier::wait_for`, `lock_exclusive_for`, `lock_shared_for`) (`soldr#4768`).
    pub BAN_LONG_CHILD_INTERNAL_SYNC,
    Deny,
    "ban LONG_CHILD / WHOLE_COMMAND (24 h) budgets on internal sync waits"
}

dylint_linting::declare_lint! {
    /// Rejects `let _ = soldr_platform::wait::*(...)` in production code
    /// (`soldr#4768`, `RUST-037`) so wait timeouts cannot be silently swallowed.
    pub BAN_DISCARDED_WAIT_RESULT,
    Deny,
    "do not discard bounded wait results with `let _ =`"
}

dylint_linting::declare_lint! {
    /// Rejects blocking `soldr_platform::wait::*` calls directly inside `async`
    /// bodies of daemon/agent crates (`soldr#4769`). Use async primitives or
    /// offload to `spawn_blocking`.
    pub BAN_BLOCKING_IN_ASYNC,
    Deny,
    "do not call blocking soldr_platform::wait helpers directly inside async daemon/agent code"
}

dylint_linting::declare_lint_pass!(BanRawSyncPrimitive => [
    BAN_RAW_SYNC_PRIMITIVE,
    BAN_PRODUCTION_BARRIER,
    BAN_BLOCKING_IN_RAYON,
    BAN_LONG_CHILD_INTERNAL_SYNC,
    BAN_DISCARDED_WAIT_RESULT,
    BAN_BLOCKING_IN_ASYNC
]);

/// `(crate, type, method)` triples. The crate is the first def-path segment;
/// the type and method are the last two, so private module paths inside the
/// crate (`std::sync::poison::mutex::Mutex::lock`) still match.
const BANNED: &[(&str, &str, &str)] = &[
    ("std", "Mutex", "new"),
    ("std", "Mutex", "lock"),
    ("std", "Mutex", "try_lock"),
    ("std", "RwLock", "new"),
    ("std", "RwLock", "read"),
    ("std", "RwLock", "write"),
    ("std", "RwLock", "try_read"),
    ("std", "RwLock", "try_write"),
    ("std", "Condvar", "wait"),
    ("std", "Condvar", "wait_while"),
    ("tokio", "Mutex", "lock"),
    ("tokio", "Mutex", "blocking_lock"),
    ("tokio", "RwLock", "read"),
    ("tokio", "RwLock", "write"),
    ("tokio", "RwLock", "blocking_read"),
    ("tokio", "RwLock", "blocking_write"),
    ("lock_api", "Mutex", "lock"),
    ("lock_api", "RwLock", "read"),
    ("lock_api", "RwLock", "write"),
];

/// Raw blocking waits with no bound, each with its timeout-only replacement in
/// `soldr_platform::wait` (or soldr-core's bounded command runners).
/// `(crate, type-or-module, method, replacement)`.
const BANNED_WAITS: &[(&str, &str, &str, &str)] = &[
    ("std", "Receiver", "recv", "wait::recv_for"),
    ("std", "SyncSender", "send", "wait::send_for"),
    ("std", "JoinHandle", "join", "wait::join_for"),
    ("std", "Child", "wait", "wait::wait_for"),
    (
        "std",
        "Child",
        "wait_with_output",
        "core::command_output_with_timeout_duration",
    ),
    (
        "std",
        "Command",
        "output",
        "wait::output_for (or core::command_output_with_timeout*)",
    ),
    ("std", "Command", "status", "wait::status_for"),
    ("std", "File", "lock", "wait::lock_exclusive_for"),
    ("std", "File", "lock_shared", "wait::lock_shared_for"),
    (
        "fs2",
        "FileExt",
        "lock_exclusive",
        "wait::lock_exclusive_for",
    ),
    ("fs2", "FileExt", "lock_shared", "wait::lock_shared_for"),
    (
        "std",
        "Barrier",
        "wait",
        "monotonic thread join (`wait::join_for`) or channel completion instead of cyclic Barrier",
    ),
    ("tokio", "Runtime", "block_on", "wait::block_on_for"),
    ("tokio", "Handle", "block_on", "wait::block_on_for"),
    (
        "futures_executor",
        "local_pool",
        "block_on",
        "wait::block_on_for",
    ),
    (
        "tokio",
        "Receiver",
        "blocking_recv",
        "wait::recv_for on a std channel",
    ),
    (
        "tokio",
        "Sender",
        "blocking_send",
        "wait::send_for on a std channel",
    ),
];

impl<'tcx> LateLintPass<'tcx> for BanRawSyncPrimitive {
    fn check_local(&mut self, cx: &LateContext<'tcx>, local: &'tcx LetStmt<'tcx>) {
        if !span_is_in_scope(cx, local.span) {
            return;
        }
        if !matches!(local.pat.kind, PatKind::Wild) {
            return;
        }
        let Some(init) = local.init else {
            return;
        };
        let Some(def_id) = call_def_id(cx, init) else {
            return;
        };
        let path = cx.get_def_path(def_id);
        let is_wait_call = path.first().map(Symbol::as_str) == Some("soldr_platform")
            && path.iter().any(|part| part.as_str() == "wait")
            && matches!(
                path.last().map(Symbol::as_str),
                Some(
                    "recv_for"
                        | "send_for"
                        | "join_for"
                        | "wait_for"
                        | "try_wait_for"
                        | "status_for"
                        | "output_for"
                        | "block_on_for"
                        | "block_on_handle_for"
                        | "lock_exclusive_for"
                        | "lock_shared_for"
                )
            );
        if is_wait_call {
            cx.opt_span_lint(
                BAN_DISCARDED_WAIT_RESULT,
                Some(local.span),
                DiagDecorator(|diag| {
                    diag.primary_message(
                        "bounded wait result discarded with `let _ =`; handle or log timeouts explicitly (soldr#4768, RUST-037)",
                    );
                }),
            );
        }
    }

    fn check_expr(&mut self, cx: &LateContext<'tcx>, expr: &'tcx Expr<'tcx>) {
        if !span_is_in_scope(cx, expr.span) {
            return;
        }
        check_long_child_internal_sync(cx, expr);
        let def_id = match expr.kind {
            ExprKind::MethodCall(..) => cx.typeck_results().type_dependent_def_id(expr.hir_id),
            // UFCS calls and function items resolve through a path; matching
            // only method-call syntax would be bypassable mechanically.
            ExprKind::Path(qpath) => match cx.qpath_res(&qpath, expr.hir_id) {
                Res::Def(_, def_id) => Some(def_id),
                _ => None,
            },
            _ => None,
        };
        let Some(def_id) = def_id else {
            return;
        };
        let path = cx.get_def_path(def_id);
        let first = path.first().map(Symbol::as_str);
        let last = path.last().map(Symbol::as_str);
        if first == Some("soldr_platform")
            && path.iter().any(|part| part.as_str() == "wait")
            && matches!(
                last,
                Some(
                    "recv_for"
                        | "send_for"
                        | "join_for"
                        | "wait_for"
                        | "try_wait_for"
                        | "status_for"
                        | "output_for"
                        | "lock_exclusive_for"
                        | "lock_shared_for"
                )
            )
            && is_async_daemon_or_agent(cx, expr.span)
            && cx
                .tcx
                .coroutine_kind(cx.tcx.hir_enclosing_body_owner(expr.hir_id))
                .is_some()
        {
            cx.opt_span_lint(
                BAN_BLOCKING_IN_ASYNC,
                Some(expr.span),
                DiagDecorator(|diag| {
                    diag.primary_message(
                        "blocking `soldr_platform::wait::*` called directly inside an async daemon/agent body; use an async primitive or `spawn_blocking` (soldr#4769)",
                    );
                }),
            );
            return;
        }
        if (matches!(first, Some("std" | "tokio")) && path_ends_with(&path, &[&"Barrier", &"new"]))
            || (first == Some("tokio") && path_ends_with(&path, &[&"Barrier", &"wait"]))
            || (first == Some("soldr_platform")
                && (path_ends_with(&path, &[&"Barrier", &"new"])
                    || path_ends_with(&path, &[&"Barrier", &"wait_for"])))
        {
            cx.opt_span_lint(
                BAN_PRODUCTION_BARRIER,
                Some(expr.span),
                DiagDecorator(|diag| {
                    diag.primary_message(
                        "production rendezvous `Barrier` is forbidden; use monotonic thread join (`wait::join_for`) or channel completion (soldr#4768, RUST-037)",
                    );
                }),
            );
            return;
        }
        if first == Some("rayon")
            && (path_ends_with(&path, &[&"ThreadPool", &"spawn"])
                || path_ends_with(&path, &[&"ThreadPool", &"spawn_fifo"])
                || matches!(last, Some("spawn" | "spawn_fifo")))
        {
            cx.opt_span_lint(
                BAN_BLOCKING_IN_RAYON,
                Some(expr.span),
                DiagDecorator(|diag| {
                    diag.primary_message(
                        "`rayon::ThreadPool::spawn` / `rayon::spawn` is forbidden in production code; use dedicated OS threads or pure `pool.install(|| par_iter())` (soldr#4768, RUST-037)",
                    );
                }),
            );
            return;
        }
        if let Some((krate, ty, method)) = BANNED.iter().find(|(krate, ty, method)| {
            path.first() == Some(&Symbol::intern(krate)) && path_ends_with(&path, &[ty, method])
        }) {
            let shown = match *krate {
                "std" => "std::sync",
                "tokio" => "tokio::sync",
                _ => "parking_lot",
            };
            let message = if *method == "new" {
                format!(
                    "raw `{shown}::{ty}` constructed outside the bounded-wait boundary; use \
                     `soldr_platform::sync::{ty}` (soldr#3836)"
                )
            } else if method.starts_with("try_") {
                format!(
                    "raw `{shown}::{ty}::{method}` bypasses the bounded-wait boundary; use \
                     `soldr_platform::sync` (`try_lock`, or `lock_for`/`read_for`/`write_for` \
                     for a timeout) (soldr#3836)"
                )
            } else {
                format!(
                    "raw `{shown}::{ty}::{method}` can wait without a bound; use \
                     `soldr_platform::sync` -- `lock()`/`read()`/`write()` for a critical section \
                     (watchdog-bounded) or `lock_for`/`read_for`/`write_for` for a timeout \
                     (soldr#3836)"
                )
            };
            cx.opt_span_lint(
                BAN_RAW_SYNC_PRIMITIVE,
                Some(expr.span),
                DiagDecorator(move |diag| {
                    diag.primary_message(message);
                }),
            );
            return;
        }
        if let Some((krate, ty, method, replacement)) =
            BANNED_WAITS.iter().find(|(krate, ty, method, _)| {
                path.first() == Some(&Symbol::intern(krate)) && path_ends_with(&path, &[ty, method])
            })
        {
            let message = format!(
                "raw `{krate}::..::{ty}::{method}` blocks without a bound; use `{replacement}`, \
                 which takes a mandatory timeout (soldr#3836)"
            );
            cx.opt_span_lint(
                BAN_RAW_SYNC_PRIMITIVE,
                Some(expr.span),
                DiagDecorator(move |diag| {
                    diag.primary_message(message);
                }),
            );
        }
    }
}

/// Production sources of every workspace crate, minus the boundary module
/// itself and test-only files. The lint's own UI fixtures stay in scope.
///
/// A test crate (`--test` harness build) is out of scope, as in
/// `ban_swallowed_child_stdio`: inline `#[cfg(test)]` modules exist only
/// there, and every production item it contains is also compiled -- and
/// linted -- by the same crate's non-test build. Test barriers such as
/// `TEST_PROCESS_ENV_LOCK` are held for a whole test body, which a
/// critical-section watchdog must not bound.
fn span_is_in_scope(cx: &LateContext<'_>, span: rustc_span::Span) -> bool {
    let filename = source_filename(cx, span).replace('\\', "/");
    let is_ui_fixture = filename.starts_with("ui/") || filename.contains("/ui/");
    if is_ui_fixture {
        return true;
    }
    if cx.sess().is_test_crate() {
        return false;
    }
    let in_crate_src = filename.contains("crates/") && filename.contains("/src/");
    let is_boundary = filename.ends_with("crates/soldr-platform/src/platform/sync.rs")
        || filename.ends_with("crates/soldr-platform/src/platform/wait.rs");
    let is_test_only = filename.contains("/tests/")
        || filename.ends_with("_tests.rs")
        || filename.ends_with("/tests.rs");
    in_crate_src && !is_boundary && !is_test_only
}

fn source_filename(cx: &LateContext<'_>, span: rustc_span::Span) -> String {
    match cx.sess().source_map().span_to_filename(span) {
        FileName::Real(real_filename) => real_filename
            .local_path()
            .map(|path| path.to_string_lossy().into_owned())
            .unwrap_or_else(|| {
                real_filename
                    .path(RemapPathScopeComponents::DIAGNOSTICS)
                    .to_string_lossy()
                    .into_owned()
            }),
        filename => filename
            .display(RemapPathScopeComponents::DIAGNOSTICS)
            .to_string(),
    }
}

fn is_async_daemon_or_agent(cx: &LateContext<'_>, span: rustc_span::Span) -> bool {
    let filename = source_filename(cx, span).replace('\\', "/");
    filename.contains("crates/soldr-daemon/src/") || filename.contains("crates/soldr-agent/src/")
}

fn call_def_id<'tcx>(
    cx: &LateContext<'tcx>,
    expr: &'tcx Expr<'tcx>,
) -> Option<rustc_hir::def_id::DefId> {
    match expr.kind {
        ExprKind::MethodCall(..) => cx.typeck_results().type_dependent_def_id(expr.hir_id),
        ExprKind::Call(callee, _) => match callee.kind {
            ExprKind::Path(qpath) => match cx.qpath_res(&qpath, callee.hir_id) {
                Res::Def(_, def_id) => Some(def_id),
                _ => None,
            },
            _ => None,
        },
        _ => None,
    }
}

fn check_long_child_internal_sync<'tcx>(cx: &LateContext<'tcx>, expr: &'tcx Expr<'tcx>) {
    let ExprKind::Call(callee, args) = expr.kind else {
        return;
    };
    let ExprKind::Path(qpath) = callee.kind else {
        return;
    };
    let Res::Def(_, callee_id) = cx.qpath_res(&qpath, callee.hir_id) else {
        return;
    };
    let callee_path = cx.get_def_path(callee_id);
    let is_internal_sync = callee_path.first().map(Symbol::as_str) == Some("soldr_platform")
        && callee_path.iter().any(|part| part.as_str() == "wait")
        && matches!(
            callee_path.last().map(Symbol::as_str),
            Some("join_for" | "recv_for" | "send_for" | "lock_exclusive_for" | "lock_shared_for")
        );
    if !is_internal_sync {
        return;
    }
    for arg in args {
        let ExprKind::Path(arg_qpath) = arg.kind else {
            continue;
        };
        if let Res::Def(_, arg_id) = cx.qpath_res(&arg_qpath, arg.hir_id) {
            let arg_path = cx.get_def_path(arg_id);
            if arg_path.first().map(Symbol::as_str) == Some("soldr_platform")
                && matches!(
                    arg_path.last().map(Symbol::as_str),
                    Some("LONG_CHILD" | "WHOLE_COMMAND")
                )
            {
                cx.opt_span_lint(
                    BAN_LONG_CHILD_INTERNAL_SYNC,
                    Some(arg.span),
                    DiagDecorator(|diag| {
                        diag.primary_message(
                            "`wait::LONG_CHILD` / `wait::WHOLE_COMMAND` (24 h) is forbidden on internal sync waits; use `PROBE`, `HELPER_JOIN`, `OPERATION_JOIN`, or `SHORT_LOCK` (soldr#4768)",
                        );
                    }),
                );
            }
        }
    }
}

fn path_ends_with(path: &[Symbol], expected: &[&&str]) -> bool {
    path.len() >= expected.len()
        && path[path.len() - expected.len()..]
            .iter()
            .zip(expected)
            .all(|(actual, expected)| *actual == Symbol::intern(expected))
}

#[test]
fn ui() {
    crate::test_ui("ban_raw_sync_primitive");
}

#[test]
fn ui_production_barrier() {
    crate::test_ui("ban_production_barrier");
}
