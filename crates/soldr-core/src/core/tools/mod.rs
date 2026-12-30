//! Typed external tools. Callers see awaitable operations and decoded results,
//! never argv (`soldr#5511`, `soldr#5524`, `soldr#5548`).

use std::ffi::{OsStr, OsString};
use std::path::Path;
use std::process::{Command, ExitStatus, Output};
use std::time::{Duration, Instant};

use kernal_api::rt::tokio;

use crate::core::{apply_implicit_toolchain_homes, CommandEnvExt as _, EnvKey, SoldrError};

pub mod async_transport;
pub mod cargo;
pub mod cargo_stream;
pub mod dylint;
pub mod gdb;
pub mod git;
pub mod passthrough;
pub mod perf;
pub mod registry;
pub mod rustc;
pub mod rustfmt;
pub mod rustup;
pub mod soldr_ui;
pub mod tailscale;

/// Typed, ordered environment overlay passed into tool options before
/// manifest rendering (`soldr#5729`), eliminating post-render `Command`
/// mutation across callers.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct ToolEnvOverlay {
    entries: Vec<(OsString, Option<OsString>)>,
}

impl ToolEnvOverlay {
    #[must_use]
    pub fn new() -> Self {
        Self::default()
    }

    #[must_use]
    pub fn is_empty(&self) -> bool {
        self.entries.is_empty()
    }

    pub fn set_key(&mut self, key: EnvKey, value: impl Into<OsString>) -> &mut Self {
        self.entries
            .push((OsString::from(key.name()), Some(value.into())));
        self
    }

    pub fn remove_key(&mut self, key: EnvKey) -> &mut Self {
        self.entries.push((OsString::from(key.name()), None));
        self
    }

    /// Replay explicit environment sets and removals from an already-prepared
    /// parent `Command` (used by front-door preflight probes and wrapper
    /// prebuilds that mirror a child command's environment).
    pub fn extend_from_command(&mut self, source: &Command) -> &mut Self {
        for (key, value) in source.get_envs() {
            self.entries
                .push((key.to_os_string(), value.map(OsStr::to_os_string)));
        }
        self
    }

    pub fn extend(&mut self, other: &Self) -> &mut Self {
        self.entries.extend(other.entries.iter().cloned());
        self
    }

    /// Return the last explicit override (`Some(Some(v))` for set, `Some(None)`
    /// for removed) matching `key`, or `None` if `key` is untouched.
    #[must_use]
    pub fn explicit(&self, key: EnvKey) -> Option<Option<&OsStr>> {
        self.entries
            .iter()
            .rev()
            .find(|(name, _)| key.matches(name))
            .map(|(_, value)| value.as_deref())
    }

    /// Effective value of `key` once this overlay is applied over the current
    /// process environment; empty values count as unset.
    #[must_use]
    pub fn effective(&self, key: EnvKey) -> Option<OsString> {
        let value = match self.explicit(key) {
            Some(explicit) => explicit.map(OsStr::to_os_string),
            None => key.get_os(),
        };
        value.filter(|v| !v.is_empty())
    }

    #[must_use]
    pub fn has_key(&self, key: EnvKey) -> bool {
        self.explicit(key).is_some()
    }

    pub(crate) fn apply_to(&self, cmd: &mut Command) {
        crate::core::env::apply_command_env(
            self.entries
                .iter()
                .map(|(key, value)| (key.as_os_str(), value.as_deref())),
            cmd,
        );
    }
}

impl crate::core::CommandEnvExt for ToolEnvOverlay {
    fn env_key<V: AsRef<OsStr>>(&mut self, key: EnvKey, value: V) -> &mut Self {
        self.set_key(key, value.as_ref().to_os_string())
    }

    fn env_remove_key(&mut self, key: EnvKey) -> &mut Self {
        self.remove_key(key)
    }
}

