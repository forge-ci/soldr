//! Wire protocol for soldr-daemon — prost-encoded (Protocol Buffers),
//! length-prefixed frames. Each frame on the wire is:
//!
//! ```text
//! [u32 LE body_len][u32 LE protocol_version][prost body]
//! ```
//!
//! `body_len` does NOT include the 4-byte version field. The body is a
//! prost-encoded `WireRequest` (client → server) or `WireResponse`
//! (server → client) as defined in [`crate::daemon::wire`].
//!
//! ## Serialization (post-#603)
//!
//! Every binary surface — IPC body and persistent SQLite rows — is
//! prost-only; there is no bincode fallback.

use serde::{Deserialize, Serialize};

/// Current wire protocol version for the control-IPC framing header.
///
/// The 8-byte frame header (`[u32 LE body_len][u32 LE protocol_version]`) is
/// frozen across versions so cross-version peers fail fast with a clean
/// version-mismatch error instead of mis-decoding prost payloads. Bump on any
/// incompatible wire-schema or request/response interaction-pattern change;
/// keep historical shutdown compatibility versions listed in
/// `client::SHUTDOWN_COMPAT_PROTOCOL_VERSIONS` so in-place upgrades can retire
/// older daemons cleanly.
///
/// Recent highlights: v25 (soldr#2424) removed direct-IPC compiles (all
/// compiles travel the broker SESSION route); v26–v27 added maintenance and
/// admission-queue status fields; v28 (soldr#4966) returns session-scoped
/// `CompileStats` from `BuildSessionEnd`; v29 (soldr#3813) adds
/// `DumpDiagnostics` / `DiagnosticsDump`.
pub const PROTOCOL_VERSION: u32 = 29;

/// Chunk granularity for streamed compile output, emitted as SESSION frames.
/// 64 KiB matches cargo's pipe readers and typical Unix socket / named-pipe
/// `SO_SNDBUF`; the daemon coalesces smaller rustc writes into chunks up to
/// this size before sending.
pub const CHUNK_BYTES: usize = 64 * 1024;

/// Maximum prost body size (4 MiB) for control-IPC frames. Compiles stream
/// over the broker SESSION route, so control-IPC messages stay well below
/// this cap (large diagnostics or build-history replies are the main users).
pub const MAX_BODY_BYTES: u32 = 4 * 1024 * 1024;

/// Re-export of the wire decode error and error-kind enum defined alongside the
/// prost types in `core::wire`.
pub use crate::core::wire::{proto::WireErrorKind, WireDecodeError};

