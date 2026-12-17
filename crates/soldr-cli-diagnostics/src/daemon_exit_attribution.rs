//! Persist and read abnormal daemon child exit status (signal / exit code /
//! watchdog cause) so affected clients see why a route dropped (soldr#4222).

use crate::core::SoldrPaths;
use serde::{Deserialize, Serialize};
use std::io::{Read as _, Seek as _, SeekFrom};
use std::path::{Path, PathBuf};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

const LAST_REAPED_EXIT_FILE: &str = "last-reaped-exit.json";
/// Only attach a recorded daemon exit to client connection failures within this
/// window so stale historical exits never misattribute a new failure.
const ATTRIBUTION_MAX_AGE: Duration = Duration::from_secs(60);

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct DaemonExitSummary {
    pub pid: u32,
    pub route: String,
    pub exit_code: Option<i32>,
    pub signal: Option<i32>,
    pub signal_name: Option<String>,
    pub summary: String,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub reason: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub sender_pid: Option<u32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub in_flight_compiles: Option<u32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub hint: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub watchdog_cause: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub log_excerpt: Option<String>,
    pub unix_ms: u64,
}

pub fn last_exit_path(paths: &SoldrPaths) -> PathBuf {
    crate::cache_lib::soldr_daemon_dir(paths).join(LAST_REAPED_EXIT_FILE)
}

