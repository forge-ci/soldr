//! Structured `daemon_exit` records in the daemon lifecycle journal (soldr#4196).
//!
//! Every daemon exit path — graceful stop, idle timeout, owner exit, broker
//! reap, displacement, missing image, signal with sender PID, panic, RSS
//! ceiling breach, shutdown watchdog expiry, broker-reaped SIGKILL/crash, or
//! successor-detected unclean exit — appends one structured `daemon_exit` JSONL
//! line to `<root>/cache/soldr-daemon/lifecycle.jsonl`.

use super::journal_hygiene::with_lifecycle_journal_lock;
use super::{append_lifecycle_event_with, LifecycleDetails, LifecycleEventKind, LifecycleReason};
use crate::cache_lib::daemon_lifecycle_log_path;
use crate::core::SoldrPaths;
use crate::platform::process::signal::ReceivedSignal;
use serde::{Deserialize, Serialize};
use std::fmt;
use std::fs::{self, OpenOptions};
use std::io::Write as _;
use std::time::{Instant, SystemTime, UNIX_EPOCH};

/// Event name written into `lifecycle.jsonl` for every daemon termination.
pub const DAEMON_EXIT_EVENT: &str = "daemon_exit";

/// Hint attached when a daemon is killed by SIGKILL (signal 9).
pub const SIGKILL_OOM_HINT: &str =
    "process received SIGKILL; check `dmesg` or `journalctl -k` for the OOM killer";

/// Canonical reason for a daemon termination (soldr#4196).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum DaemonExitReason {
    StopRequest,
    IdleTimeout,
    OwnerExited,
    BrokerReap,
    Displaced,
    MissingImage,
    RootOwnerConflict,
    Signal,
    Panic,
    RssCeiling,
    WatchdogExpired,
    KilledBySignal,
    ExitStatus,
    FatalError,
    UnknownUncleanExit,
}

impl DaemonExitReason {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::StopRequest => "stop_request",
            Self::IdleTimeout => "idle_timeout",
            Self::OwnerExited => "owner_exited",
            Self::BrokerReap => "broker_reap",
            Self::Displaced => "displaced",
            Self::MissingImage => "missing_image",
            Self::RootOwnerConflict => "root_owner_conflict",
            Self::Signal => "signal",
            Self::Panic => "panic",
            Self::RssCeiling => "rss_ceiling",
            Self::WatchdogExpired => "watchdog_expired",
            Self::KilledBySignal => "killed_by_signal",
            Self::ExitStatus => "exit_status",
            Self::FatalError => "fatal_error",
            Self::UnknownUncleanExit => "unknown_unclean_exit",
        }
    }
}

impl fmt::Display for DaemonExitReason {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

/// Structured record appended to `lifecycle.jsonl` when a daemon exits.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct DaemonExitRecord {
    pub event: String,
    pub ts_ms: u64,
    pub pid: u32,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub generation: Option<u64>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub route: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub uptime_secs: Option<u64>,
    pub reason: DaemonExitReason,
    #[serde(default)]
    pub in_flight_compiles: u32,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub requester_pid: Option<u32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub requester_exe: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub signal: Option<i32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub signal_name: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub sender_pid: Option<u32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub exit_code: Option<i32>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub panic_message: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub panic_location: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub panic_thread: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub hint: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub detail: Option<String>,
}

impl DaemonExitRecord {
    pub fn new(pid: u32, reason: DaemonExitReason) -> Self {
        Self {
            event: DAEMON_EXIT_EVENT.to_string(),
            ts_ms: now_unix_ms(),
            pid,
            generation: None,
            route: current_route_name(),
            uptime_secs: None,
            reason,
            in_flight_compiles: 0,
            requester_pid: None,
            requester_exe: None,
            signal: None,
            signal_name: None,
            sender_pid: None,
            exit_code: None,
            panic_message: None,
            panic_location: None,
            panic_thread: None,
            hint: None,
            detail: None,
        }
    }