#[derive(Debug, Clone)]
pub enum Request {
    /// Fire-and-forget: stamp a workspace `target/` path with `unix_seconds`
    /// in the soldr target registry. The wrapper hot path uses this.
    RecordTargetTouch { path: String, unix_seconds: i64 },
    /// Request-response: snapshot daemon-owned target-registry rows for a
    /// CLI filesystem scan. The daemon remains the primary `targets.sqlite3`
    /// owner.
    ListTargetRegistry,
    /// Request-response: remove registry rows after a CLI has confirmed its
    /// target directories are absent or successfully deleted.
    RemoveTargetRegistry { paths: Vec<String> },
    /// Request-response: return a small structured snapshot of daemon
    /// state. Used by `soldr daemon status`.
    Status,
    /// Request-response (v29, soldr#3813): capture an in-process daemon
    /// diagnostics snapshot (in-flight compiles, admission state, maintenance
    /// activity) over a separate control connection when a stall watchdog fires.
    DumpDiagnostics,
    /// Request-response: ask the daemon to drain and exit. Used by
    /// `soldr daemon stop` and stale-daemon displacement.
    Shutdown,
    /// Request-response: open a build session. Issued by the cargo
    /// front door immediately before spawning cargo; the Ack means the
    /// start record and SessionStart event are durable.
    BuildSessionStart {
        session_id: u64,
        repo_root: String,
        started_at_ms: i64,
    },
    /// Request-response (since v13, soldr#1536): finalize a build
    /// session. Issued by the cargo front door after cargo exits. The
    /// daemon rolls the session up from its in-memory per-session
    /// aggregate (falling back to the historical event scan only when
    /// it did not observe the session from its start), persists the
    /// finalized BuildRecord, flushes staged session events, and
    /// replies [`Response::CompileStats`] for this build or [`Response::Ack`]
    /// when counters are unavailable. Both acknowledge the persisted aggregate.
    BuildSessionEnd {
        session_id: u64,
        exit_code: i32,
        ended_at_ms: i64,
    },
    /// Request-response: return the most recent build records, newest
    /// first, up to `limit`. Optional `since_ms` filters to records
    /// whose `started_at_ms >= since_ms`.
    ListBuilds { limit: u32, since_ms: Option<i64> },
    /// Request-response: return finished build records whose
    /// `total_wall_ms >= threshold_ms`, sorted desc by `total_wall_ms`,
    /// capped at `limit`.
    ListSlowBuilds { threshold_ms: u64, limit: u32 },
    /// Request-response: probe the cook-artifact index for the given
    /// `(recipe_hash, target_triple, profile, channel, rustc_version)`
    /// tuple. On exact hit returns [`Response::CookHit`] with
    /// `exact_recipe_match = true`. On exact miss, the daemon may
    /// return a same-origin fallback [`Response::CookHit`] ranked by
    /// `branch_lineage`; otherwise it returns [`Response::CookMiss`].
    CookLookup {
        recipe_hash: [u8; 32],
        target_triple: String,
        profile: String,
        channel: String,
        rustc_version: String,
        origin_url_normalized: Option<String>,
        branch_lineage: Vec<String>,
    },
    /// Request-response: register a cook artifact written by
    /// `soldr cook` at `~/.soldr/cache/cook/<sha256>.tar.zst`.
    /// Replies with [`Response::Ack`] on success.
    CookRecord {
        recipe_hash: [u8; 32],
        target_triple: String,
        profile: String,
        channel: String,
        rustc_version: String,
        sha256: [u8; 32],
        size_bytes: u64,
        origin_url_normalized: Option<String>,
        branch_name: Option<String>,
        cook_cmd_summary: String,
        /// Wall time of the compile this artifact can avoid; zero is unknown.
        compile_duration_ms: u64,
        /// Observed local archive-save wall time; zero is unknown.
        save_elapsed_ms: u64,
    },
    /// Fire-and-forget: bump the `last_used_unix_ms` field for the
    /// row whose `sha256` matches.
    CookTouch { sha256: [u8; 32] },
    /// Request-response: checkpoint the embedded zccache service's
    /// in-memory state (artifact index, depgraph snapshot, metadata
    /// cache, pending writes) to disk WITHOUT shutting down. Issued by
    /// `soldr save` and `soldr cache flush` before archiving so the
    /// on-disk cache tree is complete (#1286 F1). Replies with
    /// [`Response::CacheFlushed`].
    FlushCaches,
    /// Request-response: return the embedded zccache service's cumulative
    /// compile counters (hits/misses/time-saved/…). Used by `soldr
    /// session start` to capture a baseline and `soldr session end` to
    /// diff against it (soldr#1368). Replies with
    /// [`Response::CompileStats`].
    CompileStats,
    /// Request-response: return the build-log inputs for `session_id` — its
    /// event rows (`events.sqlite3`) plus the build record (`builds.sqlite3`) —
    /// so the CLI avoids opening daemon-owned SQLite stores directly
    /// (soldr#1814). Replies with [`Response::BuildLogInputs`].
    BuildLogInputs { session_id: u64 },
    /// Request-response: should the front door emit the cargo-debug-default
    /// warning for `repo_root`? Performs the throttle read-modify-write in the
    /// daemon's pooled CLI `state.sqlite3` handle (soldr#1814). Replies with
    /// [`Response::CargoDebugWarning`].
    ShouldWarnCargoDebugDefault { repo_root: String },
    /// Request-response: attach this build's log-history results to the
    /// daemon's record for `session_id` in `builds.sqlite3`, creating the row
    /// if absent (soldr#1814).
    ///
    /// Expressed as intent rather than separate get/upsert verbs so the daemon
    /// applies the full read-modify-write atomically under its own ownership,
    /// preserving first-writer-wins semantics for `ended_at_ms` / `exit_code`.
    /// Replies with [`Response::Ack`].
    AttachBuildLogHistory(Box<BuildLogHistoryUpdate>),
    /// Begin a connection-scoped reservation of the embedded compiler's
    /// capacity. The daemon replies only after all requested permits are held.
    AcquireResidentCapacity { permits: u32, lint: bool },
    /// End the resident-capacity reservation held by this connection.
    /// Valid only as the next frame after a successful acquisition.
    ReleaseResidentCapacity,
}

