//! Admission-aware compile supervision (soldr#4186).
//! Queueing is healthy while the selected daemon admits or completes work.
//! A daemon-wide no-progress interval produces bounded evidence and fails
//! loudly. Host admission alone does not prove compiler execution: zccache's
//! final shared/exclusive resource gate lies behind that boundary. CPU time
//! accumulating anywhere in the daemon's process tree (the daemon and its
//! compiler children) is progress too: one long compile on a loaded host can
//! run past the threshold without any admission or completion (soldr#4186).

use std::future::Future;
use std::time::Duration;

const DEFAULT_STALL_DUMP: Duration = Duration::from_secs(300);

/// Dump interval from the env value; `None` disables (`0`). An unparsable
/// value falls back to the default rather than silently disabling.
pub(crate) fn stall_dump_interval(raw: Option<&str>) -> Option<Duration> {
    match raw.map(str::trim).filter(|v| !v.is_empty()) {
        None => Some(DEFAULT_STALL_DUMP),
        Some(value) => match value.parse::<u64>() {
            Ok(0) => None,
            Ok(secs) => Some(Duration::from_secs(secs)),
            Err(_) => Some(DEFAULT_STALL_DUMP),
        },
    }
}

/// Await `work`, calling `on_stall(elapsed)` each time `interval` passes
/// without it completing.
#[cfg(test)]
pub(crate) async fn await_with_stall_hook<F, H, Fut>(
    work: F,
    interval: Option<Duration>,
    mut on_stall: H,
) -> F::Output
where
    F: Future,
    H: FnMut(Duration) -> Fut,
    Fut: Future<Output = ()>,
{
    let Some(interval) = interval else {
        return work.await;
    };
    kernal_api::rt::tokio::pin!(work);
    let mut elapsed = Duration::ZERO;
    loop {
        kernal_api::rt::tokio::select! {
            output = &mut work => return output,
            () = kernal_api::rt::tokio::time::sleep(interval) => {
                elapsed += interval;
                on_stall(elapsed).await;
            }
        }
    }
}

/// Await a compile reply with admission-aware daemon liveness checks.
#[cfg(test)]
#[expect(
    dead_code,
    reason = "test helper convenience wrapper for await_compile_reply_inner"
)]
pub(crate) async fn await_compile_reply<F: Future>(work: F) -> std::io::Result<F::Output> {
    await_compile_reply_inner(None, None, work).await
}

/// Await a compile reply routed to `service_name` (soldr#3997) with periodic
/// wait diagnostics and admission-aware daemon liveness checks.
pub(crate) async fn await_compile_reply_for_service<F: Future>(
    service_name: &str,
    argv: &[String],
    work: F,
) -> std::io::Result<F::Output> {
    let label = compile_wait_label(argv);
    await_compile_reply_inner(Some(service_name), label.as_deref(), work).await
}

