//! Persist and read abnormal daemon child exit status (signal / exit code /
//! watchdog cause) so affected clients see why a route dropped (soldr#4222).

use crate::core::SoldrPaths;
use serde::{Deserialize, Serialize};
use std::path::{Path, PathBuf};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

const LAST_REAPED_EXIT_FILE: &str = "last-reaped-exit.json";
/// Only attach a recorded daemon exit to client connection failures within this
/// window so stale historical exits never misattribute a new failure.
const ATTRIBUTION_MAX_AGE: Duration = Duration::from_secs(60);

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) struct DaemonExitSummary {
    pub(crate) pid: u32,
    pub(crate) route: String,
    pub(crate) exit_code: Option<i32>,
    pub(crate) signal: Option<i32>,
    pub(crate) signal_name: Option<String>,
    pub(crate) summary: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) watchdog_cause: Option<String>,
    pub(crate) unix_ms: u64,
}

pub(crate) fn last_exit_path(paths: &SoldrPaths) -> PathBuf {
    crate::cache_lib::soldr_daemon_dir(paths).join(LAST_REAPED_EXIT_FILE)
}

/// Decode a `running_process::DaemonChild::wait()` exit code into
/// `(exit_code, signal, signal_name, summary)`.
///
/// `running-process` returns `0` on clean exit, negative `-sig` (or
/// shell-style `128 + sig`) when terminated by a Unix signal, and positive
/// non-zero exit codes otherwise.
pub(crate) fn describe_wait_code(code: i32) -> (Option<i32>, Option<i32>, Option<String>, String) {
    let signal = if code < 0 {
        code.checked_neg()
    } else if (129..=192).contains(&code) {
        Some(code - 128)
    } else {
        None
    };
    let signal_name = signal.and_then(known_signal_name).map(str::to_string);
    let summary = match (signal, signal_name.as_deref()) {
        (Some(sig), Some(name)) => format!("signal {name} ({sig})"),
        (Some(sig), None) => format!("signal {sig}"),
        (None, _) => format!("exit code {code}"),
    };
    let exit_code = signal.is_none().then_some(code);
    (exit_code, signal, signal_name, summary)
}

fn known_signal_name(signal: i32) -> Option<&'static str> {
    match signal {
        4 => Some("SIGILL"),
        6 => Some("SIGABRT"),
        7 => Some("SIGBUS"),
        8 => Some("SIGFPE"),
        9 => Some("SIGKILL"),
        11 => Some("SIGSEGV"),
        13 => Some("SIGPIPE"),
        15 => Some("SIGTERM"),
        _ => None,
    }
}

/// Inspect the tail of `daemon-spawn.log` for a recent zccache lock-watchdog
/// diagnostic line so an aborted daemon's watchdog cause is surfaced.
pub(crate) fn extract_watchdog_cause(log_path: &Path) -> Option<String> {
    let text = std::fs::read_to_string(log_path).ok()?;
    text.lines()
        .rev()
        .take(40)
        .find(|line| {
            line.contains("zccache: lock ")
                || line.contains("zccache: essential acquisition")
                || line.contains("zccache: a lock hold exceeded")
        })
        .map(|line| line.trim().to_string())
}

/// Record an abnormal daemon child exit (signal or non-zero exit code) under
/// `<root>/cache/soldr-daemon/last-reaped-exit.json`.
pub(crate) fn record_reaped_exit(
    paths: &SoldrPaths,
    route: &str,
    pid: u32,
    wait_code: i32,
    daemon_log_path: &Path,
) {
    let (exit_code, signal, signal_name, summary) = describe_wait_code(wait_code);
    eprintln!("soldr broker: daemon child exited route={route} pid={pid} status={summary}");
    if wait_code == 0 {
        return;
    }
    let watchdog_cause = extract_watchdog_cause(daemon_log_path);
    let unix_ms = now_unix_ms();
    let record = DaemonExitSummary {
        pid,
        route: route.to_string(),
        exit_code,
        signal,
        signal_name,
        summary,
        watchdog_cause,
        unix_ms,
    };
    let path = last_exit_path(paths);
    if let Some(parent) = path.parent() {
        let _ = std::fs::create_dir_all(parent);
    }
    if let Ok(bytes) = serde_json::to_vec(&record) {
        let _ = std::fs::write(path, bytes);
    }
}