/// Payload of [`Request::AttachBuildLogHistory`] (soldr#1814 slice 2d).
///
/// Boxed at the call site so this wide struct does not inflate every
/// `Request`.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct BuildLogHistoryUpdate {
    pub session_id: u64,
    /// Used only when the daemon holds no row yet and must create one.
    pub repo_root: String,
    pub started_at_ms: i64,
    pub ended_at_ms: i64,
    pub exit_code: i32,
    /// When false, the daemon recomputes the crate-count / slowest-crate
    /// aggregate from its event table — mirroring the soldr#1536 rule that a
    /// daemon-acknowledged `BuildSessionEnd` already finalized those.
    pub daemon_finalized: bool,
    pub cache_summary: Option<BuildCacheSummary>,
    pub miss_reasons: Vec<BuildMissReason>,
    pub log_paths: Option<BuildLogPaths>,
}

/// A compile for the daemon's embedded zccache service, built from a SESSION
/// `SessionStart`. Carries the full `rustc` argv plus the
/// surrounding environment so the daemon's embedded service can rebuild
/// the cache key + dispatch the inner compile.
///
/// * `args[0]` is the rustc binary path (e.g. `.../rustc`); the daemon
///   does not re-resolve it, the wrapper has already done the
///   `rustup which rustc` work.
/// * `args[1..]` is the rustc argument list as cargo passed it to the
///   wrapper.
/// * `stdin` is typically empty — rustc reads source from disk. The
///   wrapper's stdin-spill logic (`wrapper::spill_stdin_to_content_addressed_file`)
///   converts cargo's `-` source-on-stdin probes into a file argument
///   *before* the Compile request is built, so the daemon never has to
///   shuffle a multi-MB stdin payload across the IPC boundary.
#[derive(Debug, Clone)]
pub struct CompileRequest {
    pub args: Vec<String>,
    pub cwd: String,
    pub env: Vec<(String, String)>,
    pub stdin: Vec<u8>,
    pub lifecycle: Option<CompileLifecycle>,
    /// Number of transient `ERROR_PIPE_BUSY` retries before this client
    /// connected.
    pub ipc_busy_retries: u32,
}

/// Build-history metadata attached to a session-owned compile.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CompileLifecycle {
    pub session_id: u64,
    pub crate_name: String,
    pub target_dir: String,
    pub started_at_ms: i64,
}

/// Typed compile cache outcome carried on [`CompileResponseBody`] and
/// streaming `CompileDone` (soldr#5136). Wire encoding preserves `1=Hit`,
/// `2=Miss`, `3=Error`, `0=Unknown` (infra failure sentinel).
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum CacheOutcome {
    Hit,
    Miss,
    Error,
    /// Infrastructure failure before a compile cache verdict was reached (`-1`).
    InfraFailure,
    #[default]
    Unknown,
}

impl CacheOutcome {
    #[must_use]
    pub const fn to_wire(self) -> i32 {
        match self {
            Self::Hit => 1,
            Self::Miss => 2,
            Self::Error => 3,
            Self::InfraFailure => -1,
            Self::Unknown => 0,
        }
    }

    #[must_use]
    pub const fn from_wire(raw: i32) -> Self {
        match raw {
            1 => Self::Hit,
            2 => Self::Miss,
            3 => Self::Error,
            -1 => Self::InfraFailure,
            _ => Self::Unknown,
        }
    }

    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Hit => "hit",
            Self::Miss => "miss",
            Self::Error => "error",
            Self::InfraFailure => "infra_failure",
            Self::Unknown => "unknown",
        }
    }
}

impl std::fmt::Display for CacheOutcome {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(self.as_str())
    }
}