async fn await_compile_reply_inner<F: Future>(
    service_name: Option<&str>,
    compile_label: Option<&str>,
    work: F,
) -> std::io::Result<F::Output> {
    let Some(threshold) = stall_dump_interval(
        crate::core::EnvKey::SoldrCompileStallDumpSecs
            .var()
            .ok()
            .as_deref(),
    ) else {
        return Ok(work.await);
    };
    kernal_api::rt::tokio::pin!(work);
    let started = std::time::Instant::now();
    let mut classifier = StallClassifier::default();
    let token = std::process::id().to_string();
    let mut last_notice_secs: u64 = 0;
    let mut disconnected_since = None;
    let service_owned = service_name.map(str::to_owned);
    loop {
        kernal_api::rt::tokio::select! {
            biased;
            output = &mut work => return Ok(output),
            () = kernal_api::rt::tokio::time::sleep(Duration::from_secs(5).min(threshold)) => {}
        }
        let probe_started = std::time::Instant::now();
        let since = disconnected_since.unwrap_or(probe_started);
        let budget =
            crate::session_transport::compile_liveness_deadline().saturating_sub(since.elapsed());
        let service_for_probe = service_owned.clone();
        let probe = kernal_api::rt::tokio::task::spawn_blocking(move || {
            daemon_progress_for_service(service_for_probe.as_deref())
        });
        let status = kernal_api::rt::tokio::select! {
            biased;
            output = &mut work => return Ok(output),
            result = kernal_api::rt::tokio::time::timeout(budget, probe) => result
                .map_err(|elapsed| std::io::Error::new(std::io::ErrorKind::TimedOut, elapsed))
                .and_then(|r| r.map_err(std::io::Error::other))
                .and_then(|r| r),
        };
        let status = match status {
            Ok(status) => {
                disconnected_since = None;
                status
            }
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {
                disconnected_since = None;
                continue;
            }
            // soldr#4354: a slow reply is "no information", never a dead
            // daemon. A busy daemon on a loaded host can exceed the 2 s
            // status bound for long stretches while compiling normally.
            Err(error) if !counts_as_disconnect(&error) => continue,
            Err(error) => {
                let since = disconnected_since.get_or_insert(probe_started);
                if since.elapsed() < crate::session_transport::compile_liveness_deadline() {
                    continue;
                }
                let message = format!(
                    "soldr: daemon progress connection is unavailable: {error}; run `soldr daemon status`, `soldr logs paths`, then `soldr daemon stop` and `soldr daemon start`"
                );
                eprintln!("\x1b[31m{message}\x1b[0m");
                return Err(std::io::Error::new(std::io::ErrorKind::TimedOut, message));
            }
        };
        let daemon_pid = status.pid;
        let cpu_ticks = kernal_api::rt::tokio::task::spawn_blocking(move || {
            crate::platform::process::cpu_ticks::process_tree_cpu_ticks(daemon_pid)
        })
        .await
        .ok()
        .flatten();
        let elapsed = classifier.observe(&status, &token, threshold, cpu_ticks);
        let waited_total = started.elapsed().as_secs();
        if waited_total >= last_notice_secs.saturating_add(60) {
            if let Some(notice) = format_wait_notice(&status, &token, compile_label, waited_total) {
                eprintln!("\x1b[2m{notice}\x1b[0m");
                last_notice_secs = waited_total;
            }
        }
        if let Some(reason) = elapsed {
            let dump = kernal_api::rt::tokio::task::spawn_blocking(|| {
                let paths = crate::core::SoldrPaths::new().map_err(std::io::Error::other)?;
                crate::cook_watchdog_dump::write_stall_dump(&paths, "compile-reply")
            })
            .await;
            let message = format!(
                "soldr: {reason}; diagnostic dump: {dump:?}. Run `soldr daemon status`, `soldr logs paths`, then `soldr daemon stop` and `soldr daemon start` for recovery"
            );
            eprintln!("\x1b[31m{message}\x1b[0m");
            return Err(std::io::Error::new(std::io::ErrorKind::TimedOut, message));
        }
    }
}

/// Build a compact `compiler source` label from argv for wait diagnostics (soldr#3997).
pub(crate) fn compile_wait_label(argv: &[String]) -> Option<String> {
    let tool = std::path::Path::new(argv.first()?.as_str())
        .file_name()
        .and_then(|n| n.to_str())
        .unwrap_or("compiler");
    let source = argv
        .iter()
        .skip(1)
        .rev()
        .find(|arg| {
            !arg.starts_with('-')
                && (arg.ends_with(".c")
                    || arg.ends_with(".cc")
                    || arg.ends_with(".cpp")
                    || arg.ends_with(".cxx")
                    || arg.ends_with(".rs"))
        })
        .and_then(|p| std::path::Path::new(p).file_name())
        .and_then(|n| n.to_str());
    Some(match source {
        Some(src) => format!("{tool} {src}"),
        None => tool.to_string(),
    })
}

/// Format a periodic wait diagnostic for queued or long-running compiles (soldr#3997).
fn format_wait_notice(
    status: &crate::daemon::protocol::StatusInfo,
    token: &str,
    compile_label: Option<&str>,
    waited_total_secs: u64,
) -> Option<String> {
    let a = status.admission.as_ref()?;
    let label = compile_label
        .filter(|s| !s.is_empty())
        .map(|s| format!(" [{s}]"))
        .unwrap_or_default();
    if let Some(wait) = a.waits.iter().find(|w| w.token == token && w.phase < 2) {
        return Some(format!(
            "soldr: queued for a compile slot{label} (#{} of {}, {} running, waited {}s)",
            wait.position, a.queued, a.running, wait.waited_secs
        ));
    }
    Some(format!(
        "soldr: still waiting on compile{label} (waited {waited_total_secs}s, {} running, {} queued, daemon admissions={} completions={})",
        a.running, a.queued, a.admissions, a.completions
    ))
}

