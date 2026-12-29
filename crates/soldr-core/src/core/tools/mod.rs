//! Typed external tools. Callers see awaitable operations and decoded results,
//! never argv (`soldr#5511`, `soldr#5524`, `soldr#5548`).

use std::path::Path;
use std::process::{Command, Output};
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
pub mod rustc;
pub mod rustfmt;
pub mod rustup;
pub mod soldr_ui;
pub mod tailscale;

/// How a toolchain-family child resolves `RUSTUP_HOME` and `CARGO_HOME`.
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
        }
    }
}

use async_transport::{
    execute_command_until, resolve_git_trust_root_under_policy, AsyncCommandOutcome,
    AsyncCommandPolicy, AsyncCommandStream, AsyncDuplexChild, CleanupState, PartialOutputStatus,
    PipeDrainState,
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