/// A completed compile's result from the embedded service. Carries the captured rustc
/// output verbatim so the wrapper can replay it onto its own stdout /
/// stderr before exiting with `exit_code`.
#[derive(Debug, Clone)]
pub struct CompileResponseBody {
    pub exit_code: i32,
    pub stdout: Vec<u8>,
    pub stderr: Vec<u8>,
    pub cached: bool,
    pub cache_outcome: CacheOutcome,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct TargetRegistryRow {
    pub path: String,
    pub last_used: i64,
}

#[derive(Debug, Clone)]
pub enum Response {
    Status(StatusInfo),
    TargetRegistryRows(Vec<TargetRegistryRow>),
    TargetRegistryRemoved {
        removed: u32,
    },
    /// Acknowledges graceful shutdown and identifies the daemon that accepted
    /// the request. Callers must wait on this responder, not a PID sampled
    /// before the request.
    ShuttingDown(ShutdownAck),
    Builds(Vec<BuildRecord>),
    Error(String),
    /// Typed error response carrying a structured [`WireErrorKind`] alongside
    /// the human-readable detail (soldr#5753).
    TypedError {
        kind: WireErrorKind,
        message: String,
    },
    /// The daemon is retiring and will not serve this request.
    ///
    /// soldr#1838 Phase 2. Distinct from [`Response::Error`], which means the
    /// daemon encountered an internal compile-service error. The mandatory
    /// broker route reports both as hard failures while preserving the
    /// distinction for diagnostics and graceful-drain attribution.
    /// #1837 narrowed that window by releasing the Windows pipe instance
    /// early; this closes it, for any request that still lands inside it.
    Retiring,
    /// Reply to [`Request::CookLookup`] on hit. Carries the on-disk
    /// path to the `<sha256>.tar.zst` artifact, the recorded sha256
    /// (verified by the caller before extraction), the byte size for
    /// hydration reporting, the recorded origin URL hint, and whether
    /// the hit was exact or a same-origin fallback seed.
    CookHit {
        sha256: [u8; 32],
        path: String,
        size_bytes: u64,
        origin_url_normalized: Option<String>,
        matched_recipe_hash: Option<[u8; 32]>,
        exact_recipe_match: bool,
        branch_name: Option<String>,
        compile_duration_ms: u64,
        save_elapsed_ms: u64,
    },
    /// Reply to [`Request::CookLookup`] when neither an exact nor
    /// fallback artifact is available. `previous_origin_recipe_hashes`
    /// is a diagnostic: at most 8 prior recipe hashes recorded under
    /// the same `(origin, triple, profile, channel, rustc)` matrix,
    /// newest-first.
    CookMiss {
        previous_origin_recipe_hashes: Vec<[u8; 32]>,
    },
    /// Generic ack for fire-and-forget-style request/response calls
    /// that don't carry a payload (used by [`Request::CookRecord`]).
    Ack,
    /// Acknowledges [`Request::BuildSessionStart`] and reports the compile
    /// limit the answering daemon is running with (soldr#2023).
    ///
    /// A dedicated variant rather than more fields on [`Response::Ack`]:
    /// `Ack` is the shared no-payload reply for several requests, and this
    /// payload is meaningful for exactly one of them. It rides on this
    /// request because the front door already issues it once per build, so
    /// the client learns the daemon's limit for free — a fresh
    /// [`Request::Status`] round-trip on the build path would add IPC to a
    /// path already carrying a documented fixed overhead (#1843).
    BuildSessionStarted {
        compile_jobs: u32,
        compile_jobs_source: String,
    },
    /// Reply to [`Request::CompileStats`] (soldr#1368): the embedded
    /// zccache service's cumulative compile counters.
    CompileStats(CompileStatsInfo),
    /// Reply to [`Request::FlushCaches`]. `complete` is false if any
    /// pending write, index update, or named persistence step failed to
    /// finish successfully before its bound.
    CacheFlushed(CacheFlushInfo),
    /// Reply to [`Request::BuildLogInputs`] (soldr#1814 slice 2a).
    ///
    /// `record` is `None` when the daemon holds no row for the session, which
    /// is a normal outcome rather than an error — the CLI renders the log
    /// without it, exactly as the direct SQLite path did.
    BuildLogInputs {
        events: Vec<crate::daemon::db::Event>,
        /// Boxed so this variant does not dominate the size of every
        /// `Response`: `BuildRecord` is wide (several `String`s plus a
        /// `Vec<BuildMissReason>`), and inlining it here tripped
        /// `clippy::large_enum_variant`. `Vec<BuildRecord>` in
        /// [`Response::Builds`] is fine for the same reason a `Box` is —
        /// the payload lives behind a pointer.
        record: Option<Box<BuildRecord>>,
    },
    /// Reply to [`Request::ShouldWarnCargoDebugDefault`] (soldr#1814 slice 2c).
    ///
    /// `emit` is true when the caller should print the warning. The daemon
    /// has already recorded the repo, so a second identical request inside
    /// the throttle window answers false.
    CargoDebugWarning {
        emit: bool,
    },
    /// The requested resident compile permits are now held by this connection.
    ResidentCapacityAcquired {
        permits: u32,
    },
    /// Reply to [`Request::DumpDiagnostics`] (v29, soldr#3813).
    DiagnosticsDump {
        report: String,
    },
}

impl Response {
    /// Construct a typed `Busy` error response (e.g. control concurrency limit reached).
    #[must_use]
    pub fn busy(message: impl Into<String>) -> Self {
        Self::TypedError {
            kind: WireErrorKind::Busy,
            message: message.into(),
        }
    }