pub(crate) fn daemon_progress_for_service(
    service_name: Option<&str>,
) -> std::io::Result<crate::daemon::protocol::StatusInfo> {
    match service_name.filter(|s| !s.is_empty()) {
        Some(service) => {
            crate::broker_control_transport::with_service_override(service, daemon_progress)
        }
        None => daemon_progress(),
    }
}

pub(crate) fn daemon_progress() -> std::io::Result<crate::daemon::protocol::StatusInfo> {
    let paths = crate::core::SoldrPaths::new().map_err(std::io::Error::other)?;
    crate::daemon::client::status(&crate::daemon::client::default_sock_path(&paths))
        .map_err(probe_error)
}

/// Maps a status-probe failure. `NotRunning` (no endpoint at the probed path)
/// means this process cannot observe the daemon the compile is routed to
/// (broker/session routes use another root): "no information", never "daemon
/// dead". It becomes `ErrorKind::NotFound`, which the stall loop ignores.
#[expect(clippy::wildcard_enum_match_arm, reason = "baseline, soldr#5136")]
fn probe_error(error: crate::daemon::client::ClientError) -> std::io::Error {
    match error {
        crate::daemon::client::ClientError::NotRunning => std::io::Error::new(
            std::io::ErrorKind::NotFound,
            "daemon endpoint not observable",
        ),
        crate::daemon::client::ClientError::Io(error) => error,
        other => std::io::Error::other(format!("{other:?}")),
    }
}

/// Only an endpoint that refuses or drops the connection is evidence the
/// daemon is gone (soldr#4354). Timeouts and other failures are "no
/// information" and never count toward the liveness deadline.
fn counts_as_disconnect(error: &std::io::Error) -> bool {
    use std::io::ErrorKind::{
        BrokenPipe, ConnectionAborted, ConnectionRefused, ConnectionReset, NotConnected,
        UnexpectedEof,
    };
    matches!(
        error.kind(),
        ConnectionRefused
            | ConnectionReset
            | ConnectionAborted
            | BrokenPipe
            | NotConnected
            | UnexpectedEof
    )
}