/// Decode a `running_process::DaemonChild::wait()` exit code into
/// `(exit_code, signal, signal_name, summary)`.
///
/// `running-process` returns `0` on clean exit, negative `-sig` (or
/// shell-style `128 + sig`) when terminated by a Unix signal, and positive
/// non-zero exit codes otherwise.
pub fn describe_wait_code(code: i32) -> (Option<i32>, Option<i32>, Option<String>, String) {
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
        1 => Some("SIGHUP"),
        2 => Some("SIGINT"),
        3 => Some("SIGQUIT"),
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

/// Read at most 8 KiB, excluding text logged before this daemon was spawned.
pub fn read_exit_log_tail(log_path: &Path, log_start: u64) -> Option<String> {
    const LIMIT: u64 = 8 * 1024;
    let mut file = std::fs::File::open(log_path).ok()?;
    let end = file.metadata().ok()?.len();
    let start = log_start.max(end.saturating_sub(LIMIT));
    if start >= end {
        return None;
    }
    file.seek(SeekFrom::Start(start)).ok()?;
    let mut bytes = Vec::new();
    file.take(end - start).read_to_end(&mut bytes).ok()?;
    let text = String::from_utf8_lossy(&bytes);
    let text = if start > log_start {
        text.split_once('\n')
            .map_or(text.as_ref(), |(_, tail)| tail)
    } else {
        text.as_ref()
    };
    let text = text.trim();
    (!text.is_empty()).then(|| text.to_owned())
}

/// Inspect the tail of `daemon-spawn.log` for a recent zccache lock-watchdog
/// diagnostic line so an aborted daemon's watchdog cause is surfaced.
fn extract_watchdog_cause(text: &str) -> Option<String> {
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
/// `<root>/cache/soldr-daemon/last-reaped-exit.json` and append a `daemon_exit`
/// lifecycle record when the daemon could not log its own exit (e.g. SIGKILL /
/// OOM killer / SIGABRT) (soldr#4196, soldr#4222).
pub fn record_reaped_exit(
    paths: &SoldrPaths,
    route: &str,
    pid: u32,
    wait_code: i32,
    daemon_log_path: &Path,
    log_start: u64,
) {
    use soldr_daemon::daemon::lifecycle::{
        has_daemon_exit_for_pid, read_last_daemon_exit, record_daemon_exit, DaemonExitReason,
        DaemonExitRecord, SIGKILL_OOM_HINT,
    };

    let (exit_code, signal, signal_name, summary) = describe_wait_code(wait_code);
    eprintln!("soldr broker: daemon child exited route={route} pid={pid} status={summary}");
    if wait_code == 0 {
        return;
    }
    let log_excerpt = read_exit_log_tail(daemon_log_path, log_start);
    let watchdog_cause = log_excerpt.as_deref().and_then(extract_watchdog_cause);
    let hint = (signal == Some(9)).then(|| SIGKILL_OOM_HINT.to_string());

    if !has_daemon_exit_for_pid(paths, pid) {
        let reason = if signal.is_some() {
            DaemonExitReason::KilledBySignal
        } else {
            DaemonExitReason::ExitStatus
        };
        let mut lifecycle_record = DaemonExitRecord::new(pid, reason);
        lifecycle_record.route = Some(route.to_string());
        lifecycle_record.exit_code = exit_code;
        lifecycle_record.signal = signal;
        lifecycle_record.signal_name = signal_name.clone();
        lifecycle_record.hint = hint.clone();
        lifecycle_record.detail = watchdog_cause.clone();
        record_daemon_exit(paths, &lifecycle_record);
    }

    let own_exit = read_last_daemon_exit(paths).filter(|rec| rec.pid == pid);
    let unix_ms = now_unix_ms();
    let record = DaemonExitSummary {
        pid,
        route: route.to_string(),
        exit_code,
        signal: own_exit.as_ref().and_then(|r| r.signal).or(signal),
        signal_name: own_exit
            .as_ref()
            .and_then(|r| r.signal_name.clone())
            .or(signal_name),
        summary,
        reason: Some(
            own_exit
                .as_ref()
                .map(|r| r.reason.to_string())
                .unwrap_or_else(|| {
                    if signal.is_some() {
                        DaemonExitReason::KilledBySignal.to_string()
                    } else {
                        DaemonExitReason::ExitStatus.to_string()
                    }
                }),
        ),
        sender_pid: own_exit.as_ref().and_then(|r| r.sender_pid),
        in_flight_compiles: own_exit
            .as_ref()
            .map(|r| r.in_flight_compiles)
            .filter(|&n| n > 0),
        hint: own_exit.as_ref().and_then(|r| r.hint.clone()).or(hint),
        watchdog_cause,
        log_excerpt,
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

/// Read a recent abnormal or lifecycle-recorded daemon exit matching `route`,
/// if recorded within [`ATTRIBUTION_MAX_AGE`].
pub fn recent_abnormal_exit(paths: &SoldrPaths, route: &str) -> Option<DaemonExitSummary> {
    recent_abnormal_exit_at(paths, route, now_unix_ms())
}

pub fn recent_abnormal_exit_at(
    paths: &SoldrPaths,
    route: &str,
    now_ms: u64,
) -> Option<DaemonExitSummary> {
    let reaped = std::fs::read(last_exit_path(paths))
        .ok()
        .and_then(|bytes| serde_json::from_slice::<DaemonExitSummary>(&bytes).ok())
        .filter(|record| {
            record.route == route
                && now_ms.saturating_sub(record.unix_ms) <= ATTRIBUTION_MAX_AGE.as_millis() as u64
        });
    let lifecycle = soldr_daemon::daemon::lifecycle::read_last_daemon_exit(paths)
        .filter(|record| {
            let route_matches = record
                .route
                .as_deref()
                .is_none_or(|r| r.is_empty() || r == route);
            route_matches
                && now_ms.saturating_sub(record.ts_ms) <= ATTRIBUTION_MAX_AGE.as_millis() as u64
        })
        .map(|record| {
            let summary = record.describe_short();
            DaemonExitSummary {
                pid: record.pid,
                route: record.route.unwrap_or_else(|| route.to_string()),
                exit_code: record.exit_code,
                signal: record.signal,
                signal_name: record.signal_name,
                summary,
                reason: Some(record.reason.to_string()),
                sender_pid: record.sender_pid,
                in_flight_compiles: (record.in_flight_compiles > 0)
                    .then_some(record.in_flight_compiles),
                hint: record.hint,
                watchdog_cause: record.detail,
                log_excerpt: None,
                unix_ms: record.ts_ms,
            }
        });
    match (reaped, lifecycle) {
        (Some(r), Some(l)) => {
            if r.pid == l.pid || r.unix_ms >= l.unix_ms {
                Some(r)
            } else {
                Some(l)
            }
        }
        (Some(r), None) => Some(r),
        (None, Some(l)) => Some(l),
        (None, None) => None,
    }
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
        let tail = read_exit_log_tail(&log, 0).expect("log tail");
        let cause = extract_watchdog_cause(&tail).expect("watchdog line");
        assert!(cause.contains("zccache: lock hold exceeded"), "{cause}");
    }

    #[test]
    fn daemon_exit_one_attributes_only_the_current_spawn_log() {
        let dir = kernal_api::fs::TemporaryDirectory::new().expect("tempdir");
        let paths = SoldrPaths::with_root(dir.path().to_path_buf());
        let log = dir.path().join("daemon-spawn.log");
        let old_log = "previous child error\n";
        let current_log = "soldr root ownership is busy\n";
        std::fs::write(&log, format!("{old_log}{current_log}")).expect("write log");

        record_reaped_exit(&paths, "route", 1234, 1, &log, old_log.len() as u64);

        let exit = recent_abnormal_exit(&paths, "route").expect("recent exit");
        assert_eq!(exit.pid, 1234);
        assert_eq!(exit.exit_code, Some(1));
        assert_eq!(exit.log_excerpt.as_deref(), Some(current_log.trim()));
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
            reason: Some("killed_by_signal".into()),
            sender_pid: None,
            in_flight_compiles: None,
            hint: None,
            watchdog_cause: Some("zccache: lock hold exceeded its budget.".into()),
            log_excerpt: None,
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

    #[test]
    fn reaped_sigkill_records_killed_by_signal_and_oom_hint_in_lifecycle_log() {
        let dir = kernal_api::fs::TemporaryDirectory::new().expect("tempdir");
        let paths = SoldrPaths::with_root(dir.path().to_path_buf());
        let log = dir.path().join("daemon-spawn.log");
        std::fs::write(&log, "").expect("write log");

        record_reaped_exit(&paths, "soldr-daemon-sigkill", 7777, -9, &log, 0);

        let lifecycle =
            soldr_daemon::daemon::lifecycle::read_last_daemon_exit(&paths).expect("daemon_exit");
        assert_eq!(lifecycle.pid, 7777);
        assert_eq!(
            lifecycle.reason,
            soldr_daemon::daemon::lifecycle::DaemonExitReason::KilledBySignal
        );
        assert_eq!(lifecycle.signal, Some(9));
        assert_eq!(lifecycle.signal_name.as_deref(), Some("SIGKILL"));
        assert!(
            lifecycle
                .hint
                .as_deref()
                .is_some_and(|h| h.contains("dmesg") && h.contains("journalctl")),
            "{:?}",
            lifecycle.hint
        );
        let summary = recent_abnormal_exit(&paths, "soldr-daemon-sigkill").expect("summary");
        assert_eq!(summary.reason.as_deref(), Some("killed_by_signal"));
        assert!(summary.hint.is_some());
    }

    #[test]
    fn recent_abnormal_exit_surfaces_lifecycle_daemon_exit_without_reaped_file() {
        let dir = kernal_api::fs::TemporaryDirectory::new().expect("tempdir");
        let paths = SoldrPaths::with_root(dir.path().to_path_buf());
        let mut exit = soldr_daemon::daemon::lifecycle::DaemonExitRecord::new(
            8888,
            soldr_daemon::daemon::lifecycle::DaemonExitReason::Signal,
        );
        exit.route = Some("soldr-daemon-direct".to_string());
        exit.signal = Some(15);
        exit.signal_name = Some("SIGTERM".to_string());
        exit.sender_pid = Some(12345);
        soldr_daemon::daemon::lifecycle::record_daemon_exit(&paths, &exit);

        let summary = recent_abnormal_exit(&paths, "soldr-daemon-direct").expect("from lifecycle");
        assert_eq!(summary.pid, 8888);
        assert_eq!(summary.reason.as_deref(), Some("signal"));
        assert_eq!(summary.sender_pid, Some(12345));
    }
}