    /// Construct a typed `Contention` error response (e.g. SQLite WAL/busy lock contention).
    #[must_use]
    pub fn contention(message: impl Into<String>) -> Self {
        Self::TypedError {
            kind: WireErrorKind::Contention,
            message: message.into(),
        }
    }

    /// Construct a typed `VersionMismatch` error response.
    #[must_use]
    pub fn version_mismatch(message: impl Into<String>) -> Self {
        Self::TypedError {
            kind: WireErrorKind::VersionMismatch,
            message: message.into(),
        }
    }
}

/// Identity of the daemon generation that accepted a shutdown request.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ShutdownAck {
    pub pid: u32,
    pub generation: u64,
}

/// Structured checkpoint result from the embedded zccache service.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct CacheFlushInfo {
    pub complete: bool,
    pub pending_writes_drained: bool,
    pub index_writer_drained: bool,
    pub steps: Vec<CacheFlushStepInfo>,
    pub artifact_entries: u64,
    pub metadata_entries: u64,
}

impl CacheFlushInfo {
    /// Recompute completeness from every constituent field instead of trusting
    /// only the peer-provided summary bit.
    pub fn is_complete(&self) -> bool {
        self.complete
            && self.pending_writes_drained
            && self.index_writer_drained
            && self
                .steps
                .iter()
                .all(|step| step.status == FlushStepStatus::Completed)
    }

    pub fn incomplete_reason(&self) -> String {
        let mut reasons = Vec::new();
        if !self.pending_writes_drained {
            reasons.push("pending_writes=timed_out".to_owned());
        }
        if !self.index_writer_drained {
            reasons.push("index_writer=timed_out".to_owned());
        }
        reasons.extend(
            self.steps
                .iter()
                .filter(|step| step.status != FlushStepStatus::Completed)
                .map(|step| match &step.error {
                    Some(error) => format!("{}={} ({error})", step.step, step.status),
                    None => format!("{}={}", step.step, step.status),
                }),
        );
        if reasons.is_empty() && !self.complete {
            reasons.push("daemon_reported_incomplete".to_owned());
        }
        reasons.join(", ")
    }
}

/// Closed set of per-step cache flush statuses (soldr#5136).
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum FlushStepStatus {
    Completed,
    #[default]
    Failed,
    TimedOut,
}

impl FlushStepStatus {
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Completed => "completed",
            Self::Failed => "failed",
            Self::TimedOut => "timed_out",
        }
    }

    #[must_use]
    pub fn from_wire(raw: &str) -> Self {
        match raw {
            "completed" => Self::Completed,
            "timed_out" => Self::TimedOut,
            _ => Self::Failed,
        }
    }
}

impl std::fmt::Display for FlushStepStatus {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(self.as_str())
    }
}

/// Result of one named embedded-cache persistence step.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct CacheFlushStepInfo {
    pub step: String,
    pub status: FlushStepStatus,
    pub error: Option<String>,
}