/// How a toolchain-family child resolves `RUSTUP_HOME`, `CARGO_HOME`, and any
/// companion loader library path.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum ToolchainHomePolicy<'a> {
    /// Inherit the ambient process environment without setting implicit homes.
    #[default]
    Inherit,
    /// Apply repo-local implicit `CARGO_HOME` / `RUSTUP_HOME` discovery rooted at `start_dir`.
    Implicit { start_dir: Option<&'a Path> },
    /// Explicitly pin `RUSTUP_HOME` and/or `CARGO_HOME`.
    Explicit {
        rustup_home: Option<&'a Path>,
        cargo_home: Option<&'a Path>,
    },
    /// Apply resolved-binary homes and optional companion loader search path
    /// (e.g. `LD_LIBRARY_PATH` / `DYLD_FALLBACK_LIBRARY_PATH`).
    Resolved {
        rustup_home: Option<&'a Path>,
        cargo_home: Option<&'a Path>,
        loader_path: Option<(EnvKey, &'a OsStr)>,
    },
}

impl ToolchainHomePolicy<'_> {
    pub(crate) fn apply(self, cmd: &mut Command) {
        match self {
            Self::Inherit => {}
            Self::Implicit { start_dir } => apply_implicit_toolchain_homes(cmd, start_dir),
            Self::Explicit {
                rustup_home,
                cargo_home,
            } => {
                if let Some(home) = rustup_home {
                    cmd.env_key(EnvKey::RustupHome, home);
                }
                if let Some(home) = cargo_home {
                    cmd.env_key(EnvKey::CargoHome, home);
                }
            }
            Self::Resolved {
                rustup_home,
                cargo_home,
                loader_path,
            } => {
                if let Some(home) = rustup_home {
                    cmd.env_key(EnvKey::RustupHome, home);
                }
                if let Some(home) = cargo_home {
                    cmd.env_key(EnvKey::CargoHome, home);
                }
                if let Some((key, value)) = loader_path {
                    cmd.env_key(key, value);
                }
            }
        }
    }
}

use async_transport::{
    drive_stream_with_watchdog, execute_command_until,
    execute_status_async as transport_execute_status_async, resolve_git_trust_root_under_policy,
    AsyncCommandOutcome, AsyncCommandPolicy, AsyncCommandStream, AsyncDuplexChild,
    CancellationToken, CleanupState, OutputLimits, PartialOutputStatus, PipeDrainState,
    StreamWatchdogConfig, WatchdogOutcome, DEFAULT_READ_CHUNK_BYTES,
};

