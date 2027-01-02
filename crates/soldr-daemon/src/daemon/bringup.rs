//! Per-phase timing for daemon cold start (soldr#3163).
//!
//! Mirrors `soldr_cli::broker_bringup` so broker and daemon startup phases read
//! identically. Each phase is appended immediately on completion (never
//! buffered to the end, so a hang mid-bringup leaves the last completed phase
//! on disk) to two unconditional sinks:
//! - **stderr** (redirected by the broker launcher into `daemon-spawn.log`);
//! - **`daemon-bringup.jsonl`** in the daemon directory.
//!
//! Unlike front-door `startup_trace`, daemon bringup logging is always on
//! because daemon stderr is a log file, not an interactive terminal.
//! [`BringupRecorder::resuming`] starts the clock at process entry and attaches
//! the JSONL file once `SoldrPaths` is resolved, so pre-path phases are timed
//! and still reach stderr.

use std::io::Write as _;
use std::time::{Instant, SystemTime, UNIX_EPOCH};

/// Stable shape for `daemon-bringup.jsonl` consumers.
const SCHEMA_VERSION: u32 = 1;

/// Phase labels. Fixed strings rather than ad-hoc literals at each call site so
/// the JSONL stays greppable and a renamed phase is a compile-time change.
pub mod phase {
    /// Building the multi-thread Tokio runtime, before any async work.
    pub const TOKIO_RUNTIME: &str = "tokio_runtime";
    /// `SoldrPaths::new`, the daemon directory, and file tracing.
    pub const RESOLVE_PATHS: &str = "resolve_paths";
    /// `RootOwnershipGuard::acquire_with_grace` -- carries a retry budget, so
    /// a slow phase here means contention with a predecessor, not slow I/O.
    pub const ROOT_OWNERSHIP: &str = "root_ownership";
    /// Claiming the control endpoint (AF_UNIX socket; no-op on Windows).
    pub const CONTROL_ENDPOINT: &str = "control_endpoint";
    /// Resolving this process's daemon identity.
    pub const DAEMON_IDENTITY: &str = "daemon_identity";
    /// Resolving the broker-facing SESSION and handoff endpoints.
    pub const SESSION_LISTENER: &str = "session_listener";
    /// Rotating the lifecycle journal and recording the `spawn` event.
    pub const LIFECYCLE_JOURNAL: &str = "lifecycle_journal";
    /// Publishing the broker route claim -- the point the front door is
    /// waiting for, and the far end of soldr#3163's unattributed gap.
    pub const ROUTE_CLAIM: &str = "route_claim";
    /// Spawning the SESSION and handoff endpoint servers.
    pub const ENDPOINT_SERVERS: &str = "endpoint_servers";
    /// Opening the state databases. Runs in the background, so it may be reported
    /// at any point after [`ROUTE_CLAIM`], even after [`READY`] (soldr#6053).
    pub const STATE_STORE: &str = "state_store";
    /// Awaiting embedded zccache initialization.
    pub const COMPILE_SERVICE: &str = "compile_service";
    /// Everything constructed; the daemon is serving.
    pub const READY: &str = "ready";

    // Breakdown of [`COMPILE_SERVICE`] (soldr#3174). These are reported as
    // sub-phases: they do not advance the phase clock, because together they
    // ARE `compile_service` rather than following it.
    /// Soldr's own cache-root preparation.
    pub const COMPILE_SERVICE_PREPARE_ROOT: &str = "compile_service.prepare_root";
    /// Soldr's own compile-journal scrub.
    pub const COMPILE_SERVICE_SCRUB_JOURNALS: &str = "compile_service.scrub_journals";
    /// zccache's own service start -- upstream code.
    pub const COMPILE_SERVICE_ZCCACHE_START: &str = "compile_service.zccache_start";
}

/// Records how long each daemon cold-start phase took.
///
/// Construction never fails: if the durable log cannot be opened, timings still
/// go to stderr. Observability must not be able to break bringup.
pub struct BringupRecorder {
    started: Instant,
    phase_started: Instant,
    log: Option<std::fs::File>,
    pid: u32,
}

impl BringupRecorder {
    /// Start recording now, with no durable log yet.
    ///
    /// The daemon cannot open its log until `SoldrPaths` is resolved, and the
    /// time that resolution takes is itself a phase worth reporting. Call
    /// [`BringupRecorder::attach_log`] once a directory is known.
    pub fn new() -> Self {
        Self::resuming(Instant::now())
    }

    /// Like [`BringupRecorder::new`], but adopting a clock that started
    /// earlier -- at process entry, before the Tokio runtime was built.
    pub fn resuming(started: Instant) -> Self {
        Self {
            started,
            phase_started: started,
            log: None,
            pid: std::process::id(),
        }
    }

