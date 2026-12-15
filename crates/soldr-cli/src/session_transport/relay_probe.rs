//! Startup-profile relay timing for the SESSION pump (soldr#3800).

use std::time::Instant;

/// Per-invocation relay timing under `SOLDR_PROFILE_STARTUP` (soldr#3800).
/// Disabled probes do nothing per frame beyond one branch. It only observes
/// the bytes the pump already forwards; it never alters them.
pub(super) struct RelayProbe {
    pub(super) enabled: bool,
    pub(super) crate_name: String,
    pub(super) base: Instant,
    pub(super) req_sent: Option<Instant>,
    pub(super) req_sent_unix_ms: u128,
    pub(super) first_frame_ms: Option<u128>,
    pub(super) metadata_frame_ms: Option<u128>,
}

impl RelayProbe {
    pub(super) fn new(rustc_argv: &[String]) -> Self {
        if !crate::startup_profile::profiling_enabled() {
            return Self::disabled();
        }
        Self {
            enabled: true,
            crate_name: crate::startup_profile::crate_name_from_args(rustc_argv)
                .unwrap_or_default()
                .to_string(),
            base: crate::startup_profile::process_start(),
            req_sent: None,
            req_sent_unix_ms: 0,
            first_frame_ms: None,
            metadata_frame_ms: None,
        }
    }

    pub(super) fn disabled() -> Self {
        Self {
            enabled: false,
            crate_name: String::new(),
            base: Instant::now(),
            req_sent: None,
            req_sent_unix_ms: 0,
            first_frame_ms: None,
            metadata_frame_ms: None,
        }
    }

    fn ms_since_base(&self, at: Instant) -> u128 {
        at.saturating_duration_since(self.base).as_millis()
    }

    pub(super) fn on_request_sent(&mut self) {
        if self.enabled {
            self.req_sent = Some(Instant::now());
            self.req_sent_unix_ms = crate::startup_profile::unix_ms_now();
        }
    }

    pub(super) fn on_frame(&mut self) {
        if self.enabled && self.first_frame_ms.is_none() {
            self.first_frame_ms = Some(self.ms_since_base(Instant::now()));
        }
    }

    pub(super) fn on_output(&mut self, bytes: &[u8]) {
        if self.enabled
            && self.metadata_frame_ms.is_none()
            && crate::startup_profile::contains_metadata_emit(bytes)
        {
            self.metadata_frame_ms = Some(self.ms_since_base(Instant::now()));
        }
    }

    pub(super) fn on_exit(&self) {
        if !self.enabled {
            return;
        }
        let timings = crate::startup_profile::CompileRelayTimings {
            crate_name: self.crate_name.clone(),
            req_sent_ms: self.req_sent.map_or(0, |t| self.ms_since_base(t)),
            first_frame_ms: self.first_frame_ms,
            metadata_frame_ms: self.metadata_frame_ms,
            exit_ms: self.ms_since_base(Instant::now()),
            req_sent_unix_ms: self.req_sent_unix_ms,
            exit_unix_ms: crate::startup_profile::unix_ms_now(),
        };
        crate::startup_profile::emit_line(&crate::startup_profile::format_compile_relay_line(
            &timings,
        ));
    }
}
