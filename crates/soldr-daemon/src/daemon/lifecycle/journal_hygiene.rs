//! Journal hygiene for the daemon lifecycle log (soldr#2436): rotation bound
//! and successor-side unclean-shutdown detection.

use super::*;

/// Shared typed reader row for `soldr-daemon/lifecycle.jsonl` (soldr#5753).
///
/// Covers both [`LifecycleEvent`] and [`DaemonExitRecord`] JSONL entries so
/// readers inspect typed fields without `serde_json::Value` or raw JSON
/// substring checks.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub(crate) struct LifecycleJournalRow {
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) ts_ms: Option<i64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) pid: Option<u32>,
    pub(crate) event: LifecycleEventKind,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) target_pid: Option<u32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) target_generation: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) target_endpoint: Option<String>,
}

impl LifecycleJournalRow {
    pub(crate) fn parse(line: &str) -> Option<Self> {
        serde_json::from_str(line).ok()
    }

    pub(crate) const fn mentions_pid(&self, pid: u32) -> bool {
        matches!(self.pid, Some(p) if p == pid) || matches!(self.target_pid, Some(p) if p == pid)
    }
}

/// Rotation rule (soldr#2436 D1): the lifecycle journal is append-only
/// diagnostics, so bound it at daemon start — over 10,000 lines truncate
/// to the newest 5,000. Best-effort: a failed rotation never blocks
/// startup.
///
/// soldr#3643: rotation and appenders serialize on a sibling
/// `<journal>.lock` file (`with_lifecycle_journal_lock`), and the rotated
/// content goes to `<journal>.tmp` then is renamed over the journal, so a
/// line appended between the read and the write is no longer dropped and a
/// failed write can no longer leave a truncated journal.
const LIFECYCLE_ROTATE_THRESHOLD: usize = 10_000;
const LIFECYCLE_ROTATE_KEEP: usize = 5_000;

/// Run `f` holding an exclusive advisory lock on `<journal>.lock`.
/// Best-effort: if the lock cannot be opened or taken, `f` runs unlocked.
/// The lock is released when the file handle drops.
pub(super) fn with_lifecycle_journal_lock<T>(path: &Path, f: impl FnOnce() -> T) -> T {
    let mut lock_name = path
        .file_name()
        .map(|n| n.to_os_string())
        .unwrap_or_default();
    lock_name.push(".lock");
    let lock_path = path.with_file_name(lock_name);
    if let Some(parent) = lock_path.parent() {
        let _ = fs::create_dir_all(parent);
    }
    let guard = OpenOptions::new()
        .create(true)
        .truncate(false)
        .write(true)
        .open(&lock_path)
        // Bounded: daemon worker threads must not stall behind a stopped
        // process; past the bound this proceeds unlocked, as on any error.
        .and_then(|file| {
            crate::platform::wait::lock_exclusive_for(&file, std::time::Duration::from_secs(2))
                .map(|()| file)
        });
    if let Err(err) = &guard {
        eprintln!("soldr: lifecycle journal lock unavailable: {err}");
    }
    let result = f();
    drop(guard);
    result
}

pub fn rotate_lifecycle_journal(paths: &SoldrPaths) {
    let path = daemon_lifecycle_log_path(paths);
    with_lifecycle_journal_lock(&path, || {
        let Ok(content) = fs::read_to_string(&path) else {
            return;
        };
        let lines: Vec<&str> = content.lines().collect();
        if lines.len() <= LIFECYCLE_ROTATE_THRESHOLD {
            return;
        }
        let keep = &lines[lines.len() - LIFECYCLE_ROTATE_KEEP..];
        let mut rotated = keep.join("\n");
        rotated.push('\n');
        let mut tmp_name = path
            .file_name()
            .map(|n| n.to_os_string())
            .unwrap_or_default();
        tmp_name.push(".tmp");
        let tmp = path.with_file_name(tmp_name);
        if let Err(err) = fs::write(&tmp, rotated).and_then(|()| fs::rename(&tmp, &path)) {
            eprintln!("soldr: lifecycle journal rotation failed: {err}");
            let _ = fs::remove_file(&tmp);
        }
    });
}