/// Cumulative compile counters from the embedded zccache service
/// (soldr#1368). A monotonic snapshot; `soldr session end` diffs two
/// snapshots (start baseline vs. end) to report per-session hit/miss
/// figures. Mirrors the fields of `zccache::embedded::ServiceStats` that
/// soldr surfaces; kept as a plain struct so the daemon layer never has
/// to import `zccache::embedded::*`.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct CompileStatsInfo {
    pub total_compilations: u64,
    pub cache_hits: u64,
    pub cache_misses: u64,
    pub non_cacheable: u64,
    pub compile_errors: u64,
    pub time_saved_ms: u64,
    #[serde(default)]
    pub staged_profile: Option<StagedProfileInfo>,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct StagedProfileInfo {
    #[serde(default)]
    pub counters: std::collections::BTreeMap<String, u64>,
    #[serde(default)]
    pub timings_ns: std::collections::BTreeMap<String, u64>,
    #[serde(default)]
    pub bytes: std::collections::BTreeMap<String, u64>,
    #[serde(default)]
    pub failures: std::collections::BTreeMap<String, u64>,
}

/// Compile-dispatch backend advertised in [`StatusInfo`] (soldr#5136).
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum CompileBackend {
    #[default]
    Embedded,
}

impl CompileBackend {
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Embedded => COMPILE_BACKEND_EMBEDDED,
        }
    }

    #[must_use]
    pub fn from_wire(_raw: &str) -> Self {
        Self::Embedded
    }
}

