//! Shared foundational types for soldr.
//!
//! The `core` module owns target-triple resolution, `~/.soldr/`
//! layout (`SoldrPaths` / `SoldrConfig`), `SoldrError`, and the
//! runtime toolchain-discovery helpers. It is split across
//! sub-modules but the external API (`crate::core::*` /
//! `soldr_cli::core::*`) is preserved via re-exports below — every
//! identifier consumers reach for must show up in this `mod.rs`.

use std::ffi::OsStr;
use std::io::Read;
use std::path::PathBuf;
use std::process::{Command, Output, Stdio};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Arc;
use std::thread::{self, JoinHandle};
use std::time::{Duration, Instant};

use thiserror::Error;

pub mod broker_types;
/// soldr#5656 — typed successful-build output and Dylint library export validation.
pub mod build_output;
/// soldr#941/#2336 — single-source-of-truth for the canonical 9-target list.
/// Mirror of `[workspace.metadata.soldr].targets` in the root
/// `Cargo.toml`; a parity test enforces byte-equality.
pub mod canonical_targets;
pub mod cargo_target_dir;
pub mod clud;
pub mod cpu_topology;
/// soldr#5420 — shared closed-set domain enums (`OutputFormat`, `CacheOutcome`, etc.).
pub mod domain_enums;
/// soldr#4200 — central typed environment-variable key registry (`EnvKey`).
pub mod env;
pub mod env_family;
pub mod env_flag;
pub mod env_plan;
pub mod fs_roles;
pub mod rustflags;
pub mod tools;
// Existing callers still import core::git; keep one adapter implementation.
pub use tools::git;
pub mod installer_watchdog;
/// soldr#1761 — soldr-owned compile concurrency limit, resolved once
/// and shared by the admission queue and the compile semaphore.
pub mod jobs;
pub mod linker_kind;
/// soldr#4218 — lint priority scheduling tokens shared by CLI and daemon.
pub mod lint_priority;
/// soldr#5133 — policy-enforced child-process construction.
pub mod managed_command;
/// soldr#3407 — zccache cache-hit delivery mode (`ZCCACHE_MODE`), resolved
/// once and injected on the cargo child.
pub mod materialization_mode;
mod network_error;
/// soldr#5600 — dependency-neutral normalized path primitive for cache keys.
pub mod normalized_path;
mod paths;
pub mod quiet;
pub mod rustup_home_lock;
/// soldr#4308 -- `SOLDR_SCOPE` and the read-only `SOLDR_TOOLCHAIN_LOWER`.
pub mod scope;
/// soldr#3098 -- staged-write / child-spawn exclusion (re-export of the
/// platform leaf's lock).
pub mod spawn_exclusion;
/// soldr#4780 -- macOS Spotlight `.metadata_never_index` exclusion marker.
pub mod spotlight;
pub mod storage_kind;
mod sync_tool_bridge;
mod target_triple;
mod temp;
pub mod tool_output;
pub mod toolchain_channel;
pub mod toolchain_channels;
pub mod toolchain_homes;
pub mod toolchain_install_tripwire;
mod toolchain_manifest;
pub mod toolchain_policy;
mod toolchain_resolve;
pub mod toolchain_verify;
/// soldr#5134 — typed root/store directories and platform IPC endpoints.
pub mod typed_paths;
pub mod validated_types;
pub mod wire;
/// soldr#2545 / soldr#5133 — sealed `RUSTC_WRAPPER` effective-identity mirror.
pub mod wrapper_identity;

/// Encode bytes as lowercase hexadecimal.
#[must_use]
pub fn hex_lower(bytes: &[u8]) -> String {
    const HEX: &[u8; 16] = b"0123456789abcdef";
    let mut out = String::with_capacity(bytes.len() * 2);
    for byte in bytes {
        out.push(HEX[(byte >> 4) as usize] as char);
        out.push(HEX[(byte & 0x0F) as usize] as char);
    }
    out
}

