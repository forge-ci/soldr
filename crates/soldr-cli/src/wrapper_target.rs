//! Wrapper hot-path target-registry routing.
//!
//! Each `RUSTC_WRAPPER` invocation records its workspace `target/` directory
//! for `soldr gc` through two active paths:
//!
//! - **Memo-skipped** (`SOLDR_TARGET_REGISTRY_RECORDED=<dir>` matches the
//!   resolved `target/`): the cargo front door already upserted the directory
//!   for this build session, so the wrapper skips target-touch IPC and
//!   registry writes entirely (issue #440).
//! - **Daemon-first** (soldr#2249): routes the target touch through the daemon
//!   IPC (`record_target_touch_or_fallback`), skipping with a warning (without
//!   opening `targets.sqlite3` locally) if the daemon is unavailable.
//!
//! Per-crate timing data rides the compile's own SESSION connection rather
//! than opening standalone telemetry connections (soldr#1537, soldr#3224).
//!
//! Exposed as a standalone module so integration tests under
//! `tests/cargo_front_door/cli_wrapper_perf.rs` can drive
//! [`record_target_dir_in_registry`] directly.

use crate::core::SoldrPaths;
use std::path::{Path, PathBuf};

/// Env var the cargo front door sets after recording the workspace
/// `target/` dir for the build session. When present and matching
/// the resolved target dir on a wrapper invocation, the registry
/// write and daemon target-touch IPC are short-circuited (issue #440).
pub const TARGET_REGISTRY_RECORDED_ENV_VAR: &str = "SOLDR_TARGET_REGISTRY_RECORDED";

/// Outcome of a single `record_target_dir_in_registry` call. Used by
/// `wrapper::run_rustc_wrapper` to emit a phase marker matching the
/// path taken, and by tests to assert which routing path was selected.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TargetTouchPath {
    /// No workspace `target/` dir resolvable from the rustc arg list.
    NoTarget,
    /// `SoldrPaths::new()` failed (no `$HOME` / `$USERPROFILE` / cache
    /// dir resolvable).
    NoPaths,
    /// Routed through the daemon target-touch IPC (skipped with a warning if
    /// the daemon is unavailable; soldr#2249).
    DaemonFirst,
    /// `SOLDR_TARGET_REGISTRY_RECORDED` matches the resolved target
    /// dir — the cargo front door already upserted for this build
    /// session (issue #440). No target-touch IPC or registry write; the
    /// compile request still carries lifecycle telemetry when in-session.
    MemoSkipped,
}

/// Best-effort upsert of the workspace `target/` dir into the soldr
/// state registry on every wrapper invocation. Silent on failure.
///
/// See module docs for memo-skip and daemon-first routing.
pub fn record_target_dir_in_registry(rustc_args: &[String]) -> TargetTouchPath {
    let Some(target) = crate::cache_lib::target_registry::resolve_workspace_target_dir(rustc_args)
    else {
        return TargetTouchPath::NoTarget;
    };
    let Ok(paths) = SoldrPaths::new() else {
        return TargetTouchPath::NoPaths;
    };

    // Memoization (issue #440): if the cargo front door already
    // upserted this target dir for this build session, skip the daemon
    // target-touch IPC. Per-crate telemetry is attached later to the
    // compile request itself.
    let memo_hit = target_registry_memo_matches(&target);

    if memo_hit {
        // No daemon spawn probe here — the cargo front door already
        // owns spawn for the session.
        return TargetTouchPath::MemoSkipped;
    }

    // Target touches always route through the daemon (soldr#2249).
    // Compile lifecycle telemetry rides the subsequent SESSION compile
    // connection.
    crate::daemon::client::record_target_touch_or_fallback(&paths, &target);

    // Compile dispatch owns bounded daemon startup and recovery. Starting it
    // here would duplicate alias materialization/relocation before that budget.
    TargetTouchPath::DaemonFirst
}

/// True when `SOLDR_TARGET_REGISTRY_RECORDED` is set AND its value
/// path-equals the workspace `target/` the wrapper resolved. Uses
/// canonical-on-best-effort comparison so different casings or
/// absolute-vs-canonical forms of the same path still match.
pub(crate) fn target_registry_memo_matches(resolved: &Path) -> bool {
    let raw = match crate::core::EnvKey::SoldrTargetRegistryRecorded.get_os() {
        Some(v) if !v.is_empty() => v,
        _ => return false,
    };
    let recorded = PathBuf::from(raw);
    if recorded == resolved {
        return true;
    }
    // Path equality fall-back: canonicalize both, ignore errors.
    let recorded_canon = std::fs::canonicalize(&recorded).ok();
    let resolved_canon = std::fs::canonicalize(resolved).ok();
    matches!(
        (recorded_canon.as_deref(), resolved_canon.as_deref()),
        (Some(a), Some(b)) if a == b
    )
}

/// Parse `SOLDR_BUILD_SESSION_ID` from the environment, if present and valid.
pub fn read_build_session_id_env() -> Option<u64> {
    crate::core::EnvKey::SoldrBuildSessionId
        .var()
        .ok()
        .and_then(|s| s.parse::<u64>().ok())
}

#[cfg(test)]
mod memo_tests {
    use super::*;

    fn lock_env() -> std::sync::MutexGuard<'static, ()> {
        crate::TEST_PROCESS_ENV_LOCK
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
    }

    type EnvGuard = soldr_core::test_util::ScopedEnv;

    #[test]
    fn memo_returns_false_when_env_unset() {
        let _lock = lock_env();
        let _g = EnvGuard::remove(crate::core::EnvKey::SoldrTargetRegistryRecorded);
        let temp = kernal_api::fs::TemporaryDirectory::new().unwrap();
        assert!(!target_registry_memo_matches(temp.path()));
    }

    #[test]
    fn memo_returns_false_when_env_empty() {
        let _lock = lock_env();
        let _g = EnvGuard::set(crate::core::EnvKey::SoldrTargetRegistryRecorded, "");
        let temp = kernal_api::fs::TemporaryDirectory::new().unwrap();
        assert!(!target_registry_memo_matches(temp.path()));
    }

    #[test]
    fn memo_matches_exact_path() {
        let _lock = lock_env();
        let temp = kernal_api::fs::TemporaryDirectory::new().unwrap();
        let _g = EnvGuard::set(
            crate::core::EnvKey::SoldrTargetRegistryRecorded,
            temp.path().as_os_str(),
        );
        assert!(target_registry_memo_matches(temp.path()));
    }

    #[test]
    fn memo_rejects_unrelated_path() {
        let _lock = lock_env();
        let a = kernal_api::fs::TemporaryDirectory::new().unwrap();
        let b = kernal_api::fs::TemporaryDirectory::new().unwrap();
        let _g = EnvGuard::set(
            crate::core::EnvKey::SoldrTargetRegistryRecorded,
            a.path().as_os_str(),
        );
        assert!(!target_registry_memo_matches(b.path()));
    }

    #[test]
    fn memo_matches_via_canonicalization() {
        // Build a path with redundant components (e.g. trailing dot-slash)
        // that canonicalizes to the same dir as the env-var value.
        let _lock = lock_env();
        let temp = kernal_api::fs::TemporaryDirectory::new().unwrap();
        let canonical = std::fs::canonicalize(temp.path()).unwrap();
        let _g = EnvGuard::set(
            crate::core::EnvKey::SoldrTargetRegistryRecorded,
            canonical.as_os_str(),
        );
        // The wrapper's `resolved` may come in as the non-canonical
        // tempfile path; both routes should compare equal.
        assert!(target_registry_memo_matches(temp.path()));
    }
}
