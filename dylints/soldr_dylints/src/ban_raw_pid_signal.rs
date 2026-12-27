use rustc_errors::DiagDecorator;
use rustc_lint::{LateContext, LintContext};

use crate::late_pass::{path_ends_with, ExprCtx};

crate::declare_lint! {
    /// ### What it does
    ///
    /// Rejects direct calls to `soldr_platform::process::terminate::signal_pid`
    /// in production code outside the verified daemon/process termination
    /// boundaries (soldr#5134).
    ///
    /// ### Why is this bad?
    ///
    /// `signal_pid(u32, bool)` accepts any raw `u32` PID, including stale or
    /// recycled PIDs read from unverified disk files (`daemon.pid`, stale EROFS
    /// claims). Sending a signal without proving live executable identity can
    /// kill an unrelated process.
    ///
    /// ### Known good pattern
    ///
    /// Verify the claim into a `VerifiedKillableDaemon` via
    /// `UnverifiedClaimOwner::verify_killable()` and pass it to
    /// `daemon::lifecycle::terminate_verified_daemon`.
    pub BAN_RAW_PID_SIGNAL,
    Deny,
    "require VerifiedKillableDaemon instead of calling raw signal_pid(u32, ...)"
}

const BANNED_SIGNAL_FNS: &[&[&str]] = &[
    &["terminate", "signal_pid"],
    &["terminate", "terminate_pid"],
];

/// Explicit verified process-termination boundaries permitted to call
/// `signal_pid` directly (soldr#5134).
const ALLOWED_SIGNAL_PID_BOUNDARIES: &[&str] = &[
    // Daemon termination boundary taking `VerifiedKillableDaemon`.
    "crates/soldr-daemon/src/daemon/lifecycle/mod.rs",
    // Verified non-daemon boundaries (each verifies live process identity):
    "crates/soldr-cli/src/broker_purge.rs",
    "crates/soldr-cli/src/tailnet_cmd.rs",
    "crates/soldr-cli/src/cargo_front_door/nested_cargo_guard.rs",
];

pub(crate) fn check_expr(ctx: &ExprCtx<'_, '_>) {
    if ctx.is_test_crate || !filename_is_in_scope(&ctx.file) {
        return;
    }
    let Some(path) = ctx.def_path() else {
        return;
    };
    if BANNED_SIGNAL_FNS
        .iter()
        .any(|suffix| path_ends_with(path, suffix))
    {
        emit(ctx.cx, ctx.expr.span);
    }
}

fn emit(cx: &LateContext<'_>, span: rustc_span::Span) {
    cx.opt_span_lint(
        BAN_RAW_PID_SIGNAL,
        Some(span),
        DiagDecorator(|diag| {
            diag.primary_message(
                "direct `signal_pid(u32, ...)` bypasses verified daemon identity; verify via \
                 `UnverifiedClaimOwner::verify_killable()` and call `terminate_verified_daemon` \
                 (soldr#5134)",
            );
        }),
    );
}

fn filename_is_in_scope(raw: &str) -> bool {
    let normalized = raw.replace('\\', "/");
    let is_ui_fixture = normalized.starts_with("ui/") || normalized.contains("/ui/");
    if is_ui_fixture {
        return true;
    }
    let in_crates_src = (normalized.contains("/crates/") || normalized.starts_with("crates/"))
        && normalized.contains("/src/");
    if !in_crates_src {
        return false;
    }
    if normalized.contains("crates/soldr-platform/") {
        return false;
    }
    let is_test_file = normalized.ends_with("_tests.rs")
        || normalized.ends_with("/tests.rs")
        || normalized.contains("/tests/");
    if is_test_file {
        return false;
    }
    !ALLOWED_SIGNAL_PID_BOUNDARIES
        .iter()
        .any(|allowed| normalized == *allowed || normalized.ends_with(&format!("/{allowed}")))
}

#[test]
fn ui() {
    crate::test_ui("ban_raw_pid_signal");
}

#[test]
fn scope_handles_windows_paths_and_allowlist() {
    assert!(filename_is_in_scope(
        "crates\\soldr-daemon\\src\\daemon\\server_runtime.rs"
    ));
    assert!(filename_is_in_scope("crates/soldr-cli/src/zccache.rs"));
    assert!(!filename_is_in_scope(
        "crates\\soldr-daemon\\src\\daemon\\lifecycle\\mod.rs"
    ));
    assert!(!filename_is_in_scope(
        "crates/soldr-cli/src/broker_purge.rs"
    ));
    assert!(!filename_is_in_scope(
        "crates/soldr-platform/src/platform_linux/process/terminate.rs"
    ));
    assert!(!filename_is_in_scope(
        "crates/soldr-daemon/src/daemon/foo_tests.rs"
    ));
    assert!(filename_is_in_scope(
        "ui\\ban_raw_pid_signal\\disallowed_signal_pid.rs"
    ));
}