pub use crate::platform::host::facts::{HostArch, HostLibc, HostOs};
pub use broker_types::{
    Blake3Digest, BoundedConcurrency, BrokerServiceName, BrokerVersion, InvalidBlake3Digest,
    InvalidBrokerServiceName, InvalidSessionId, InvalidVersionToken, ServiceVersion, SessionId,
    BROKER_SERVICE_NAME_HEX_LEN, BROKER_SERVICE_NAME_PREFIX, MAX_SESSION_ID_LEN,
};
pub use build_output::{
    DylibBinaryFormat, DylintLibraryValidationError, FailedBuildOutputError, SuccessfulBuildOutput,
    ValidatedDylintLibrary, DYLINT_VERSION_SYMBOL,
};
pub use canonical_targets::{canonical_targets, is_canonical, CANONICAL_TARGETS};
pub use clud::{running_under_clud, CLUD_SESSION_ENV_VAR};
pub use domain_enums::{
    CacheGcOutcome, CacheOutcome, CiTestStage, CodegenBackend, CompileBackend, CompileJobsSource,
    DriverMode, LinkMode, LintAttestStep, OutputFormat, ReverseAnomalyClassification, ShimKind,
    ZccacheBinarySource,
};
pub use env::{
    snapshot_vars, snapshot_vars_os, CommandEnvExt, EnvKey, EnvKeyMeta, EnvOwner, EnvParseError,
    EnvValue, EnvValueKind, EnvVisibility,
};
pub use env_family::{
    cargo_target_segment, is_linux_bundle_scoped_base, CommandTargetEnvExt, EnvFamily, EnvName,
    TargetEnvKey,
};
pub use env_flag::{flag, flag_value, foreign_flag, foreign_flag_value, is_off_value};
pub use env_plan::{
    flag_global_key, is_rustflags_key, is_target_rustflags_key, CFlagItem, CFlags, EnvPlanValue,
    TargetEnvPlan,
};
pub use fs_roles::{BundleLocation, ReadOnlyLowerDir, WritableManagedDir, WritableRustupHome};
pub use installer_watchdog::{
    installer_safety_timeout, installer_stall_timeout, run_installer_command,
    run_installer_command_output, run_installer_command_with_stderr_tail, InstallerWatchdogConfig,
    DEFAULT_INSTALLER_SAFETY_TIMEOUT_SECS, DEFAULT_INSTALLER_STALL_TIMEOUT_SECS,
    INSTALLER_SAFETY_TIMEOUT_ENV_VAR, INSTALLER_STALL_TIMEOUT_ENV_VAR,
};
pub use linker_kind::{InvalidLinkerKind, LinkerKind};
pub use managed_command::{ChildEnvPolicy, ManagedCommand, WrapperEnvAction};
pub use network_error::{NetworkError, NetworkFailureKind};
pub use normalized_path::{lexical_normalize, strip_windows_verbatim_prefix, NormalizedPath};
pub use paths::{
    default_root, resolve_cargo_home, resolve_rustup_home, AutoGcConfig, CookConfig, GcConfig,
    InstallConfig, PinsConfig, PruneConfig, RustupHomeAnchor, SoldrConfig, SoldrConfigLoadError,
    SoldrPaths, MANAGED_SHIM_VERSION, SMALL_TOOL_LOG_FILE, SOLDR_CACHE_DIR_ENV_VAR,
    SOLDR_RUSTUP_HOME_ENV_VAR, SOLDR_SHARED_TOOLS_DIR_ENV_VAR, SOLDR_TOOLCHAIN_STORE_ENV_VAR,
};
pub use rustflags::{
    CrtLinkage, RustFlagItem, RustFlags, ZthreadsStripResult, ENCODED_RUSTFLAGS_SEP,
};
pub use scope::{
    current_scope, toolchain_lower, ReadOnlyLowerError, ScopeId, SOLDR_SCOPE_ENV_VAR,
    SOLDR_TOOLCHAIN_LOWER_ENV_VAR,
};
pub use storage_kind::{SoldrStorageKind, StorageAccountingEntry};
pub use target_triple::{Arch, Env, Os, TargetTriple, CANONICAL_TARGET_TRIPLES};
pub use temp::{
    ensure_temp_root, ensure_temp_root_for, ensure_temp_root_normalized, replace_file_with_dir,
    temp_root, temp_root_for, SOLDR_TMPDIR_ENV_VAR,
};
pub use toolchain_channel::{ToolchainChannel, ToolchainChannelError};
pub use toolchain_channels::{
    embedded_toolchain_channels_json, embedded_toolchain_channels_manifest,
    embedded_toolchain_channels_sha256, max_semver_channel, ChannelRustSpec, ChannelSpec,
    ChannelToolsSpec, DriverAssetRef, DylintBundleName, DylintBundleSpec, DylintBundleStatus,
    ToolchainChannelsManifest, DEFAULT_FLOATING_CHANNEL_NAME, TOOLCHAIN_CHANNELS_ASSET_NAME,
    TOOLCHAIN_CHANNELS_SCHEMA_VERSION,
};
pub use toolchain_install_tripwire::{
    forbid_toolchain_install_tripwire, FORBID_TOOLCHAIN_INSTALL_ENV_VAR, TEST_RUSTUP_BIN_ENV_VAR,
};
pub use toolchain_manifest::{
    read_rust_toolchain_manifest, read_rust_toolchain_manifest_from_ancestors, PluginSpec,
    RustToolchainManifest, SoldrCookManifest, SoldrManifestSection, SoldrTestManifest,
};
pub use toolchain_policy::{
    blessed_dylint_alternatives, blessed_rust_alternatives, check_blessed_dylint_selection,
    check_blessed_rust_channel, check_blessed_rust_std, format_unblessed_error,
    format_unblessed_warning, is_blessed_rust_channel, is_bundle_blessed_for_host,
    read_toolchain_policy, read_toolchain_policy_from_ancestors, resolve_toolchain, AxisOverride,
    DylintChannelPolicy, EffectiveChannelMode, FloatingChannelTrack, ManifestSource, PolicySource,
    ResolutionSource, ResolvedToolchain, ToolchainChannelMode, ToolchainConformanceMode,
    ToolchainEnvOverrides, ToolchainPolicy, ToolchainResolutionInputs, UnblessedComponent,
    UnblessedToolchainDiagnostic, BLESSED_TOOLCHAIN_POLICY_EXPIRES, BLESSED_TOOLCHAIN_POLICY_ID,
    SOLDR_TOOLCHAIN_CHANNEL_ENV_VAR, SOLDR_TOOLCHAIN_CHANNEL_SHA256_ENV_VAR,
    UNBLESSED_WARNING_BANNER_PREFIX,
};
pub use toolchain_resolve::{
    apply_implicit_rustup_home, apply_implicit_toolchain_homes, find_rust_toolchain_manifest,
    probe_toolchain_binary, suppress_windows_console_window,
};
pub use typed_paths::{DaemonStateDir, IpcEndpoint, SoldrRoot, ZccacheStoreDir};
pub use validated_types::{
    NonEmptyString, RustcVersionLine, Sha256Hex, TargetSpec, ValidationError, WorkspaceRelPath,
    WorkspaceRoot,
};
pub use wrapper_identity::WrapperOrigin;

