use rustc_errors::DiagDecorator;
use rustc_lint::LintContext;

use crate::late_pass::{path_ends_with, ExprCtx};

dylint_linting::declare_lint! {
    /// ### What it does
    ///
    /// Rejects direct SQLite state-store openers in production CLI crates
    /// (`soldr-cli`, `soldr-cli-build`, `soldr-cli-diagnostics`,
    /// `soldr-cli-remote`).
    ///
    /// Production CLI code must communicate with the daemon over IPC or, for
    /// audited offline fallbacks, call `soldr_daemon::daemon::offline_state_db::*`
    /// with a `StateDbOwnerProof` minted from a live `&RootOwnershipGuard`
    /// (soldr#5130).
    pub BAN_DIRECT_STATE_DB_OPEN_IN_CLI,
    Deny,
    "require CLI state-DB access to use daemon IPC or offline_state_db with a RootOwnershipGuard proof"
}

const BANNED_SUFFIXES: &[&[&str]] = &[
    // Split state_store openers
    &["state_store", "open_db"],
    &["state_store", "open_db_best_effort"],
    &["state_store", "open_builds_db"],
    &["state_store", "open_builds_db_best_effort"],
    &["state_store", "open_events_db"],
    &["state_store", "open_events_db_best_effort"],
    &["state_store", "open_targets_db"],
    &["state_store", "open_targets_db_best_effort"],
    &["state_store", "open_cook_db"],
    &["state_store", "open_cli_state_db"],
    &["state_store", "open_state_db"],
    &["state_store", "open_state_db_best_effort"],
    &["state_store_retention", "reclaim_pages"],
    // High-level state-store wrappers
    &["TargetRegistry", "open"],
    &["TargetRegistry", "open_best_effort"],
    &["TargetInventory", "open"],
    &["TargetInventory", "open_best_effort"],
    &["StateDb", "open"],
    &["cook_index", "open_handle"],
    &["cook_index", "ensure_initialized"],
    &["cook_index", "upsert"],
    &["cook_index", "lookup"],
    &["cook_index", "lookup_origin_fallback"],
    &["cook_index", "drift_recipe_hashes"],
    &["cook_index", "list_all"],
    &["cook_index", "remove_many"],
    // Daemon DB entry points (sync, async, and chunk pruners)
    &["daemon", "db", "open_handle"],
    &["daemon", "db", "open_events_handle"],
    &["daemon", "db", "ensure_builds_initialized"],
    &["daemon", "db", "ensure_events_initialized"],
    &["daemon", "db", "ensure_initialized"],
    &["daemon", "db", "get_build"],
    &["daemon", "db", "upsert_build"],
    &["daemon", "db", "list_builds"],
    &["daemon", "db", "list_slow_builds"],
    &["daemon", "db", "aggregate_session"],
    &["daemon", "db", "list_events_for_session"],
    &["daemon", "db", "prune_events_older_than"],
    &["daemon", "db", "finalize_build"],
    &["daemon", "db", "mark_archives_unavailable"],
    &["daemon", "db", "clear_legacy_archive_paths"],
    &["daemon", "db", "backfill_event_sessions"],
    &["daemon", "db", "append_event"],
    &["daemon", "db_async", "ensure_initialized"],
    &["daemon", "db_async", "get_build"],
    &["daemon", "db_async", "upsert_build"],
    &["daemon", "db_async", "append_event"],
    &["daemon", "db_async", "aggregate_session"],
    &["daemon", "db_async", "finalize_build"],
    &["daemon", "db_async", "list_builds"],
    &["daemon", "db_async", "list_slow_builds"],
    &["daemon", "db_async", "list_events_for_session"],
    &["daemon", "db_async", "with_handle"],
    &["daemon", "db_prune", "prune_events_chunk"],
    &["daemon", "db_prune", "prune_builds_chunk"],
    // Sweep helpers that open state DBs directly
    &["cook_gc", "cook_evict_pass"],
    &["cook_gc", "cook_evict_pass_with_absolute_age"],
    &["history_gc", "sweep"],
];

pub(crate) fn check_expr(ctx: &ExprCtx<'_, '_>) {
    if !filename_is_in_scope(&ctx.file, ctx.is_test_crate) {
        return;
    }
    let Some(path) = ctx.def_path() else {
        return;
    };
    let Some(banned) = BANNED_SUFFIXES
        .iter()
        .find(|suffix| path_ends_with(path, suffix))
    else {
        return;
    };
    let api = banned.join("::");
    ctx.cx.opt_span_lint(
        BAN_DIRECT_STATE_DB_OPEN_IN_CLI,
        Some(ctx.expr.span),
        DiagDecorator(move |diag| {
            diag.primary_message(format!(
                "direct state-DB opener `{api}` is forbidden in production CLI code; use daemon IPC \
                 or `daemon::offline_state_db::*` with `RootOwnershipGuard::state_db_proof()`"
            ));
        }),
    );
}

fn filename_is_in_scope(filename: &str, is_test_crate: bool) -> bool {
    let filename = filename.replace('\\', "/");
    if filename.starts_with("ui/") || filename.contains("/ui/") {
        return true;
    }
    if is_test_crate {
        return false;
    }
    let in_cli_crate = [
        "/crates/soldr-cli/src/",
        "/crates/soldr-cli-build/src/",
        "/crates/soldr-cli-diagnostics/src/",
        "/crates/soldr-cli-remote/src/",
    ]
    .iter()
    .any(|prefix| {
        filename.contains(prefix) || filename.starts_with(prefix.trim_start_matches('/'))
    });
    let is_test_file = filename.ends_with("/tests.rs")
        || filename.ends_with("_tests.rs")
        || filename.contains("/tests/");
    in_cli_crate && !is_test_file
}

#[test]
fn ui() {
    crate::test_ui("ban_direct_state_db_open_in_cli");
}

#[test]
fn scope_covers_all_cli_crates_and_excludes_daemon_and_tests() {
    assert!(filename_is_in_scope(
        "/repo/crates/soldr-cli/src/gc/mod.rs",
        false
    ));
    assert!(filename_is_in_scope(
        "/repo/crates/soldr-cli-build/src/runner.rs",
        false
    ));
    assert!(filename_is_in_scope(
        "/repo/crates/soldr-cli-diagnostics/src/logs.rs",
        false
    ));
    assert!(filename_is_in_scope(
        "/repo/crates/soldr-cli-remote/src/worker.rs",
        false
    ));
    assert!(!filename_is_in_scope(
        "/repo/crates/soldr-daemon/src/daemon/db.rs",
        false
    ));
    assert!(!filename_is_in_scope(
        "/repo/crates/soldr-cache/src/cache_lib/state_store.rs",
        false
    ));
    assert!(!filename_is_in_scope(
        "/repo/crates/soldr-cli/src/logs_cmd_tests.rs",
        false
    ));
    assert!(!filename_is_in_scope(
        "/repo/crates/soldr-cli/src/gc/mod.rs",
        true
    ));
}
