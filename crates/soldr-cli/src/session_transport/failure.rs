//! Control-plane failure diagnostics, broker-skew attribution, daemon-exit
//! attribution, and per-build deduplication for SESSION compile errors
//! (soldr#4221, soldr#4222, soldr#4204).

use std::io;
use std::time::Duration;

use super::SessionError;
use crate::broker_skew::{short_broker_identity, BrokerSkew};
use crate::daemon_exit_attribution::DaemonExitSummary;

#[derive(Debug, thiserror::Error)]
#[error(
    "SESSION compile reply did not complete within {}s; check `soldr logs paths` and adjust {} if the compile needs more time",
    .0.as_secs_f64(),
    crate::daemon::client::REPLY_TIMEOUT_ENV
)]
pub(super) struct CompileReplyTimeout(pub(super) Duration);

/// Contextual facts collected lazily on an already-failing SESSION path.
#[derive(Debug, Default, Clone)]
pub(super) struct ConnectionFailureContext {
    pub(super) broker_skew: Option<BrokerSkew>,
    pub(super) recent_daemon_exit: Option<DaemonExitSummary>,
}

impl ConnectionFailureContext {
    pub(super) fn collect(service_name: &str) -> Self {
        let broker_skew = crate::broker_skew::probe_broker_skew();
        let recent_daemon_exit = crate::core::SoldrPaths::new().ok().and_then(|paths| {
            crate::daemon_exit_attribution::recent_abnormal_exit(&paths, service_name)
        });
        Self {
            broker_skew,
            recent_daemon_exit,
        }
    }
}

/// Format a stand-alone, control-plane-attributed connection failure message.
/// Pure function so every branch (skewed broker, aborted daemon with watchdog
/// cause, generic disconnect, ANSI color) is deterministically unit-testable.
pub(super) fn format_connection_failure(
    err: &SessionError,
    service_name: &str,
    elapsed: Duration,
    color: bool,
    ctx: &ConnectionFailureContext,
) -> String {
    let what = if err.broker_unreachable {
        "could not connect to the soldr broker"
    } else if err.source.kind() == io::ErrorKind::TimedOut {
        "could not connect to the soldr daemon"
    } else {
        "lost the connection to the soldr daemon"
    };

    let mut text = format!(
        "soldr: ERROR: {what} (route {service_name}) after {:.1}s: {}\n\
         soldr: control-plane failure (not a source error in this crate); the compile was not completed and this build cannot continue.",
        elapsed.as_secs_f64(),
        err.source
    );

    if let Some(skew) = &ctx.broker_skew {
        text.push_str(&format!(
            "\nsoldr: broker version skew detected: running broker is {} (this soldr is {}); a skewed broker can wedge control/handoff routes.",
            short_broker_identity(&skew.running_broker),
            short_broker_identity(&skew.this_soldr),
        ));
    }

    if let Some(exit) = &ctx.recent_daemon_exit {
        text.push_str(&format!(
            "\nsoldr: daemon pid={} recently exited with {}.",
            exit.pid, exit.summary
        ));
        if let Some(reason) = &exit.reason {
            if !exit.summary.contains(reason) {
                text.push_str(&format!("\nsoldr: daemon exit reason: {reason}"));
            }
        }
        if let Some(sender_pid) = exit.sender_pid {
            if !exit.summary.contains("sender_pid=") {
                text.push_str(&format!(
                    "\nsoldr: terminating signal sent by pid={sender_pid}"
                ));
            }
        }
        if let Some(hint) = &exit.hint {
            if !exit.summary.contains(hint) {
                text.push_str(&format!("\nsoldr: hint: {hint}"));
            }
        }
        if let Some(cause) = &exit.watchdog_cause {
            text.push_str(&format!(
                "\nsoldr: last daemon watchdog diagnostic: {cause}"
            ));
        }
        if let Some(excerpt) = &exit.log_excerpt {
            text.push_str(&format!("\nsoldr: daemon log tail:\n{excerpt}"));
        }
    }

    if let Some(skew) = &ctx.broker_skew {
        text.push_str(&format!(
            "\nsoldr: Recover with:\n\
             soldr:   {}   (retire the version-skewed broker first)\n\
             soldr:   soldr status\n\
             soldr:   soldr logs paths   (daemon and broker logs)",
            skew.remedy,
        ));
    } else {
        text.push_str(
            "\nsoldr: Recover with:\n\
             soldr:   soldr status\n\
             soldr:   soldr daemon status\n\
             soldr:   soldr logs paths   (daemon and broker logs)\n\
             soldr:   (only if this daemon is not shared with other active builds: soldr daemon stop && soldr daemon start)",
        );
    }

    if color {
        format!("\x1b[1;31m{text}\x1b[0m")
    } else {
        text
    }
}

/// Build the error returned from `session_hot_path` on a connection failure,
/// deduplicating deterministic broker-skew / negotiation timeouts once per
/// build via `route_refusal_sentinel` (soldr#4221).
pub(super) fn connection_failure_error(
    err: &SessionError,
    service_name: &str,
    elapsed: Duration,
    color: bool,
) -> io::Error {
    let ctx = ConnectionFailureContext::collect(service_name);
    let deterministic_control_plane_wedge =
        ctx.broker_skew.is_some() || err.source.kind() == io::ErrorKind::TimedOut;
    if deterministic_control_plane_wedge {
        if let Ok(paths) = crate::core::SoldrPaths::new() {
            if matches!(
                crate::route_refusal_sentinel::record(
                    &paths,
                    crate::wrapper_target::read_build_session_id_env()
                ),
                crate::route_refusal_sentinel::Recorded::Repeat
            ) {
                return io::Error::other(crate::route_refusal::RouteRefusal {
                    text: crate::route_refusal_sentinel::REPEAT_LINE.to_string(),
                    fatal: true,
                    repeat: true,
                });
            }
        }
    }
    io::Error::other(format_connection_failure(
        err,
        service_name,
        elapsed,
        color,
        &ctx,
    ))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn adv_7_03_connection_failure_never_recommends_no_cache_or_zccache_disable() {
        let err = SessionError {
            output_started: false,
            broker_unreachable: true,
            source: io::Error::new(io::ErrorKind::ConnectionRefused, "refused"),
        };
        let text = format_connection_failure(
            &err,
            "soldr-daemon-route",
            Duration::from_secs(1),
            false,
            &ConnectionFailureContext::default(),
        );
        assert!(
            !text.contains("--no-cache"),
            "ADV-7-03: connection failure must never recommend --no-cache: {text}"
        );
        assert!(
            !text.contains("ZCCACHE_DISABLE"),
            "ADV-7-03: connection failure must never recommend ZCCACHE_DISABLE: {text}"
        );
        assert!(text.contains("soldr daemon status"), "{text}");
        assert!(text.contains("soldr logs paths"), "{text}");
    }
}