pub const CARGO_HOME_ENV_VAR: &str = "CARGO_HOME";
pub const RUSTUP_HOME_ENV_VAR: &str = "RUSTUP_HOME";
pub const COMMAND_OUTPUT_TIMEOUT_ENV_VAR: &str = "SOLDR_COMMAND_OUTPUT_TIMEOUT_SECS";
/// Compiler-unit report path propagated from `soldr ci-test` stages to the
/// daemon through each wrapper request.
pub const CI_TEST_REPORT_PATH_ENV_VAR: &str = "SOLDR_CI_TEST_REPORT_PATH";
/// Name of the `soldr ci-test` stage that originated a compiler request.
pub const CI_TEST_STAGE_ENV_VAR: &str = "SOLDR_CI_TEST_STAGE";
pub const DEFAULT_COMMAND_OUTPUT_TIMEOUT_SECS: u64 = 60;
const KILLED_COMMAND_OUTPUT_REAP_TIMEOUT_SECS: u64 = 5;
/// How often [`command_output_with_timeout`] re-checks a still-running child.
/// Only bounds how late a genuinely silent command is noticed; it does not
/// bound how long a *progressing* command may run.
const COMMAND_OUTPUT_POLL_INTERVAL: Duration = Duration::from_millis(250);

// ---------------------------------------------------------------------------
// Errors
// ---------------------------------------------------------------------------