#[derive(Default)]
struct StallClassifier {
    counters: Option<(u64, u64, u64)>,
    cpu_ticks: Option<u64>,
    unchanged_since: Option<std::time::Instant>,
}
impl StallClassifier {
    fn observe(
        &mut self,
        status: &crate::daemon::protocol::StatusInfo,
        _token: &str,
        threshold: Duration,
        cpu_ticks: Option<u64>,
    ) -> Option<&'static str> {
        let now = std::time::Instant::now();
        let Some(a) = &status.admission else {
            return Some("daemon does not report admission progress; update daemon");
        };
        let counters = (status.generation, a.admissions, a.completions);
        if self.counters != Some(counters) {
            self.counters = Some(counters);
            self.unchanged_since = Some(now);
        }
        // `None` (tree unreadable, or a host without per-process ticks) is
        // no information: it never counts as progress.
        if let Some(ticks) = cpu_ticks {
            if self.cpu_ticks.is_some_and(|previous| ticks > previous) {
                self.unchanged_since = Some(now);
            }
            self.cpu_ticks = Some(ticks);
        }
        // A host permit is acquired BEFORE zccache's exclusive resource lock.
        // Without a final-admission/output callback it is unsafe to interpret
        // phase 2 elapsed time as compiler silence. Keep daemon-wide liveness.
        if self
            .unchanged_since
            .is_some_and(|t| now.duration_since(t) >= threshold)
        {
            return Some(
                "daemon has made no admissions, completions, or compiler CPU progress within the no-progress threshold",
            );
        }
        None
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicU32, Ordering};

    fn status() -> crate::daemon::protocol::StatusInfo {
        crate::daemon::protocol::StatusInfo {
            version: crate::daemon::protocol::PROTOCOL_VERSION,
            pid: 1,
            generation: 1,
            uptime_secs: 0,
            request_count: 0,
            cook_stats: None,
            compile_backend: crate::daemon::protocol::CompileBackend::Embedded,
            compile_jobs: 1,
            compile_jobs_source: "test".into(),
            in_flight_compiles: Some(3),
            maintenance_active: Some(false),
            admission: Some(crate::core::wire::proto::WireAdmissionProgress {
                queued: 2,
                running: 1,
                waits: vec![crate::core::wire::proto::WireCompileWait {
                    token: "client".into(),
                    phase: 1,
                    position: 2,
                    waited_secs: 900,
                    ..Default::default()
                }],
                ..Default::default()
            }),
            package_version: None,
            active_resident_leases: Some(0),
            has_active_build_lease: Some(false),
            handles: None,
        }
    }
    #[test]
    fn queued_moving_is_healthy_but_daemon_without_progress_stalls() {
        let mut classifier = StallClassifier::default();
        let mut status = status();
        let threshold = Duration::from_secs(300);
        assert_eq!(classifier.observe(&status, "client", threshold, None), None);
        classifier.unchanged_since = Some(std::time::Instant::now() - threshold);
        status.admission.as_mut().unwrap().completions += 1;
        assert_eq!(classifier.observe(&status, "client", threshold, None), None);
        classifier.unchanged_since = Some(std::time::Instant::now() - threshold);
        assert!(classifier
            .observe(&status, "client", threshold, None)
            .unwrap()
            .contains("no admissions"));
    }
    #[test]
    fn long_compile_burning_cpu_is_progress_but_idle_daemon_still_stalls() {
        // soldr#4186: one soldr-cli compile ran 317 s on a loaded runner with
        // nothing queued; the counters never moved and the live compile was
        // killed. Advancing daemon-tree CPU time must keep it alive.
        let mut classifier = StallClassifier::default();
        let status = status();
        let threshold = Duration::from_secs(300);
        assert_eq!(
            classifier.observe(&status, "client", threshold, Some(100)),
            None
        );
        classifier.unchanged_since = Some(std::time::Instant::now() - threshold);
        assert_eq!(
            classifier.observe(&status, "client", threshold, Some(4_000)),
            None
        );
        // Flat CPU (a wedged daemon) and an unreadable tree both still stall.
        classifier.unchanged_since = Some(std::time::Instant::now() - threshold);
        assert!(classifier
            .observe(&status, "client", threshold, Some(4_000))
            .unwrap()
            .contains("no admissions"));
        classifier.unchanged_since = Some(std::time::Instant::now() - threshold);
        assert!(classifier
            .observe(&status, "client", threshold, None)
            .is_some());
    }

    #[test]
    fn host_admitted_wait_does_not_stall_while_other_work_completes() {
        let mut classifier = StallClassifier::default();
        let mut status = status();
        status.admission.as_mut().unwrap().waits[0].phase = 2;
        assert_eq!(
            classifier.observe(&status, "client", Duration::from_secs(300), None),
            None
        );
    }

    #[test]
    fn unobservable_probe_endpoint_is_not_a_dead_daemon() {
        use crate::daemon::client::ClientError;
        // NotRunning must map to NotFound, which `await_compile_reply` skips
        // instead of counting toward the dead-daemon deadline (a healthy compile
        // routed through a broker/session root was killed after 35s).
        assert_eq!(
            probe_error(ClientError::NotRunning).kind(),
            std::io::ErrorKind::NotFound
        );
        // Real transport/protocol failures still count as a lost connection.
        assert_ne!(
            probe_error(ClientError::Protocol("bad".into())).kind(),
            std::io::ErrorKind::NotFound
        );
        assert_ne!(
            probe_error(ClientError::Io(std::io::Error::from(
                std::io::ErrorKind::ConnectionRefused
            )))
            .kind(),
            std::io::ErrorKind::NotFound
        );
    }

    #[test]
    fn slow_status_reply_is_not_a_disconnect() {
        use crate::daemon::client::ClientError;
        use std::io::{Error, ErrorKind};
        // The observed failure: `read reply ... (timeout 2000 ms)` (soldr#4354).
        let slow = probe_error(ClientError::Io(Error::new(
            ErrorKind::WouldBlock,
            "read reply",
        )));
        assert!(!counts_as_disconnect(&slow));
        assert!(!counts_as_disconnect(&Error::new(
            ErrorKind::TimedOut,
            "deadline has elapsed"
        )));
        assert!(!counts_as_disconnect(&probe_error(ClientError::Protocol(
            "busy".into()
        ))));
        for kind in [
            ErrorKind::ConnectionRefused,
            ErrorKind::ConnectionReset,
            ErrorKind::BrokenPipe,
        ] {
            assert!(counts_as_disconnect(&probe_error(ClientError::Io(
                Error::from(kind)
            ))));
        }
    }

    #[test]
    fn interval_parses_default_disable_and_value() {
        assert_eq!(stall_dump_interval(None), Some(DEFAULT_STALL_DUMP));
        assert_eq!(stall_dump_interval(Some(" ")), Some(DEFAULT_STALL_DUMP));
        assert_eq!(stall_dump_interval(Some("0")), None);
        assert_eq!(
            stall_dump_interval(Some("12")),
            Some(Duration::from_secs(12))
        );
        assert_eq!(stall_dump_interval(Some("soon")), Some(DEFAULT_STALL_DUMP));
    }

    #[test]
    fn hook_fires_per_interval_and_work_still_completes() {
        let rt = kernal_api::rt::tokio::runtime::Builder::new_current_thread()
            .enable_time()
            .start_paused(true)
            .build()
            .unwrap();
        let fired = AtomicU32::new(0);
        let output = rt.block_on(await_with_stall_hook(
            async {
                kernal_api::rt::tokio::time::sleep(Duration::from_secs(35)).await;
                7
            },
            Some(Duration::from_secs(10)),
            |_| {
                fired.fetch_add(1, Ordering::SeqCst);
                async {}
            },
        ));
        assert_eq!(output, 7);
        assert_eq!(fired.load(Ordering::SeqCst), 3);
    }

    #[test]
    fn disabled_interval_never_fires() {
        let rt = kernal_api::rt::tokio::runtime::Builder::new_current_thread()
            .enable_time()
            .start_paused(true)
            .build()
            .unwrap();
        let fired = AtomicU32::new(0);
        rt.block_on(await_with_stall_hook(
            async { kernal_api::rt::tokio::time::sleep(Duration::from_secs(900)).await },
            None,
            |_| {
                fired.fetch_add(1, Ordering::SeqCst);
                async {}
            },
        ));
        assert_eq!(fired.load(Ordering::SeqCst), 0);
    }

    #[test]
    fn compile_wait_label_and_notice_cover_c_and_queued_compiles() {
        let argv = vec![
            "/usr/bin/clang".to_string(),
            "-O2".to_string(),
            "-c".to_string(),
            "third_party/sqlite3.c".to_string(),
        ];
        assert_eq!(
            compile_wait_label(&argv).as_deref(),
            Some("clang sqlite3.c")
        );

        let mut s = status();
        s.admission = Some(crate::core::wire::proto::WireAdmissionProgress {
            admissions: 12,
            completions: 10,
            running: 2,
            queued: 3,
            waits: vec![crate::core::wire::proto::WireCompileWait {
                token: "4242".to_string(),
                position: 2,
                waited_secs: 65,
                phase: 1,
                ..Default::default()
            }],
            ..Default::default()
        });
        let queued = format_wait_notice(&s, "4242", Some("clang sqlite3.c"), 65).unwrap();
        assert!(queued.contains("[clang sqlite3.c]"), "{queued}");
        assert!(queued.contains("queued for a compile slot"), "{queued}");

        let running = format_wait_notice(&s, "9999", Some("clang sqlite3.c"), 120).unwrap();
        assert!(running.contains("[clang sqlite3.c]"), "{running}");
        assert!(running.contains("waited 120s"), "{running}");
        assert!(
            running.contains("admissions=12 completions=10"),
            "{running}"
        );
    }
}