/// Read a recent abnormal daemon exit matching `route`, if recorded within
/// [`ATTRIBUTION_MAX_AGE`].
pub(crate) fn recent_abnormal_exit(paths: &SoldrPaths, route: &str) -> Option<DaemonExitSummary> {
    recent_abnormal_exit_at(paths, route, now_unix_ms())
}

pub(crate) fn recent_abnormal_exit_at(
    paths: &SoldrPaths,
    route: &str,
    now_ms: u64,
) -> Option<DaemonExitSummary> {
    let bytes = std::fs::read(last_exit_path(paths)).ok()?;
    let record: DaemonExitSummary = serde_json::from_slice(&bytes).ok()?;
    if record.route != route {
        return None;
    }
    let age_ms = now_ms.saturating_sub(record.unix_ms);
    (age_ms <= ATTRIBUTION_MAX_AGE.as_millis() as u64).then_some(record)
}

fn now_unix_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_millis() as u64)
        .unwrap_or(0)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn wait_code_decodes_negative_and_shell_style_signals() {
        let (code, sig, name, summary) = describe_wait_code(-6);
        assert_eq!(
            (code, sig, name.as_deref()),
            (None, Some(6), Some("SIGABRT"))
        );
        assert_eq!(summary, "signal SIGABRT (6)");

        let (code, sig, name, summary) = describe_wait_code(134);
        assert_eq!(
            (code, sig, name.as_deref()),
            (None, Some(6), Some("SIGABRT"))
        );
        assert_eq!(summary, "signal SIGABRT (6)");

        let (code, sig, name, summary) = describe_wait_code(1);
        assert_eq!((code, sig, name), (Some(1), None, None));
        assert_eq!(summary, "exit code 1");
    }

    #[test]
    fn watchdog_cause_is_extracted_from_daemon_log_tail() {
        let dir = kernal_api::fs::TemporaryDirectory::new().expect("tempdir");
        let log = dir.path().join("daemon-spawn.log");
        std::fs::write(
            &log,
            "soldr-daemon: bringup phase=ready\n\
             zccache: lock hold exceeded its budget. Registered sites:\n\
               Holding Mutex at store.rs:492\n",
        )
        .expect("write log");
        let cause = extract_watchdog_cause(&log).expect("watchdog line");
        assert!(cause.contains("zccache: lock hold exceeded"), "{cause}");
    }

    #[test]
    fn recent_abnormal_exit_matches_route_and_expires_after_window() {
        let dir = kernal_api::fs::TemporaryDirectory::new().expect("tempdir");
        let paths = SoldrPaths::with_root(dir.path().to_path_buf());
        let record = DaemonExitSummary {
            pid: 4242,
            route: "soldr-daemon-abc".into(),
            exit_code: None,
            signal: Some(6),
            signal_name: Some("SIGABRT".into()),
            summary: "signal SIGABRT (6)".into(),
            watchdog_cause: Some("zccache: lock hold exceeded its budget.".into()),
            unix_ms: 1_000_000,
        };
        let path = last_exit_path(&paths);
        std::fs::create_dir_all(path.parent().expect("parent")).expect("mkdir");
        std::fs::write(&path, serde_json::to_vec(&record).expect("json")).expect("write");

        assert_eq!(
            recent_abnormal_exit_at(&paths, "soldr-daemon-abc", 1_005_000),
            Some(record.clone())
        );
        assert_eq!(
            recent_abnormal_exit_at(&paths, "soldr-daemon-other", 1_005_000),
            None
        );
        assert_eq!(
            recent_abnormal_exit_at(&paths, "soldr-daemon-abc", 1_000_000 + 61_000),
            None
        );
    }
}