impl std::fmt::Display for CompileBackend {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(self.as_str())
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct StatusInfo {
    pub version: u32,
    pub pid: u32,
    /// Process-start generation shared with [`ShutdownAck`].
    pub generation: u64,
    pub uptime_secs: u64,
    pub request_count: u64,
    /// Cook-index aggregate stats (issue #576).
    pub cook_stats: Option<CookStats>,
    /// Compile-dispatch backend label. Always [`CompileBackend::Embedded`]
    /// since #980 L1's second pass — the legacy "wrapped" fork-zccache.exe
    /// backend is gone. Field retained on the wire so v6 status snapshots
    /// stay stable for telemetry consumers.
    #[serde(default)]
    pub compile_backend: CompileBackend,
    /// soldr#2023: the compile-concurrency limit this daemon applied when it
    /// started, and the precedence tier it came from.
    ///
    /// Deliberately the *applied* value, not a fresh resolution. A daemon
    /// outlives the environment that spawned it, so re-resolving here would
    /// report the limit a new daemon would pick — which is exactly the value
    /// a caller wants to compare *against*, and useless as both halves of
    /// the comparison.
    #[serde(default)]
    pub compile_jobs: u32,
    #[serde(default)]
    pub compile_jobs_source: String,
    /// soldr#3815: compiles in flight right now. The broker consults this
    /// before reaping a route whose requesters have exited. `None` means the
    /// daemon did not report it (an image that predates the field): unknown,
    /// never idle.
    #[serde(default)]
    pub in_flight_compiles: Option<u32>,
    /// Includes cleanup workers whose async awaiter was cancelled. Absent on
    /// legacy daemons: consumers must treat absence as unknown, never idle.
    #[serde(default)]
    pub maintenance_active: Option<bool>,
    #[serde(default)]
    pub admission: Option<crate::core::wire::proto::WireAdmissionProgress>,
    /// soldr#5210: the daemon's package version (`CARGO_PKG_VERSION`). One
    /// daemon owns a root across versions (soldr#4339), so a client of
    /// another version must ask the owner's route for this version, and
    /// `soldr daemon status` reports it instead of the CLI's own. `None` from
    /// an image that predates the field: unknown, never assumed equal.
    #[serde(default)]
    pub package_version: Option<String>,
    /// soldr#5665: clients currently queued for or holding a resident-capacity
    /// lease (`Request::AcquireResidentCapacity`). Absent on legacy daemons:
    /// consumers must treat absence as unknown, never idle.
    #[serde(default)]
    pub active_resident_leases: Option<u32>,
    /// soldr#5665: whether any front-door build currently holds or waits on
    /// `BuildRootLease`. Absent on legacy daemons: unknown, never idle.
    #[serde(default)]
    pub has_active_build_lease: Option<bool>,
    /// Open and leaked handles of the daemon. Absent on legacy daemons:
    /// unknown, never clean.
    #[serde(default)]
    pub handles: Option<Box<crate::core::wire::proto::WireHandleReport>>,
}

/// Canonical `compile_backend` value emitted by the daemon. The
/// "wrapped" label and its associated dispatch path were deleted in
/// #980 L1 second pass; the daemon now always advertises this value.
pub const COMPILE_BACKEND_EMBEDDED: &str = "embedded";

impl StatusInfo {
    /// Resolve `cook_stats` to a concrete value, treating `None` as
    /// the zero state.
    pub fn cook_stats_or_zero(&self) -> CookStats {
        self.cook_stats.clone().unwrap_or_default()
    }
}

/// Aggregate counts for the cook-artifact index. Surfaced through
/// [`Request::Status`] and rendered by `soldr daemon status` /
/// `soldr doctor`.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct CookStats {
    /// Number of rows currently in `cook_index_v2`.
    pub entries: u64,
    /// Sum of `size_bytes` across all rows.
    pub total_bytes: u64,
    /// Number of [`Request::CookLookup`] hits served by the running
    /// daemon since its last startup. Resets across daemon restarts.
    pub hits_this_session: u64,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct BuildCacheSummary {
    pub hits: u64,
    pub misses: u64,
    pub non_cacheable: u64,
    pub errors: u64,
    pub compilations: u64,
    pub time_saved_ms: u64,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct BuildLogPaths {
    pub zccache_session_id: Option<String>,
    pub cache_dir: Option<String>,
    pub session_log_path: Option<String>,
    pub journal_path: Option<String>,
    pub session_stats_path: Option<String>,
    pub compile_journal_path: Option<String>,
    pub archived_session_log_path: Option<String>,
    pub archived_journal_path: Option<String>,
    pub archived_session_stats_path: Option<String>,
    pub archived_compile_journal_path: Option<String>,
    pub private_daemon_name: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct BuildMissReason {
    pub reason: String,
    pub count: u64,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct BuildRecord {
    pub session_id: u64,
    pub repo_root: String,
    pub started_at_ms: i64,
    pub ended_at_ms: Option<i64>,
    pub exit_code: Option<i32>,
    pub total_wall_ms: Option<u64>,
    pub crate_count: u32,
    pub slowest_crate_us: Option<u64>,
    pub slowest_crate_name: Option<String>,
    pub cache_summary: Option<BuildCacheSummary>,
    pub log_paths: Option<BuildLogPaths>,
    pub miss_reasons: Vec<BuildMissReason>,
}

#[cfg(test)]
mod tests {
    use super::*;

    // Deliberately pinned to a literal: bumping the constant must be a
    // conscious act, because peers at different versions reject each other.
    // soldr#2023 renamed this from the v20 spelling when the daemon began
    // publishing its applied compile limit.
    #[test]
    fn protocol_version_is_v29_with_diagnostics_dump() {
        assert_eq!(PROTOCOL_VERSION, 29);
    }

    #[test]
    fn chunk_bytes_is_64_kib() {
        // #983 Phase 5b — declared in the protocol so the daemon and
        // wrapper agree on the frame-size budget without re-importing
        // an opaque constant from each other's modules.
        assert_eq!(CHUNK_BYTES, 64 * 1024);
    }

    #[test]
    fn cache_flush_completeness_is_derived_not_blindly_trusted() {
        let mut report = CacheFlushInfo {
            complete: true,
            pending_writes_drained: true,
            index_writer_drained: true,
            steps: vec![CacheFlushStepInfo {
                step: "depgraph".into(),
                status: FlushStepStatus::Completed,
                error: None,
            }],
            ..Default::default()
        };
        assert!(report.is_complete());
        report.steps[0].status = FlushStepStatus::Failed;
        assert!(!report.is_complete());
    }

    #[test]
    fn cook_stats_or_zero_defaults_to_zero() {
        let info = StatusInfo {
            version: PROTOCOL_VERSION,
            pid: 1,
            generation: 2,
            uptime_secs: 0,
            request_count: 0,
            cook_stats: None,
            compile_backend: CompileBackend::Embedded,
            compile_jobs: 8,
            compile_jobs_source: "default".to_string(),
            in_flight_compiles: Some(0),
            maintenance_active: Some(false),
            admission: None,
            package_version: None,
            active_resident_leases: Some(0),
            has_active_build_lease: Some(false),
            handles: None,
        };
        assert_eq!(info.cook_stats_or_zero(), CookStats::default());
    }
}