/// Implement per tool, not per caller. The request type belongs to the
/// manifest, so one tool cannot accidentally receive another tool's flags.
///
/// `render` MUST remain pure and side-effect-free: no filesystem canonicalization,
/// no network I/O, and no process spawning.
trait ToolManifest {
    type Request<'a>;
    fn render(&self, request: Self::Request<'_>) -> Command;
    fn deadline(&self) -> Duration;
    fn context(&self) -> &'static str;

    /// Optional workspace path that needs async canonicalization before
    /// rendering (e.g. `git -c safe.directory=<canonical>`).
    fn deferred_trust_root(&self) -> Option<&Path> {
        None
    }

    /// Render `request` using an already-resolved canonical trust path supplied
    /// by the async execution layer. Defaults to [`ToolManifest::render`].
    fn render_with_resolved_trust(
        &self,
        request: Self::Request<'_>,
        _resolved_trust: Option<&Path>,
    ) -> Command {
        self.render(request)
    }
}

/// Execute a registered `ToolManifest` request asynchronously under `policy`.
///
/// Any blocking path canonicalization declared by [`ToolManifest::deferred_trust_root`]
/// runs inside this async execution layer under the same monotonic deadline.
async fn execute_async<M: ToolManifest>(
    manifest: &M,
    request: M::Request<'_>,
    policy: &AsyncCommandPolicy,
) -> Result<Output, SoldrError> {
    let started = Instant::now();
    let deadline_at = tokio::time::Instant::now() + policy.deadline;
    let resolved_trust = match manifest.deferred_trust_root() {
        Some(root) => {
            match resolve_git_trust_root_under_policy(
                root,
                deadline_at,
                policy.cancellation.as_ref(),
            )
            .await
            {
                Ok(path) => Some(path),
                Err(reason) => {
                    let outcome = AsyncCommandOutcome {
                        reason,
                        stdout: Vec::new(),
                        stderr: Vec::new(),
                        partial: PartialOutputStatus {
                            stdout: PipeDrainState::Partial,
                            stderr: PipeDrainState::Partial,
                            cleanup: CleanupState::NotNeeded,
                        },
                        elapsed: started.elapsed(),
                    };
                    return outcome.into_output(manifest.context(), "canonicalize");
                }
            }
        }
        None => None,
    };
    let command = manifest.render_with_resolved_trust(request, resolved_trust.as_deref());
    let program = command.get_program().to_string_lossy().into_owned();
    let outcome = execute_command_until(command, policy, started, deadline_at).await;
    outcome.into_output(manifest.context(), &program)
}

/// Spawn a bidirectional (stdin + stdout + stderr) `ToolManifest` request
/// asynchronously under `policy`, sharing the monotonic deadline with any
/// `deferred_trust_root` resolution.
async fn spawn_duplex<M: ToolManifest>(
    manifest: &M,
    request: M::Request<'_>,
    policy: AsyncCommandPolicy,
) -> Result<AsyncDuplexChild, SoldrError> {
    let started = Instant::now();
    let deadline_at = tokio::time::Instant::now() + policy.deadline;
    let resolved_trust = match manifest.deferred_trust_root() {
        Some(root) => {
            match resolve_git_trust_root_under_policy(
                root,
                deadline_at,
                policy.cancellation.as_ref(),
            )
            .await
            {
                Ok(path) => Some(path),
                Err(reason) => {
                    let outcome = AsyncCommandOutcome {
                        reason,
                        stdout: Vec::new(),
                        stderr: Vec::new(),
                        partial: PartialOutputStatus {
                            stdout: PipeDrainState::Partial,
                            stderr: PipeDrainState::Partial,
                            cleanup: CleanupState::NotNeeded,
                        },
                        elapsed: started.elapsed(),
                    };
                    return match outcome.into_output(manifest.context(), "canonicalize") {
                        Err(err) => Err(err),
                        Ok(_) => Err(SoldrError::CommandFailed {
                            message: format!(
                                "{}: unexpected empty trust-resolution failure",
                                manifest.context()
                            ),
                        }),
                    };
                }
            }
        }
        None => None,
    };
    let command = manifest.render_with_resolved_trust(request, resolved_trust.as_deref());
    let program = command.get_program().to_string_lossy().into_owned();
    AsyncDuplexChild::spawn_until(command, policy, started, deadline_at).map_err(|outcome| {
        match outcome.into_output(manifest.context(), &program) {
            Err(err) => err,
            Ok(_) => SoldrError::CommandFailed {
                message: format!(
                    "{}: unexpected empty duplex startup failure",
                    manifest.context()
                ),
            },
        }
    })
}

/// Execute a registered `ToolManifest` request asynchronously with inherited
/// stdio under `policy`, returning only its [`ExitStatus`].
async fn execute_status_async<M: ToolManifest>(
    manifest: &M,
    request: M::Request<'_>,
    policy: &AsyncCommandPolicy,
) -> Result<ExitStatus, SoldrError> {
    let command = manifest.render(request);
    let program = command.get_program().to_string_lossy().into_owned();
    let outcome = transport_execute_status_async(command, policy).await;
    outcome
        .into_output(manifest.context(), &program)
        .map(|output| output.status)
}

/// Spawn a streaming `ToolManifest` request and supervise it with the async
/// progress watchdog (`soldr#5729`).
async fn execute_watched<M: ToolManifest>(
    manifest: &M,
    request: M::Request<'_>,
    cancellation: Option<CancellationToken>,
    config: &StreamWatchdogConfig,
) -> Result<WatchdogOutcome, SoldrError> {
    let mut policy = AsyncCommandPolicy::new(config.watchdog.safety_timeout);
    if config.is_forwarding() {
        policy = policy.with_output_limits(OutputLimits {
            max_stdout_bytes: usize::MAX,
            max_stderr_bytes: usize::MAX,
            read_chunk_bytes: DEFAULT_READ_CHUNK_BYTES,
        });
    }
    if let Some(token) = cancellation {
        policy = policy.with_cancellation(token);
    }
    let stream = spawn_streaming(manifest, request, policy)?;
    drive_stream_with_watchdog(stream, config).await
}

/// Spawn a streaming `ToolManifest` request asynchronously under `policy`.
fn spawn_streaming<M: ToolManifest>(
    manifest: &M,
    request: M::Request<'_>,
    policy: AsyncCommandPolicy,
) -> Result<AsyncCommandStream, SoldrError> {
    let command = manifest.render(request);
    let program = command.get_program().to_string_lossy().into_owned();
    AsyncCommandStream::spawn(command, policy).map_err(|outcome| {
        match outcome.into_output(manifest.context(), &program) {
            Err(err) => err,
            Ok(_) => SoldrError::CommandFailed {
                message: format!(
                    "{}: unexpected empty stream startup failure",
                    manifest.context()
                ),
            },
        }
    })
}

#[cfg(test)]
pub(crate) fn block_on_single_thread<F: std::future::Future>(future: F) -> F::Output {
    tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .expect("build single-thread test runtime")
        .block_on(future)
}