    /// Attach the durable log, now that there is a directory for it.
    ///
    /// Phases already reported reached stderr and are not replayed: the JSONL
    /// is a best-effort durable copy, not the primary sink, and backfilling
    /// would put records in the file out of the order they happened.
    pub fn attach_log(&mut self, log_dir: &std::path::Path) {
        self.log = open_append(&log_dir.join("daemon-bringup.jsonl"));
    }

    /// A recorder for one phase that runs beside the others from now on.
    ///
    /// It shares the log and the start time, but has its own phase clock.
    pub fn for_background_phase(&self) -> Self {
        Self {
            started: self.started,
            phase_started: Instant::now(),
            log: self.log.as_ref().and_then(|log| log.try_clone().ok()),
            pid: self.pid,
        }
    }

    /// Record that `name` just finished, and start timing the next phase.
    pub fn phase(&mut self, name: &str) {
        let now = Instant::now();
        let phase_ms = now.duration_since(self.phase_started).as_millis();
        let total_ms = now.duration_since(self.started).as_millis();
        self.phase_started = now;
        eprintln!("soldr-daemon: bringup phase={name} ms={phase_ms} total_ms={total_ms}");
        self.append(&render_record(
            self.pid,
            name,
            phase_ms,
            total_ms,
            unix_millis(),
        ));
    }

    /// Report a breakdown of the phase currently being timed.
    ///
    /// Unlike [`BringupRecorder::phase`] this does **not** reset the phase
    /// clock: a sub-phase is part of the phase that is about to be recorded,
    /// not a phase that follows it. `total_ms` is still the live total, so a
    /// reader can place the sub-phase on the same timeline.
    pub fn sub_phase(&mut self, name: &str, phase_ms: u64) {
        let total_ms = self.started.elapsed().as_millis();
        eprintln!("soldr-daemon: bringup phase={name} ms={phase_ms} total_ms={total_ms}");
        self.append(&render_record(
            self.pid,
            name,
            u128::from(phase_ms),
            total_ms,
            unix_millis(),
        ));
    }

    /// Report the [`COMPILE_SERVICE`] breakdown (soldr#3174).
    ///
    /// Lives here rather than at the call site so `server_runtime.rs` stays
    /// under the 1,000-line production ceiling, and because knowing how a
    /// phase decomposes is this module's job rather than the bringup
    /// sequence's.
    ///
    /// [`COMPILE_SERVICE`]: phase::COMPILE_SERVICE
    pub fn compile_service_breakdown(
        &mut self,
        timings: &crate::zccache_embedded::ServiceStartTimings,
    ) {
        self.sub_phase(phase::COMPILE_SERVICE_PREPARE_ROOT, timings.prepare_root_ms);
        self.sub_phase(
            phase::COMPILE_SERVICE_SCRUB_JOURNALS,
            timings.scrub_journals_ms,
        );
        self.sub_phase(
            phase::COMPILE_SERVICE_ZCCACHE_START,
            timings.zccache_start_ms,
        );
    }

    fn append(&mut self, line: &str) {
        let Some(log) = self.log.as_mut() else {
            return;
        };
        // Best effort: a full or read-only disk must not fail daemon startup.
        let _ = writeln!(log, "{line}");
        let _ = log.flush();
    }
}

impl Default for BringupRecorder {
    fn default() -> Self {
        Self::new()
    }
}

/// Open `path` for appending, creating parents and rotating at 5 MiB × 2 files
/// (soldr#4703). `None` on any failure -- the caller keeps reporting to stderr.
fn open_append(path: &std::path::Path) -> Option<std::fs::File> {
    crate::cache_lib::log_rotate::open_append_rotated(
        path,
        crate::cache_lib::log_rotate::TELEMETRY_LOG_MAX_BYTES,
    )
    .ok()
}

/// Render one JSONL record. Pure so its shape is unit-testable without I/O.
fn render_record(pid: u32, phase: &str, phase_ms: u128, total_ms: u128, unix_ms: u128) -> String {
    serde_json::json!({
        "schema_version": SCHEMA_VERSION,
        "event": "daemon_bringup_phase",
        "pid": pid,
        "phase": phase,
        "phase_ms": phase_ms as u64,
        "total_ms": total_ms as u64,
        "unix_ms": unix_ms as u64,
    })
    .to_string()
}

fn unix_millis() -> u128 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|elapsed| elapsed.as_millis())
        .unwrap_or(0)
}

#[cfg(test)]
#[path = "bringup_tests.rs"]
mod tests;