#[derive(Debug, Error)]
pub enum SoldrError {
    #[error("unsupported platform: {0}")]
    UnsupportedPlatform(String),
    #[error("no home directory found")]
    NoHomeDir,
    #[error("IO error: {0}")]
    Io(#[from] std::io::Error),
    #[error("network error: {0}")]
    Network(NetworkError),
    #[error("tool not found: {0}")]
    ToolNotFound(String),
    /// GitHub answered 404 for a release lookup: the repository or its
    /// releases do not exist. Unlike [`Self::ToolNotFound`] (an asset or tag
    /// not published *yet*) it is permanent and never retried (soldr#3911).
    #[error("tool not found: {0}")]
    ReleaseNotFound(String),
    #[error("archive error: {0}")]
    Archive(String),
    /// Front-door Cargo wait/inactivity timeout (`SOLDR_CARGO_WAIT_TIMEOUT_SECS`, soldr#5136).
    #[error("{message}")]
    CargoTimedOut {
        timeout_secs: u64,
        env_var: &'static str,
        message: String,
    },
    /// Failed to spawn a child command (soldr#5136).
    #[error("failed to invoke {context}: {source}")]
    CommandSpawn {
        context: String,
        #[source]
        source: std::io::Error,
    },
    /// Failed while waiting on a child command (soldr#5136).
    #[error("wait on {context} failed: {source}")]
    CommandWait {
        context: String,
        #[source]
        source: std::io::Error,
    },
    /// Subprocess or installer watchdog timed out (soldr#5136).
    #[error("{message}")]
    CommandTimedOut { message: String },
    /// Failed to read, capture, forward, or drain a child stdout/stderr pipe (soldr#5136).
    #[error("{message}")]
    CommandPipe {
        context: String,
        pipe: &'static str,
        message: String,
    },
    /// Child tool exited non-zero or returned unexpected output (soldr#5136).
    #[error("{message}")]
    CommandFailed { message: String },
    /// `SOLDR_CACHE_DIR` points at the `cache/` subdirectory of an existing soldr root (soldr#5136).
    #[error("{message}")]
    NestedCacheDir { message: String },
    /// Another soldr generation/process owns the daemon route or state (soldr#5136).
    #[error("{message}")]
    ForeignDaemonOwnership { message: String },
    /// Shared rustup home lock failure (preserves structured [`rustup_home_lock::RustupHomeLockError`], soldr#5136).
    #[error(transparent)]
    RustupHomeLock(#[from] rustup_home_lock::RustupHomeLockError),
    /// Invalid environment variable value (soldr#5136).
    #[error("invalid value {value:?} for {key}: {reason}")]
    InvalidEnvValue {
        key: &'static str,
        value: String,
        reason: String,
    },
    /// Failed to read a manifest file from disk (soldr#5136).
    #[error("failed to read {kind} at {}: {source}", path.display())]
    ManifestRead {
        kind: &'static str,
        path: PathBuf,
        #[source]
        source: std::io::Error,
    },
    /// Failed to parse a manifest file (soldr#5136).
    #[error("failed to parse {kind} at {}: {detail}", path.display())]
    ManifestParse {
        kind: &'static str,
        path: PathBuf,
        detail: String,
    },
    /// Test-only safety tripwire refused an operation (soldr#5136).
    #[error("{message}")]
    TripwireBlocked {
        env_var: &'static str,
        message: String,
    },
    /// Unregistered environment variable encountered in a build plan (soldr#5136).
    #[error("{message}")]
    UnregisteredEnvKey { key: String, message: String },
    /// Invalid relocated daemon binary/package layout (soldr#5136).
    #[error("{message}")]
    InvalidDaemonLayout { message: String },
    /// Failed to serialize structured JSON state (soldr#5136).
    #[error("failed to serialize {context}: {source}")]
    JsonSerialize {
        context: &'static str,
        #[source]
        source: serde_json::Error,
    },
    /// System clock error (soldr#5136).
    #[error("system clock is before unix epoch: {detail}")]
    SystemClock { detail: String },
    /// Invalid toolchain, plugin, or driver configuration/version pin (soldr#5136).
    #[error("{message}")]
    InvalidConfiguration { message: String },
    /// Requested Rust compiler, target `rust-std`, or Dylint bundle lacks a
    /// blessed pre-compiled artifact under `POL-TOOLCHAIN-STRICT-Q1-2027`
    /// (expires `2027-03-31`, soldr#5469).
    #[error(
        "{}",
        toolchain_policy::format_unblessed_error(component, requested, blessed_alternatives)
    )]
    UnblessedToolchain {
        component: UnblessedComponent,
        requested: String,
        blessed_alternatives: Vec<String>,
    },
    /// Checksum, size, signature, or publication-state integrity verification failure (soldr#5753).
    #[error("{message}")]
    IntegrityVerification { message: String },
    /// Toolchain or asset catalogue lookup, manifest validation, origin resolution,
    /// or cache promotion failure (soldr#5753).
    #[error("{message}")]
    Catalogue { message: String },
    /// Upstream release/commit/forge API error or malformed metadata response (soldr#5753).
    #[error("{message}")]
    RemoteApi { message: String },
    /// Fetched toolchain, bootstrap, or sysroot layout validation or installation failure (soldr#5753).
    #[error("{message}")]
    ToolchainInstall { message: String },
    /// Typed `rustup component` installation or file-conflict error (soldr#5753).
    #[error(transparent)]
    RustupComponent(#[from] RustupComponentError),
    #[error("{0}")]
    Other(String),
    /// An install would write into the read-only `SOLDR_TOOLCHAIN_LOWER`
    /// (soldr#4308).
    #[error(transparent)]
    ToolchainLowerReadOnly(#[from] scope::ReadOnlyLowerError),
}

/// Typed failure modes from `rustup component add` / component readiness checks
/// (soldr#5753, `FastLED/fbuild` run `52263496730`).
#[derive(Debug, Clone, PartialEq, Eq, Error)]
pub enum RustupComponentError {
    /// `rustup component add` refused to overwrite an existing untracked file
    /// in the toolchain tree (for example
    /// `error: failed to install component: 'rustc-dev-x86_64-unknown-linux-gnu', detected conflict: 'lib/rustlib/rustc-src/rust/Cargo.lock'`).
    #[error(
        "rustup failed to install component '{component}', detected conflict: '{}' \
         (uninstall and reinstall the toolchain under the rustup lock, or remove the stale conflicting file)",
        conflict_path.display()
    )]
    FileConflict {
        component: String,
        conflict_path: PathBuf,
    },
    /// `rustup component add` exited non-zero without a more specific typed cause.
    #[error(
        "rustup failed to add {component} to {channel} (exit {exit_code}). \
         If rustup output above says `detected conflict`, run `soldr rustup toolchain uninstall {channel}` then rerun `soldr dylint`."
    )]
    AddFailed {
        channel: String,
        component: String,
        exit_code: i32,
        stderr_excerpt: String,
    },
    /// `rustup component add` exited zero, yet the expected on-disk payload is still absent.
    #[error(
        "rustup reported success adding {component} to {channel}, but its on-disk payload \
         is still missing under {}",
        directory.display()
    )]
    MissingPayloadAfterInstall {
        channel: String,
        component: String,
        directory: PathBuf,
    },
}

// ---------------------------------------------------------------------------
// Version
// ---------------------------------------------------------------------------

/// The version this binary reports: the Cargo version, plus `+<suffix>` when
/// it was built with `SOLDR_VERSION_SUFFIX` (a locally patched build, e.g. the
/// Dell override `0.9.67+dell.<sha12>`). Compatibility checks that must match
/// the release line use `env!("CARGO_PKG_VERSION")` directly.
pub fn version() -> &'static str {
    env!("SOLDR_DISPLAY_VERSION")
}

/// The git commit this binary was built from, when the build stamped one.
///
/// Dev-channel builds (auto-release.yml `channel: dev`, gh-runner commit
/// pins) set `SOLDR_BUILD_COMMIT` at compile time so a host can prove which
/// commit it runs: `soldr version --json` reports it as `build_commit`.
/// Ordinary builds leave it unset (no build script, no cache churn).
pub fn build_commit() -> Option<&'static str> {
    build_commit_from(option_env!("SOLDR_BUILD_COMMIT"))
}

