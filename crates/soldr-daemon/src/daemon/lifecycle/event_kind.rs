//! Typed daemon lifecycle journal events (soldr#5136).
//!
//! Replaces raw `&str` event names in `lifecycle.jsonl` while preserving the
//! exact legacy kebab-case wire strings byte-for-byte.

use serde::{Deserialize, Serialize};

/// Closed set of event identifiers written to `soldr-daemon/lifecycle.jsonl`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum LifecycleEventKind {
    Spawn,
    DiedPanic,
    DiedIdle,
    DiedShutdown,
    DiedSignalFast,
    /// Legacy exit marker written by older soldr releases.
    Exit,
    /// Structured daemon exit record (soldr#5127).
    #[serde(rename = "daemon_exit")]
    DaemonExit,
    BrokerReapRequested,
    ShutdownPhaseEventBatcher,
    ShutdownPhaseCompileService,
    ShutdownPhaseDurability,
    ShutdownPhaseMaintenance,
    ShutdownCutCompiles,
    ShutdownWatchdogExpired,
    ShutdownRequested,
    DisplaceStaleRequested,
    DrainTimeout,
    PreviousDaemonVanishedWithoutAck,
    DisplaceKillFallback,
    UncleanShutdownDetected,
}

impl LifecycleEventKind {
    /// All event variants emitted or recognized by the lifecycle journal.
    pub const ALL: &'static [Self] = &[
        Self::Spawn,
        Self::DiedPanic,
        Self::DiedIdle,
        Self::DiedShutdown,
        Self::DiedSignalFast,
        Self::Exit,
        Self::DaemonExit,
        Self::BrokerReapRequested,
        Self::ShutdownPhaseEventBatcher,
        Self::ShutdownPhaseCompileService,
        Self::ShutdownPhaseDurability,
        Self::ShutdownPhaseMaintenance,
        Self::ShutdownCutCompiles,
        Self::ShutdownWatchdogExpired,
        Self::ShutdownRequested,
        Self::DisplaceStaleRequested,
        Self::DrainTimeout,
        Self::PreviousDaemonVanishedWithoutAck,
        Self::DisplaceKillFallback,
        Self::UncleanShutdownDetected,
    ];

    /// Canonical kebab-case wire name written to `lifecycle.jsonl`.
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Spawn => "spawn",
            Self::DiedPanic => "died-panic",
            Self::DiedIdle => "died-idle",
            Self::DiedShutdown => "died-shutdown",
            Self::DiedSignalFast => "died-signal-fast",
            Self::Exit => "exit",
            Self::DaemonExit => "daemon_exit",
            Self::BrokerReapRequested => "broker-reap-requested",
            Self::ShutdownPhaseEventBatcher => "shutdown-phase-event-batcher",
            Self::ShutdownPhaseCompileService => "shutdown-phase-compile-service",
            Self::ShutdownPhaseDurability => "shutdown-phase-durability",
            Self::ShutdownPhaseMaintenance => "shutdown-phase-maintenance",
            Self::ShutdownCutCompiles => "shutdown-cut-compiles",
            Self::ShutdownWatchdogExpired => "shutdown-watchdog-expired",
            Self::ShutdownRequested => "shutdown-requested",
            Self::DisplaceStaleRequested => "displace-stale-requested",
            Self::DrainTimeout => "drain-timeout",
            Self::PreviousDaemonVanishedWithoutAck => "previous-daemon-vanished-without-ack",
            Self::DisplaceKillFallback => "displace-kill-fallback",
            Self::UncleanShutdownDetected => "unclean-shutdown-detected",
        }
    }

    /// Parse a wire event string from `lifecycle.jsonl`.
    #[must_use]
    pub fn parse(raw: &str) -> Option<Self> {
        Self::ALL.iter().copied().find(|kind| kind.as_str() == raw)
    }

    /// True for terminal daemon exit records (`died-*` or legacy `exit`).
    #[must_use]
    pub const fn is_exit_record(self) -> bool {
        matches!(
            self,
            Self::DiedPanic
                | Self::DiedIdle
                | Self::DiedShutdown
                | Self::DiedSignalFast
                | Self::Exit
                | Self::DaemonExit
        )
    }

    /// Phase suffix when this event marks a graceful shutdown phase.
    #[must_use]
    pub const fn shutdown_phase_name(self) -> Option<&'static str> {
        match self {
            Self::ShutdownPhaseEventBatcher => Some("event-batcher"),
            Self::ShutdownPhaseCompileService => Some("compile-service"),
            Self::ShutdownPhaseDurability => Some("durability"),
            Self::ShutdownPhaseMaintenance => Some("maintenance"),
            Self::Spawn
            | Self::DiedPanic
            | Self::DiedIdle
            | Self::DiedShutdown
            | Self::DiedSignalFast
            | Self::Exit
            | Self::DaemonExit
            | Self::BrokerReapRequested
            | Self::ShutdownCutCompiles
            | Self::ShutdownWatchdogExpired
            | Self::ShutdownRequested
            | Self::DisplaceStaleRequested
            | Self::DrainTimeout
            | Self::PreviousDaemonVanishedWithoutAck
            | Self::DisplaceKillFallback
            | Self::UncleanShutdownDetected => None,
        }
    }

    /// True when this event proves a daemon is actively draining a graceful shutdown.
    #[must_use]
    pub const fn is_draining_shutdown(self) -> bool {
        matches!(
            self,
            Self::ShutdownRequested
                | Self::ShutdownCutCompiles
                | Self::ShutdownPhaseEventBatcher
                | Self::ShutdownPhaseCompileService
                | Self::ShutdownPhaseDurability
                | Self::ShutdownPhaseMaintenance
        )
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn golden_jsonl_matches_legacy_kebab_case_wire_strings_byte_for_byte() {
        let expected: &[(LifecycleEventKind, &str)] = &[
            (LifecycleEventKind::Spawn, "spawn"),
            (LifecycleEventKind::DiedPanic, "died-panic"),
            (LifecycleEventKind::DiedIdle, "died-idle"),
            (LifecycleEventKind::DiedShutdown, "died-shutdown"),
            (LifecycleEventKind::DiedSignalFast, "died-signal-fast"),
            (LifecycleEventKind::Exit, "exit"),
            (
                LifecycleEventKind::ShutdownPhaseEventBatcher,
                "shutdown-phase-event-batcher",
            ),
            (
                LifecycleEventKind::ShutdownPhaseCompileService,
                "shutdown-phase-compile-service",
            ),
            (
                LifecycleEventKind::ShutdownPhaseDurability,
                "shutdown-phase-durability",
            ),
            (
                LifecycleEventKind::ShutdownPhaseMaintenance,
                "shutdown-phase-maintenance",
            ),
            (
                LifecycleEventKind::ShutdownCutCompiles,
                "shutdown-cut-compiles",
            ),
            (
                LifecycleEventKind::ShutdownWatchdogExpired,
                "shutdown-watchdog-expired",
            ),
            (LifecycleEventKind::ShutdownRequested, "shutdown-requested"),
            (
                LifecycleEventKind::DisplaceStaleRequested,
                "displace-stale-requested",
            ),
            (LifecycleEventKind::DrainTimeout, "drain-timeout"),
            (
                LifecycleEventKind::PreviousDaemonVanishedWithoutAck,
                "previous-daemon-vanished-without-ack",
            ),
            (
                LifecycleEventKind::DisplaceKillFallback,
                "displace-kill-fallback",
            ),
            (
                LifecycleEventKind::UncleanShutdownDetected,
                "unclean-shutdown-detected",
            ),
            (LifecycleEventKind::DaemonExit, "daemon_exit"),
            (
                LifecycleEventKind::BrokerReapRequested,
                "broker-reap-requested",
            ),
        ];
        assert_eq!(expected.len(), LifecycleEventKind::ALL.len());
        for &(kind, wire) in expected {
            assert_eq!(kind.as_str(), wire);
            let encoded = serde_json::to_string(&kind).expect("serialize");
            assert_eq!(encoded, format!("\"{wire}\""));
            let decoded: LifecycleEventKind = serde_json::from_str(&encoded).expect("deserialize");
            assert_eq!(decoded, kind);
            assert_eq!(LifecycleEventKind::parse(wire), Some(kind));
        }
    }
}