    pub fn from_identity(identity: &ExitIdentity, reason: DaemonExitReason) -> Self {
        let mut record = Self::new(identity.pid, reason);
        record.generation = identity.generation;
        record.route = identity.route.clone().or(record.route);
        record.uptime_secs = Some(identity.started_at.elapsed().as_secs());
        record.in_flight_compiles =
            u32::try_from(crate::daemon::inflight_compiles::count()).unwrap_or(u32::MAX);
        record
    }

    /// One-line human summary for `soldr daemon status`, `soldr doctor`, and
    /// compile-cut diagnostics.
    pub fn describe_short(&self) -> String {
        let mut parts = vec![format!("reason={}", self.reason)];
        if let Some(sig_name) = &self.signal_name {
            match self.signal {
                Some(sig) => parts.push(format!("signal={sig_name}({sig})")),
                None => parts.push(format!("signal={sig_name}")),
            }
        } else if let Some(sig) = self.signal {
            parts.push(format!("signal={sig}"));
        }
        if let Some(sender) = self.sender_pid {
            parts.push(format!("sender_pid={sender}"));
        }
        if let Some(req) = self.requester_pid {
            parts.push(format!("requester_pid={req}"));
        }
        if let Some(code) = self.exit_code {
            parts.push(format!("exit_code={code}"));
        }
        if let Some(uptime) = self.uptime_secs {
            parts.push(format!("uptime={uptime}s"));
        }
        if self.in_flight_compiles > 0 {
            parts.push(format!("in_flight_compiles={}", self.in_flight_compiles));
        }
        if let Some(msg) = &self.panic_message {
            parts.push(format!("panic={msg}"));
        }
        if let Some(loc) = &self.panic_location {
            parts.push(format!("at={loc}"));
        }
        if let Some(detail) = &self.detail {
            parts.push(format!("detail={detail}"));
        }
        if let Some(hint) = &self.hint {
            parts.push(format!("hint={hint}"));
        }
        parts.join(" ")
    }

    /// True when this record describes a clean graceful exit with zero
    /// compiles cut (soldr#5665).
    #[must_use]
    pub fn is_clean_exit(&self) -> bool {
        self.in_flight_compiles == 0
            && matches!(
                self.reason,
                DaemonExitReason::StopRequest
                    | DaemonExitReason::IdleTimeout
                    | DaemonExitReason::OwnerExited
                    | DaemonExitReason::BrokerReap
                    | DaemonExitReason::MissingImage
            )
    }
}

/// Minimal typed envelope for inspecting `lifecycle.jsonl` event kinds.
#[derive(Deserialize)]
struct LifecycleEventEnvelope {
    event: super::event_kind::LifecycleEventKind,
}

/// Return true when the latest lifecycle journal state for `paths` shows
/// either a clean zero-compile daemon exit or an in-progress graceful shutdown
/// (never a crash, signal kill, watchdog expiry, cut compile, or live `spawn`
/// without a shutdown) (soldr#5665).
pub fn daemon_lifecycle_shows_clean_shutdown(paths: &SoldrPaths) -> bool {
    use super::event_kind::LifecycleEventKind;

    let Ok(content) = fs::read_to_string(daemon_lifecycle_log_path(paths)) else {
        return false;
    };
    let mut saw_graceful_marker = false;
    for line in content.lines().rev() {
        let Ok(envelope) = serde_json::from_str::<LifecycleEventEnvelope>(line) else {
            continue;
        };
        match envelope.event {
            LifecycleEventKind::DiedIdle | LifecycleEventKind::DiedShutdown => {
                saw_graceful_marker = true;
            }
            LifecycleEventKind::DaemonExit => {
                return serde_json::from_str::<DaemonExitRecord>(line)
                    .ok()
                    .is_some_and(|record| record.is_clean_exit());
            }
            LifecycleEventKind::ShutdownRequested
            | LifecycleEventKind::BrokerReapRequested
            | LifecycleEventKind::ShutdownPhaseEventBatcher
            | LifecycleEventKind::ShutdownPhaseCompileService
            | LifecycleEventKind::ShutdownPhaseDurability
            | LifecycleEventKind::ShutdownPhaseMaintenance => {
                return true;
            }
            LifecycleEventKind::Spawn => {
                return saw_graceful_marker;
            }
            LifecycleEventKind::DiedPanic
            | LifecycleEventKind::DiedSignalFast
            | LifecycleEventKind::Exit
            | LifecycleEventKind::ShutdownCutCompiles
            | LifecycleEventKind::ShutdownWatchdogExpired
            | LifecycleEventKind::DisplaceStaleRequested
            | LifecycleEventKind::DrainTimeout
            | LifecycleEventKind::PreviousDaemonVanishedWithoutAck
            | LifecycleEventKind::DisplaceKillFallback
            | LifecycleEventKind::UncleanShutdownDetected => {
                return false;
            }
        }
    }
    saw_graceful_marker
}

