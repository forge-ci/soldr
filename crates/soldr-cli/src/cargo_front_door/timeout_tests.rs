use super::*;

#[test]
fn cargo_run_error_is_timeout_matches_structured_variant_without_substring_matching() {
    let structured = SoldrError::CargoTimedOut {
        timeout_secs: 5,
        env_var: CARGO_WAIT_TIMEOUT_ENV_VAR,
        message: "cargo build stalled".to_owned(),
    };
    assert!(
        cargo_run_error_is_timeout(&structured),
        "structured CargoTimedOut must be recognized regardless of message text"
    );

    let spoofed_other = SoldrError::Other(format!(
        "cargo build timed out after 5 seconds ({CARGO_WAIT_TIMEOUT_ENV_VAR})"
    ));
    assert!(
        !cargo_run_error_is_timeout(&spoofed_other),
        "raw SoldrError::Other containing timeout substrings must not match"
    );
}

#[test]
fn timeout_error_mentions_cleanup_and_recovery() {
    let msg = format!(
        "cargo diagnostic capture timed out after 1 seconds (set {CARGO_WAIT_TIMEOUT_ENV_VAR} to override); killed child process tree"
    );
    let err = SoldrError::CargoTimedOut {
        timeout_secs: 1,
        env_var: CARGO_WAIT_TIMEOUT_ENV_VAR,
        message: msg,
    };
    let cleanup = CargoAbortCleanupReport {
        orphan_rmetas_pruned: 2,
        incremental_dirs_removed: 1,
    };
    let msg = augment_aborted_cargo_error(err, cleanup, true).to_string();

    assert!(
        msg.contains(
            "soldr cleanup after abort: pruned 2 orphan .rmeta file(s), removed 1 incremental/ dir(s)"
        ),
        "timeout message should summarize cleanup: {msg}"
    );
    assert!(
        msg.contains("soldr daemon status") && msg.contains("soldr daemon restart"),
        "timeout message should direct callers to daemon diagnostics: {msg}"
    );
    assert!(
        msg.contains("soldr cargo clean -p <crate>"),
        "timeout message should include actionable recovery: {msg}"
    );
    assert!(
        msg.contains("SOLDR_COMPILE_REPLY_TIMEOUT_SECS"),
        "timeout message should point at fail-fast compile diagnostics: {msg}"
    );
    assert!(
        !msg.contains("ZCCACHE_DISABLE=1"),
        "timeout message must not suggest ZCCACHE_DISABLE=1 (soldr#4203): {msg}"
    );
    assert!(
        msg.contains("soldr logs paths"),
        "timeout message should point at durable log discovery: {msg}"
    );
}