fn build_commit_from(raw: Option<&'static str>) -> Option<&'static str> {
    raw.map(str::trim).filter(|value| !value.is_empty())
}

#[cfg(test)]
mod build_commit_tests {
    use super::build_commit_from;

    #[test]
    fn build_commit_is_none_when_unset_or_blank() {
        assert_eq!(build_commit_from(None), None);
        assert_eq!(build_commit_from(Some("  ")), None);
        assert_eq!(build_commit_from(Some(" abc123 ")), Some("abc123"));
    }
}

// ---------------------------------------------------------------------------
// Home-dir resolution + small env helpers
// ---------------------------------------------------------------------------

/// Public accessor for the soldr home directory used by the `gc`
/// allowlist default (`~/dev`). Returns `Err` when no home dir can be
/// resolved.
pub fn user_home_dir() -> Result<PathBuf, SoldrError> {
    home_dir()
}

/// Expand `~` and `~/...` strings to absolute paths under the user's
/// home directory. Other inputs pass through unchanged.
pub fn expand_user_home(input: &str) -> PathBuf {
    if let Some(rest) = input.strip_prefix("~") {
        if let Ok(home) = home_dir() {
            let trimmed = rest.trim_start_matches(['/', '\\']);
            if trimmed.is_empty() {
                return home;
            }
            return home.join(trimmed);
        }
    }
    PathBuf::from(input)
}

pub(crate) fn soldr_root_from_env_var(
    value: Option<&OsStr>,
) -> Option<Result<PathBuf, SoldrError>> {
    non_empty_env_path(value).map(Ok)
}

pub(crate) fn non_empty_env_path(value: Option<&OsStr>) -> Option<PathBuf> {
    let value = value?;
    if value.is_empty() {
        return None;
    }
    Some(PathBuf::from(value))
}

pub fn home_dir() -> Result<PathBuf, SoldrError> {
    crate::platform::host::dirs::home().ok_or(SoldrError::NoHomeDir)
}

/// Run `command` to completion, failing only when it goes **silent** for the
/// budget — not when it merely takes a long time.
///
/// Before soldr#2974, this used the configured output timeout as a hard
/// wall-clock deadline, despite the name and the operator-facing
/// `SOLDR_COMMAND_OUTPUT_TIMEOUT_SECS` both promising an *output* timeout. Any
/// child that legitimately ran longer than 60s was killed mid-work. That is
/// how `soldr dylint` destroyed its own nightly install: the toolchain fetch
/// was still downloading when the deadline fired, and the partial tree it left
/// behind has no rustup manifest, so `rustup toolchain list` reports it as
/// installed while `rustup component add` refuses to repair it.
///
/// The budget now measures time since the last byte of output. A command that
/// keeps streaming runs as long as it needs; only genuine silence expires it.
/// `installer_watchdog::run_installer_command` already worked this way (10s
/// heartbeats under a 24h ceiling), which is why `rustup component add`
/// survived 70s of silent downloading in the same run that killed a sibling
/// call — two implementations of one idea, disagreeing.
pub fn command_output_with_timeout(
    command: &mut Command,
    context: &str,
) -> Result<Output, SoldrError> {
    command_output_with_timeout_inner(
        command,
        context,
        command_output_timeout(),
        CommandOutputTimeout::Inactivity,
        true,
    )
}

/// Run a command through soldr's sanctioned output-capture containment with a
/// caller-selected **wall-clock** deadline. This is for small host probes whose
/// timeout is a protocol property rather than user-configurable build policy.
/// Unlike [`command_output_with_timeout`], output does not extend this bound.
pub fn command_output_with_timeout_duration(
    command: &mut Command,
    context: &str,
    timeout: Duration,
) -> Result<Output, SoldrError> {
    command_output_with_timeout_inner(
        command,
        context,
        timeout,
        CommandOutputTimeout::WallClock,
        false,
    )
}

#[derive(Clone, Copy)]
enum CommandOutputTimeout {
    /// The user-configurable command setting measures a quiet interval.
    Inactivity,
    /// Bounded host probes must finish within their caller-provided deadline,
    /// even if a wedged child keeps writing progress-like output.
    WallClock,
}

fn command_output_with_timeout_inner(
    command: &mut Command,
    context: &str,
    timeout: Duration,
    timeout_kind: CommandOutputTimeout,
    suggest_timeout_override: bool,
) -> Result<Output, SoldrError> {
    command.stdout(Stdio::piped()).stderr(Stdio::piped());
    // Tree termination requires a group owned by this child, never our own.
    crate::platform::process::command::configure_process_group(command);
    crate::platform::process::command::configure_parent_death(command);
    let mut child = {
        // soldr#3098: spawns share, staged writes exclude.
        let _spawn = spawn_exclusion::spawn_shared();
        command.spawn().map_err(|source| SoldrError::CommandSpawn {
            context: context.to_owned(),
            source,
        })?
    };
    let started = Instant::now();
    // Milliseconds since `started` at which either pipe last produced bytes.
    // Shared with both reader threads; `Relaxed` is sufficient because the
    // value is only ever compared against a clock, never used to order other
    // memory.
    let last_output = Arc::new(AtomicU64::new(0));
    let stdout_reader = child
        .stdout
        .take()
        .map(|pipe| read_pipe_async(pipe, Arc::clone(&last_output), started));
    let stderr_reader = child
        .stderr
        .take()
        .map(|pipe| read_pipe_async(pipe, Arc::clone(&last_output), started));
    let status = loop {
        match crate::platform::wait::try_wait_for(&mut child, COMMAND_OUTPUT_POLL_INTERVAL)
            .map_err(|source| SoldrError::CommandWait {
                context: context.to_owned(),
                source,
            })? {
            Some(status) => break status,
            None => {
                let elapsed = started.elapsed();
                let timed_out = match timeout_kind {
                    CommandOutputTimeout::Inactivity => {
                        let silent_for = elapsed.saturating_sub(Duration::from_millis(
                            last_output.load(Ordering::Relaxed),
                        ));
                        silent_for >= timeout
                    }
                    CommandOutputTimeout::WallClock => elapsed >= timeout,
                };
                if !timed_out {
                    continue;
                }
                let kill_result = crate::platform::process::terminate::terminate_tree(&mut child);
                let reap_result = crate::platform::wait::try_wait_for(
                    &mut child,
                    Duration::from_secs(KILLED_COMMAND_OUTPUT_REAP_TIMEOUT_SECS),
                );
                let timeout_secs = timeout.as_secs();
                let elapsed_secs = elapsed.as_secs();
                let mut message = match timeout_kind {
                    CommandOutputTimeout::Inactivity => format!(
                        "{context} produced no output for {timeout_secs} seconds \
                         ({elapsed_secs}s elapsed)"
                    ),
                    CommandOutputTimeout::WallClock => {
                        format!("{context} timed out after {timeout_secs} seconds")
                    }
                };
                if suggest_timeout_override {
                    message.push_str(&format!(
                        " (set {COMMAND_OUTPUT_TIMEOUT_ENV_VAR} to override)"
                    ));
                }
                match kill_result {
                    Ok(detail) => message.push_str(&format!("; killed child process: {detail:?}")),
                    Err(err) => message.push_str(&format!("; kill failed: {err}")),
                }
                match reap_result {
                    Ok(Some(_)) => message.push_str("; reaped child process"),
                    Ok(None) => message.push_str(&format!(
                        "; process did not exit within {KILLED_COMMAND_OUTPUT_REAP_TIMEOUT_SECS} seconds after kill"
                    )),
                    Err(err) => message.push_str(&format!("; reap after kill failed: {err}")),
                }
                return Err(SoldrError::CommandTimedOut { message });
            }
        }
    };

    let stdout = join_pipe_reader(stdout_reader, context, "stdout")?;
    let stderr = join_pipe_reader(stderr_reader, context, "stderr")?;

    Ok(Output {
        status,
        stdout,
        stderr,
    })
}

/// Drain `pipe`, stamping `last_output` on every chunk.
///
/// Chunked rather than `read_to_end` because the stamp is the whole point:
/// `read_to_end` only returns at EOF, so it can report progress exactly once,
/// when the command is already over.
fn read_pipe_async<R>(
    mut pipe: R,
    last_output: Arc<AtomicU64>,
    started: Instant,
) -> JoinHandle<std::io::Result<Vec<u8>>>
where
    R: Read + Send + 'static,
{
    thread::spawn(move || {
        let mut bytes = Vec::new();
        let mut buffer = [0u8; 8192];
        loop {
            match pipe.read(&mut buffer) {
                Ok(0) => return Ok(bytes),
                Ok(read) => {
                    bytes.extend_from_slice(&buffer[..read]);
                    let elapsed_ms =
                        u64::try_from(started.elapsed().as_millis()).unwrap_or(u64::MAX);
                    // Monotonic: two readers race, and a stale stamp from the
                    // slower one must never move the deadline backwards.
                    last_output.fetch_max(elapsed_ms, Ordering::Relaxed);
                }
                Err(error) if error.kind() == std::io::ErrorKind::Interrupted => continue,
                Err(error) => return Err(error),
            }
        }
    })
}

fn join_pipe_reader(
    reader: Option<JoinHandle<std::io::Result<Vec<u8>>>>,
    context: &str,
    pipe_name: &'static str,
) -> Result<Vec<u8>, SoldrError> {
    match reader {
        Some(handle) => crate::platform::wait::join_for(handle, crate::platform::wait::HELPER_JOIN)
            .map_err(|_| SoldrError::CommandPipe {
                context: context.to_owned(),
                pipe: pipe_name,
                message: format!("{pipe_name} reader panicked or stalled for {context}"),
            })?
            .map_err(|err| SoldrError::CommandPipe {
                context: context.to_owned(),
                pipe: pipe_name,
                message: format!("failed to read {pipe_name} from {context}: {err}"),
            }),
        None => Ok(Vec::new()),
    }
}

pub fn command_output_timeout() -> Duration {
    crate::core::EnvKey::SoldrCommandOutputTimeoutSecs
        .var()
        .ok()
        .and_then(|value| command_output_timeout_from_str(&value))
        .unwrap_or_else(|| Duration::from_secs(DEFAULT_COMMAND_OUTPUT_TIMEOUT_SECS))
}

fn command_output_timeout_from_str(value: &str) -> Option<Duration> {
    value
        .parse::<u64>()
        .ok()
        .filter(|seconds| *seconds > 0)
        .map(Duration::from_secs)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn test_version() {
        assert_eq!(version(), env!("CARGO_PKG_VERSION"));
    }

    #[test]
    fn command_output_timeout_parses_positive_values_only() {
        assert_eq!(
            command_output_timeout_from_str("7"),
            Some(Duration::from_secs(7))
        );
        assert_eq!(command_output_timeout_from_str("0"), None);
        assert_eq!(command_output_timeout_from_str("not-a-number"), None);
    }

    #[test]
    fn hard_wall_clock_timeout_drains_pipe_filling_child_then_kills_and_reaps_it() {
        if crate::platform::host::facts::os() != crate::platform::host::facts::HostOs::Linux {
            return;
        }

        let script = "dd if=/dev/zero bs=1024 count=256 2>/dev/null; while :; do :; done";
        let started = std::time::Instant::now();
        let error = command_output_with_timeout_duration(
            Command::new("sh").args(["-c", script]),
            "pipe-filling test child",
            Duration::from_secs(1),
        )
        .expect_err("pipe-filling child must time out after its output drains");

        assert!(
            started.elapsed() < Duration::from_secs(15),
            "pipe filling must not prevent the bounded timeout (elapsed={:?})",
            started.elapsed()
        );
        let message = error.to_string();
        assert!(
            message.contains("timed out after 1 seconds"),
            "the hard probe timeout must remain wall-clock based: {message}"
        );
        assert!(message.contains("killed child process"), "{message}");
        assert!(message.contains("reaped child process"), "{message}");
    }

    #[test]
    fn command_output_timeout_kills_descendants() {
        if crate::platform::host::facts::os() == crate::platform::host::facts::HostOs::Windows {
            return;
        }
        let root = kernal_api::fs::TemporaryDirectory::new().expect("fixture directory");
        let pid_file = root.path().join("descendant.pid");
        // Write the descendant PID atomically (tmp + mv) and give `sh` a 3s
        // window (still 20x shorter than `sleep 60`) so heavy CI scheduling
        // cannot time out before the PID file is published (soldr#5668).
        let error = command_output_with_timeout_duration(
            Command::new("sh")
                .args([
                    "-c",
                    "sleep 60 & pid=$!; printf '%s\\n' \"$pid\" > \"$DESCENDANT_PID.tmp\" && mv \"$DESCENDANT_PID.tmp\" \"$DESCENDANT_PID\"; wait",
                ])
                .env_key(crate::core::EnvKey::DescendantPid, &pid_file),
            "probe with descendant",
            Duration::from_secs(3),
        )
        .expect_err("probe must time out");
        let pid: u32 = std::fs::read_to_string(&pid_file)
            .expect("descendant pid file must have been written before timeout")
            .trim()
            .parse()
            .expect("numeric pid");
        // Allow a bounded OS reap grace window after process-group termination
        // before declaring the descendant leaked.
        let reap_deadline = Instant::now() + Duration::from_secs(5);
        while crate::platform::process::inspect::is_alive(pid) && Instant::now() < reap_deadline {
            std::thread::sleep(Duration::from_millis(25));
        }
        let alive = crate::platform::process::inspect::is_alive(pid);
        if alive {
            let _ = crate::platform::process::terminate::signal_pid(pid, true);
        }
        assert!(!alive, "timeout left descendant {pid} alive: {error}");
    }

    /// The caller-selected probe deadline is deliberately different from the
    /// generic output-inactivity budget: a wedged host probe that keeps
    /// printing must still be contained within the declared wall-clock bound.
    #[test]
    fn explicit_duration_timeout_stops_a_chatty_child_and_reaps_it() {
        let mut command = chatty_command(30, 1);
        let started = Instant::now();
        let error = command_output_with_timeout_duration(
            &mut command,
            "chatty bounded probe",
            Duration::from_secs(1),
        )
        .expect_err("a bounded probe must not let continuing output extend its deadline");

        assert!(
            started.elapsed() < Duration::from_secs(15),
            "a chatty child must still be stopped at the explicit deadline (elapsed={:?})",
            started.elapsed()
        );
        let message = error.to_string();
        assert!(message.contains("timed out after 1 seconds"), "{message}");
        assert!(message.contains("killed child process"), "{message}");
        assert!(message.contains("reaped child process"), "{message}");
    }

    /// Host dispatch goes through `platform::host::facts`, never `cfg!`:
    /// `.github/scripts/platform_cfg_boundary_ratchet.py` and the
    /// `ban_platform_cfg_outside_boundary` lint both reject a raw host `cfg`
    /// here, and a test is not exempt from the boundary its production code
    /// keeps.
    fn host_is_windows() -> bool {
        crate::platform::host::facts::os() == crate::platform::host::facts::HostOs::Windows
    }

    /// Sleep `seconds` in a `cmd` one-liner without `timeout.exe`.
    ///
    /// The Windows target-run lanes put an MSYS `timeout` ahead of the Windows
    /// one on PATH, so `timeout /T 30 /NOBREAK` there fails instantly with
    /// `timeout: invalid time interval '/T'` and the child exits rather than
    /// sleeping. `ping -n` is the sleep the repo's own fake-cargo fixtures
    /// already use for this reason. `-n` counts pings, not gaps, so a
    /// `seconds`-long wait needs `seconds + 1`.
    fn windows_sleep(seconds: u64) -> String {
        format!("ping -n {} 127.0.0.1 >nul", seconds + 1)
    }

    /// A child that makes immediate, regular progress on both captured
    /// streams. The generic output watchdog must treat either stream as
    /// progress; a true wall-clock probe uses a separate test above.
    fn chatty_command(chunks: usize, gap_secs: u64) -> Command {
        chatty_command_ms(chunks, gap_secs * 1000)
    }

    fn chatty_command_ms(chunks: usize, gap_ms: u64) -> Command {
        if host_is_windows() {
            let mut command = Command::new("powershell.exe");
            command.args([
                "-NoProfile",
                "-NonInteractive",
                "-Command",
                &format!(
                    "1..{chunks} | ForEach-Object {{ Write-Output stdout-progress; [Console]::Error.WriteLine('stderr-progress'); Start-Sleep -Milliseconds {gap_ms} }}; Write-Output done"
                ),
            ]);
            command
        } else {
            let gap_str = if gap_ms.is_multiple_of(1000) {
                format!("{}", gap_ms / 1000)
            } else {
                format!("{:.3}", gap_ms as f64 / 1000.0)
            };
            let mut command = Command::new("sh");
            command.arg("-c").arg(format!(
                "i=0; while [ $i -lt {chunks} ]; do echo stdout-progress; echo stderr-progress >&2; sleep {gap_str}; i=$((i+1)); done; echo done"
            ));
            command
        }
    }

    fn generic_chatty_inactivity_budget() -> Duration {
        if host_is_windows() {
            // Windows target-run startup and pipe scheduling are routinely
            // slower than Linux. The child prints immediately and repeatedly,
            // then exceeds this budget, so this remains a real inactivity
            // regression rather than a tiny timing assertion.
            Duration::from_secs(10)
        } else {
            // On Unix, emit progress every 100 ms under a 2 s silence budget
            // (1.9 s continuous scheduling slack per chunk, vs 1.0 s pre-#5007)
            // so heavy concurrent load does not falsely trip the watchdog while
            // keeping the total test runtime ~2.3 s instead of 7 s.
            Duration::from_secs(2)
        }
    }

    /// soldr#2974: the budget is silence, not runtime. This command runs
    /// materially longer than the selected inactivity budget and must finish,
    /// because it never stops talking on either stream. Under the previous
    /// `wait_timeout(budget)` it was killed at that budget.
    #[test]
    fn a_command_that_keeps_producing_output_outlives_the_budget() {
        let budget = generic_chatty_inactivity_budget();
        let budget_secs = budget.as_secs().to_string();
        let _guard = EnvGuard::timeout(&budget_secs);
        let mut command = if host_is_windows() {
            let chunks = usize::try_from(budget.as_secs() + 2).expect("short test budget");
            chatty_command(chunks, 1)
        } else {
            // 23 * 100 ms = 2.3 s > 2 s budget, with 1.9 s slack per tick.
            chatty_command_ms(23, 100)
        };
        let started = Instant::now();
        let output = command_output_with_timeout(&mut command, "chatty probe")
            .expect("a continuously-progressing command must not be killed");
        assert!(output.status.success(), "{output:?}");
        assert!(
            started.elapsed() > budget,
            "the child must outlast the inactivity budget while both streams progress"
        );
        let text = String::from_utf8_lossy(&output.stdout);
        assert!(text.contains("done"), "child was cut short: {text:?}");
        assert!(
            String::from_utf8_lossy(&output.stderr).contains("stderr-progress"),
            "stderr progress must also reset the generic watchdog"
        );
    }

    /// The other half: silence still expires, and the message says so.
    #[test]
    fn a_silent_command_still_expires_and_names_the_silence() {
        let _guard = EnvGuard::timeout("1");
        let mut command = if host_is_windows() {
            let mut c = Command::new("cmd");
            c.arg("/C").arg(windows_sleep(30));
            c
        } else {
            let mut c = Command::new("/bin/sh");
            c.arg("-c").arg("sleep 30");
            c
        };
        let error = command_output_with_timeout(&mut command, "silent probe")
            .expect_err("a command that produces nothing must still expire");
        let message = error.to_string();
        assert!(
            message.contains("produced no output for 1 seconds"),
            "the message must name silence, not runtime: {message}"
        );
        assert!(message.contains("killed child process"), "{message}");
    }

    /// Scoped env mutation serialized by the process-wide test env lock.
    struct EnvGuard {
        _value: crate::test_util::ScopedEnv,
        _lock: std::sync::MutexGuard<'static, ()>,
    }

    impl EnvGuard {
        fn timeout(value: &str) -> Self {
            let lock = crate::test_util::TEST_PROCESS_ENV_LOCK
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner);
            Self {
                _value: crate::test_util::ScopedEnv::set(
                    EnvKey::SoldrCommandOutputTimeoutSecs,
                    value,
                ),
                _lock: lock,
            }
        }
    }
}