/// Lightweight daemon identity captured at startup for hooks and watchdogs.
#[derive(Debug, Clone)]
pub struct ExitIdentity {
    pub pid: u32,
    pub generation: Option<u64>,
    pub route: Option<String>,
    pub started_at: Instant,
}

impl ExitIdentity {
    pub fn for_current_daemon(generation: Option<u64>, started_at: Instant) -> Self {
        Self {
            pid: std::process::id(),
            generation,
            route: current_route_name(),
            started_at,
        }
    }
}

/// Cause recorded by whichever task triggered graceful shutdown.
#[derive(Debug, Clone)]
pub enum ShutdownCause {
    StopRequest {
        requester_pid: Option<u32>,
        requester_exe: Option<String>,
    },
    IdleTimeout,
    OwnerExited {
        owner_pid: u32,
    },
    MissingImage,
    Signal(ReceivedSignal),
}

pub fn current_route_name() -> Option<String> {
    soldr_core::core::EnvKey::SoldrBrokerService
        .var()
        .ok()
        .filter(|value| !value.is_empty())
}

fn now_unix_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_millis() as u64)
        .unwrap_or(0)
}

/// Append a structured `daemon_exit` record to `lifecycle.jsonl`.
///
/// Logs loudly to stderr if `in_flight_compiles > 0` (soldr#4196).
pub fn record_daemon_exit(paths: &SoldrPaths, record: &DaemonExitRecord) {
    if record.in_flight_compiles > 0 {
        eprintln!(
            "soldr-daemon: ERROR: daemon pid={} exiting with {} in-flight compile(s) ({})",
            record.pid,
            record.in_flight_compiles,
            record.describe_short(),
        );
    }
    let Ok(line) = serde_json::to_string(record) else {
        return;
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

/// Record a graceful-shutdown `daemon_exit` using `cause` (upgrading
/// `StopRequest` to `Displaced` or `BrokerReap` when a matching request event
/// was just logged for this PID).
pub fn record_graceful_exit(
    paths: &SoldrPaths,
    identity: &ExitIdentity,
    cause: Option<&ShutdownCause>,
) {
    let mut record = match cause {
        Some(ShutdownCause::IdleTimeout) => {
            DaemonExitRecord::from_identity(identity, DaemonExitReason::IdleTimeout)
        }
        Some(ShutdownCause::OwnerExited { owner_pid }) => {
            let mut rec = DaemonExitRecord::from_identity(identity, DaemonExitReason::OwnerExited);
            rec.detail = Some(format!("owner pid {owner_pid} exited"));
            rec
        }
        Some(ShutdownCause::MissingImage) => {
            DaemonExitRecord::from_identity(identity, DaemonExitReason::MissingImage)
        }
        Some(ShutdownCause::Signal(sig)) => {
            let mut rec = DaemonExitRecord::from_identity(identity, DaemonExitReason::Signal);
            rec.signal = Some(sig.signal);
            rec.signal_name = Some(sig.name.to_string());
            rec.sender_pid = sig.sender_pid;
            rec
        }
        Some(ShutdownCause::StopRequest {
            requester_pid,
            requester_exe,
        }) => {
            let reason =
                classify_stop_request_reason(paths, identity.pid, requester_exe.as_deref());
            let mut rec = DaemonExitRecord::from_identity(identity, reason);
            rec.requester_pid = *requester_pid;
            rec.requester_exe = requester_exe.clone();
            rec
        }
        None => {
            let reason = classify_stop_request_reason(paths, identity.pid, None);
            DaemonExitRecord::from_identity(identity, reason)
        }
    };
    record.exit_code = Some(0);
    record_daemon_exit(paths, &record);
}

/// Inspect the tail of `lifecycle.jsonl` and requester executable to
/// distinguish explicit `stop_request` from displacement
/// (`displace-stale-requested`) or broker reaping (`broker-reap-requested` or
/// `soldr-broker` peer) targeting `pid`.
fn classify_stop_request_reason(
    paths: &SoldrPaths,
    pid: u32,
    requester_exe: Option<&str>,
) -> DaemonExitReason {
    if let Ok(content) = fs::read_to_string(daemon_lifecycle_log_path(paths)) {
        let target_needle = format!("\"target_pid\":{pid}");
        for line in content.lines().rev().take(32) {
            if !line.contains(&target_needle) {
                continue;
            }
            if line.contains("\"event\":\"broker-reap-requested\"") {
                return DaemonExitReason::BrokerReap;
            }
            if line.contains("\"event\":\"displace-stale-requested\"") {
                return DaemonExitReason::Displaced;
            }
        }
    }
    if requester_exe
        .and_then(|exe| std::path::Path::new(exe).file_stem())
        .and_then(|stem| stem.to_str())
        .is_some_and(|stem| stem.eq_ignore_ascii_case("soldr-broker"))
    {
        return DaemonExitReason::BrokerReap;
    }
    DaemonExitReason::StopRequest
}

/// Install the daemon panic hook that records both `daemon_exit` (with panic
/// message, location, thread name, and in-flight compile count) and legacy
/// `died-panic` before delegating to the previous hook.
pub fn install_daemon_panic_hook(paths: SoldrPaths, identity: ExitIdentity) {
    let default_hook = std::panic::take_hook();
    std::panic::set_hook(Box::new(move |info| {
        let mut record = DaemonExitRecord::from_identity(&identity, DaemonExitReason::Panic);
        record.panic_message = Some(extract_panic_message(info));
        record.panic_location = info
            .location()
            .map(|loc| format!("{}:{}:{}", loc.file(), loc.line(), loc.column()));
        record.panic_thread = std::thread::current().name().map(str::to_string);
        record.exit_code = Some(101);
        record_daemon_exit(&paths, &record);
        append_lifecycle_event_with(
            &paths,
            LifecycleEventKind::DiedPanic,
            LifecycleDetails {
                reason: Some(LifecycleReason::Panic),
                ..LifecycleDetails::recording_daemon_identity()
            },
        );
        default_hook(info);
    }));
}

fn extract_panic_message(info: &std::panic::PanicHookInfo<'_>) -> String {
    if let Some(s) = info.payload().downcast_ref::<&str>() {
        (*s).to_string()
    } else if let Some(s) = info.payload().downcast_ref::<String>() {
        s.clone()
    } else {
        "non-string panic payload".to_string()
    }
}

/// Return true if `lifecycle.jsonl` already has a `daemon_exit` event for `pid`.
pub fn has_daemon_exit_for_pid(paths: &SoldrPaths, pid: u32) -> bool {
    let Ok(content) = fs::read_to_string(daemon_lifecycle_log_path(paths)) else {
        return false;
    };
    content
        .lines()
        .rev()
        .any(|line| parse_daemon_exit_line(line).is_some_and(|record| record.pid == pid))
}

/// Read the most recent `daemon_exit` record in `lifecycle.jsonl`.
pub fn read_last_daemon_exit(paths: &SoldrPaths) -> Option<DaemonExitRecord> {
    read_previous_generation_exit(paths, None)
}

/// Read the most recent `daemon_exit` record in `lifecycle.jsonl`, optionally
/// excluding `current_pid` so a live daemon reports the previous generation's exit.
pub fn read_previous_generation_exit(
    paths: &SoldrPaths,
    current_pid: Option<u32>,
) -> Option<DaemonExitRecord> {
    let content = fs::read_to_string(daemon_lifecycle_log_path(paths)).ok()?;
    content.lines().rev().find_map(|line| {
        let record = parse_daemon_exit_line(line)?;
        if current_pid.is_some_and(|pid| record.pid == pid) {
            return None;
        }
        Some(record)
    })
}

fn parse_daemon_exit_line(line: &str) -> Option<DaemonExitRecord> {
    if !line.contains("\"event\":\"daemon_exit\"") {
        return None;
    }
    let record: DaemonExitRecord = serde_json::from_str(line).ok()?;
    (record.event == DAEMON_EXIT_EVENT).then_some(record)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::core::SoldrPaths;

    #[test]
    fn record_and_read_back_daemon_exit_round_trips_all_fields() {
        let temp = kernal_api::fs::TemporaryDirectory::new().unwrap();
        let paths = SoldrPaths::with_root(temp.path().to_path_buf());
        let mut record = DaemonExitRecord::new(4242, DaemonExitReason::Signal);
        record.generation = Some(1_795_301_976_327);
        record.route = Some("soldr-daemon-test".to_string());
        record.uptime_secs = Some(600);
        record.in_flight_compiles = 3;
        record.signal = Some(15);
        record.signal_name = Some("SIGTERM".to_string());
        record.sender_pid = Some(9999);
        record.exit_code = Some(1);
        record_daemon_exit(&paths, &record);

        assert!(has_daemon_exit_for_pid(&paths, 4242));
        assert!(!has_daemon_exit_for_pid(&paths, 1111));
        let loaded = read_last_daemon_exit(&paths).expect("exit record");
        assert_eq!(loaded, record);
        let summary = loaded.describe_short();
        assert!(summary.contains("reason=signal"), "{summary}");
        assert!(summary.contains("signal=SIGTERM(15)"), "{summary}");
        assert!(summary.contains("sender_pid=9999"), "{summary}");
        assert!(summary.contains("in_flight_compiles=3"), "{summary}");
    }

    #[test]
    fn graceful_stop_classifies_broker_reap_and_displacement_from_journal() {
        let temp = kernal_api::fs::TemporaryDirectory::new().unwrap();
        let paths = SoldrPaths::with_root(temp.path().to_path_buf());
        let identity = ExitIdentity {
            pid: 5150,
            generation: Some(123),
            route: Some("route-a".to_string()),
            started_at: Instant::now(),
        };
        let cause = ShutdownCause::StopRequest {
            requester_pid: Some(77),
            requester_exe: Some("/bin/broker".to_string()),
        };

        append_lifecycle_event_with(
            &paths,
            LifecycleEventKind::BrokerReapRequested,
            LifecycleDetails {
                target_pid: Some(5150),
                ..LifecycleDetails::default()
            },
        );
        record_graceful_exit(&paths, &identity, Some(&cause));
        let loaded = read_last_daemon_exit(&paths).expect("reap exit");
        assert_eq!(loaded.reason, DaemonExitReason::BrokerReap);
        assert_eq!(loaded.requester_pid, Some(77));

        append_lifecycle_event_with(
            &paths,
            LifecycleEventKind::DisplaceStaleRequested,
            LifecycleDetails {
                target_pid: Some(5150),
                ..LifecycleDetails::default()
            },
        );
        record_graceful_exit(&paths, &identity, Some(&cause));
        let loaded = read_last_daemon_exit(&paths).expect("displace exit");
        assert_eq!(loaded.reason, DaemonExitReason::Displaced);
    }

    #[test]
    fn read_previous_generation_exit_skips_current_pid() {
        let temp = kernal_api::fs::TemporaryDirectory::new().unwrap();
        let paths = SoldrPaths::with_root(temp.path().to_path_buf());
        record_daemon_exit(
            &paths,
            &DaemonExitRecord::new(100, DaemonExitReason::IdleTimeout),
        );
        record_daemon_exit(
            &paths,
            &DaemonExitRecord::new(200, DaemonExitReason::StopRequest),
        );

        let prev = read_previous_generation_exit(&paths, Some(200)).expect("previous");
        assert_eq!(prev.pid, 100);
        assert_eq!(prev.reason, DaemonExitReason::IdleTimeout);
    }

    #[test]
    fn detect_unclean_shutdown_records_unknown_unclean_exit() {
        let temp = kernal_api::fs::TemporaryDirectory::new().unwrap();
        let paths = SoldrPaths::with_root(temp.path().to_path_buf());
        let daemon_dir = crate::cache_lib::soldr_daemon_dir(&paths);
        fs::create_dir_all(&daemon_dir).unwrap();
        // Write a legacy daemon.pid naming an impossible dead PID without any exit event.
        fs::write(
            daemon_dir.join("daemon.pid"),
            "99999999\n/nonexistent/soldr\n",
        )
        .unwrap();

        super::super::detect_unclean_shutdown(&paths);
        let exit = read_last_daemon_exit(&paths).expect("unknown_unclean_exit record");
        assert_eq!(exit.pid, 99_999_999);
        assert_eq!(exit.reason, DaemonExitReason::UnknownUncleanExit);
    }

    #[test]
    fn daemon_lifecycle_shows_clean_shutdown_distinguishes_clean_from_unclean() {
        use super::super::{append_lifecycle_event, LifecycleEventKind};

        let temp = kernal_api::fs::TemporaryDirectory::new().unwrap();
        let paths = SoldrPaths::with_root(temp.path().to_path_buf());
        assert!(!daemon_lifecycle_shows_clean_shutdown(&paths));

        // Live daemon with no shutdown recorded -> not clean shutdown (e.g. SIGKILL/OOM).
        append_lifecycle_event(&paths, LifecycleEventKind::Spawn);
        assert!(!daemon_lifecycle_shows_clean_shutdown(&paths));

        // In-progress graceful shutdown -> clean shutdown.
        append_lifecycle_event(&paths, LifecycleEventKind::ShutdownPhaseCompileService);
        assert!(daemon_lifecycle_shows_clean_shutdown(&paths));

        // Completed clean idle exit -> clean shutdown.
        record_daemon_exit(
            &paths,
            &DaemonExitRecord::new(101, DaemonExitReason::IdleTimeout),
        );
        append_lifecycle_event(&paths, LifecycleEventKind::DiedIdle);
        assert!(daemon_lifecycle_shows_clean_shutdown(&paths));

        // New daemon started and died by signal -> NOT clean shutdown.
        append_lifecycle_event(&paths, LifecycleEventKind::Spawn);
        record_daemon_exit(
            &paths,
            &DaemonExitRecord::new(102, DaemonExitReason::Signal),
        );
        append_lifecycle_event(&paths, LifecycleEventKind::DiedSignalFast);
        assert!(!daemon_lifecycle_shows_clean_shutdown(&paths));

        // Graceful shutdown that cut in-flight compiles -> NOT clean shutdown.
        append_lifecycle_event(&paths, LifecycleEventKind::Spawn);
        let mut cut = DaemonExitRecord::new(103, DaemonExitReason::StopRequest);
        cut.in_flight_compiles = 2;
        record_daemon_exit(&paths, &cut);
        append_lifecycle_event(&paths, LifecycleEventKind::DiedShutdown);
        assert!(!daemon_lifecycle_shows_clean_shutdown(&paths));
    }
}