/// Successor-side unclean-shutdown detection (soldr#2436 D3): at daemon
/// start, a pid file naming a dead process that never wrote an exit
/// record means the previous daemon died un-drained (SIGKILL, OOM,
/// TerminateProcess) — exactly the transitions that lose in-memory
/// compile contexts. Record it so restart forensics stop dead-ending.
pub fn detect_unclean_shutdown(paths: &SoldrPaths) {
    // Modern daemons publish a broker route claim; releases ≤0.8.29 wrote
    // the two-line daemon.pid. Either artifact naming a dead pid counts.
    let claimed_pid = crate::daemon::backend_handle_adoption::read_broker_route_claim(paths)
        .ok()
        .flatten()
        .map(|claim| claim.pid);
    let legacy_pid = read_legacy_daemon_pid_identity(paths).map(|(pid, _)| pid);
    let Some(dead_pid) = claimed_pid.or(legacy_pid) else {
        return;
    };
    if pid_is_alive(dead_pid) {
        return;
    }
    let journal = fs::read_to_string(daemon_lifecycle_log_path(paths)).unwrap_or_default();
    let has_exit_record = journal.lines().any(|line| {
        LifecycleJournalRow::parse(line)
            .is_some_and(|row| row.pid == Some(dead_pid) && row.event.is_exit_record())
    });
    if has_exit_record {
        return;
    }
    let mut exit = DaemonExitRecord::new(dead_pid, DaemonExitReason::UnknownUncleanExit);
    exit.detail = Some("previous daemon exited without writing a daemon_exit record".to_string());
    record_daemon_exit(paths, &exit);
    append_lifecycle_event_with(
        paths,
        super::LifecycleEventKind::UncleanShutdownDetected,
        LifecycleDetails {
            target_pid: Some(dead_pid),
            ..LifecycleDetails::recording_daemon_identity()
        },
    );
}

#[derive(Serialize)]
struct LifecycleEvent {
    ts_ms: i64,
    pid: u32,
    event: LifecycleEventKind,
    #[serde(flatten)]
    details: LifecycleDetails,
}

/// Record a lifecycle event carrying no attribution.
pub fn append_lifecycle_event(paths: &SoldrPaths, event: LifecycleEventKind) {
    append_lifecycle_event_with(paths, event, LifecycleDetails::default());
}

/// Record a lifecycle event with typed attribution (soldr#1808, soldr#5136).
pub fn append_lifecycle_event_with(
    paths: &SoldrPaths,
    event: LifecycleEventKind,
    details: LifecycleDetails,
) {
    let pid = std::process::id();
    let ts_ms = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_millis() as i64)
        .unwrap_or(0);
    let line = match serde_json::to_string(&LifecycleEvent {
        ts_ms,
        pid,
        event,
        details,
    }) {
        Ok(s) => s,
        Err(_) => return,
    };
    let path = daemon_lifecycle_log_path(paths);
    if let Some(parent) = path.parent() {
        let _ = fs::create_dir_all(parent);
    }
    with_lifecycle_journal_lock(&path, || {
        if let Ok(mut f) = OpenOptions::new().create(true).append(true).open(&path) {
            let _ = writeln!(f, "{line}");
        }
    });
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn lifecycle_journal_row_round_trips_event_and_daemon_exit_rows() {
        let row = LifecycleJournalRow {
            ts_ms: Some(1_700_000_000_000),
            pid: Some(1234),
            event: LifecycleEventKind::ShutdownPhaseCompileService,
            target_pid: Some(5678),
            target_generation: Some(99),
            target_endpoint: Some("/tmp/d.control.sock".into()),
        };
        let encoded = serde_json::to_string(&row).expect("serialize row");
        let decoded = LifecycleJournalRow::parse(&encoded).expect("parse row");
        assert_eq!(decoded, row);
        assert!(decoded.mentions_pid(1234));
        assert!(decoded.mentions_pid(5678));
        assert!(!decoded.mentions_pid(9999));

        let exit = DaemonExitRecord::new(4242, DaemonExitReason::IdleTimeout);
        let exit_json = serde_json::to_string(&exit).expect("serialize exit");
        let exit_row = LifecycleJournalRow::parse(&exit_json).expect("parse exit row");
        assert_eq!(exit_row.event, LifecycleEventKind::DaemonExit);
        assert_eq!(exit_row.pid, Some(4242));
        assert!(exit_row.event.is_exit_record());
    }
}
