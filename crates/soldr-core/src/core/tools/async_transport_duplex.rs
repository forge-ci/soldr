//! Bidirectional (piped stdin + stdout + stderr) drop-safe async child handle
//! extracted alongside `async_transport_stream.rs` (`soldr#5548`, `soldr#5728`).

use std::process::{Command, Stdio};
use std::time::Instant;

use kernal_api::rt::tokio;
use kernal_api::rt::tokio::io::AsyncReadExt as _;
use kernal_api::rt::tokio::process::{ChildStderr, ChildStdin, ChildStdout};

use super::{
    append_bounded, finish_child_wait, pre_cancelled_outcome, prepare_command, wait_cancelled,
    AsyncCommandOutcome, AsyncCommandPolicy, CleanupState, DrainBuffers, OutputStream,
    OwnedChildGuard, PartialOutputStatus, PipeDrainState, TerminationReason,
};

/// Drop-safe owner for a bidirectional async subprocess (piped stdin, stdout,
/// and stderr) executing under one shared monotonic [`AsyncCommandPolicy`].
///
/// Dropping this handle early immediately kills the owned process group via
/// [`OwnedChildGuard`], leaving zero orphan processes and zero leaked tasks.
pub struct AsyncDuplexChild {
    guard: OwnedChildGuard,
    policy: AsyncCommandPolicy,
    started: Instant,
    deadline_at: tokio::time::Instant,
}

impl AsyncDuplexChild {
    /// Spawn `command` with piped stdin, stdout, and stderr using a pre-started
    /// monotonic clock and deadline so pre-spawn async resolution shares the
    /// exact same operation budget.
    pub fn spawn_until(
        command: Command,
        policy: AsyncCommandPolicy,
        started: Instant,
        deadline_at: tokio::time::Instant,
    ) -> Result<Self, AsyncCommandOutcome> {
        if policy.is_cancelled() {
            return Err(pre_cancelled_outcome(started));
        }
        if tokio::time::Instant::now() >= deadline_at {
            return Err(AsyncCommandOutcome {
                reason: TerminationReason::TimedOut,
                stdout: Vec::new(),
                stderr: Vec::new(),
                partial: PartialOutputStatus {
                    stdout: PipeDrainState::Partial,
                    stderr: PipeDrainState::Partial,
                    cleanup: CleanupState::NotNeeded,
                },
                elapsed: started.elapsed(),
            });
        }
        let prepared = prepare_command(command, Stdio::piped(), &policy);
        let child = crate::platform::wait::spawn_owned_async(prepared).map_err(|err| {
            AsyncCommandOutcome {
                reason: TerminationReason::SpawnFailed(err.kind()),
                stdout: Vec::new(),
                stderr: Vec::new(),
                partial: PartialOutputStatus {
                    stdout: PipeDrainState::Partial,
                    stderr: PipeDrainState::Partial,
                    cleanup: CleanupState::NotNeeded,
                },
                elapsed: started.elapsed(),
            }
        })?;
        Ok(Self {
            guard: OwnedChildGuard::new(child),
            policy,
            started,
            deadline_at,
        })
    }

    pub fn take_stdin(&mut self) -> Option<ChildStdin> {
        self.guard.take_stdin()
    }

    pub fn take_stdout(&mut self) -> Option<ChildStdout> {
        self.guard.take_stdout()
    }

    pub fn take_stderr(&mut self) -> Option<ChildStderr> {
        self.guard.take_stderr()
    }

    pub fn pid(&self) -> Option<u32> {
        self.guard.pid()
    }

    pub fn deadline_at(&self) -> tokio::time::Instant {
        self.deadline_at
    }

    pub fn policy(&self) -> &AsyncCommandPolicy {
        &self.policy
    }

    /// Resolve when the policy's cancellation token fires (or pend forever if
    /// no cancellation token is configured).
    pub async fn cancelled(&self) {
        wait_cancelled(self.policy.cancellation.as_ref()).await;
    }

    /// Forcefully terminate and reap the child process group within the
    /// configured cleanup budget.
    pub async fn teardown(&mut self) -> CleanupState {
        self.guard.teardown(self.policy.cleanup_budget).await
    }

    /// Terminate and reap the child process group, returning a structured
    /// [`AsyncCommandOutcome`] carrying the primary termination reason and any
    /// captured stderr bytes.
    pub async fn abort(
        mut self,
        reason: TerminationReason,
        stdout_state: PipeDrainState,
        stderr: Vec<u8>,
        stderr_state: PipeDrainState,
    ) -> AsyncCommandOutcome {
        let cleanup = self.guard.teardown(self.policy.cleanup_budget).await;
        AsyncCommandOutcome {
            reason,
            stdout: Vec::new(),
            stderr,
            partial: PartialOutputStatus {
                stdout: stdout_state,
                stderr: stderr_state,
                cleanup,
            },
            elapsed: self.started.elapsed(),
        }
    }

    /// Wait for the child to exit under the shared monotonic deadline and
    /// cancellation policy, tearing down the process group on timeout or
    /// cancellation.
    pub async fn finish_wait(
        mut self,
        stdout_state: PipeDrainState,
        stderr: Vec<u8>,
        stderr_state: PipeDrainState,
    ) -> AsyncCommandOutcome {
        let buffers = DrainBuffers {
            stdout: Vec::new(),
            stderr,
            stdout_state,
            stderr_state,
        };
        finish_child_wait(
            &mut self.guard,
            buffers,
            &self.policy,
            self.started,
            self.deadline_at,
        )
        .await
    }
}

/// Drain a `ChildStderr` pipe into `buf` up to `max_bytes`, returning the final
/// [`PipeDrainState`] or an abnormal [`TerminationReason`].
pub(crate) async fn drain_stderr_pipe(
    mut pipe: Option<ChildStderr>,
    buf: &mut Vec<u8>,
    max_bytes: usize,
    chunk_size: usize,
) -> Result<PipeDrainState, TerminationReason> {
    let Some(stderr) = pipe.as_mut() else {
        return Ok(PipeDrainState::Complete);
    };
    let mut chunk = vec![0u8; chunk_size.max(256)];
    loop {
        match stderr.read(&mut chunk).await {
            Ok(0) => return Ok(PipeDrainState::Complete),
            Ok(n) => {
                if !append_bounded(buf, &chunk[..n], max_bytes) {
                    return Err(TerminationReason::OutputLimitExceeded {
                        stream: OutputStream::Stderr,
                    });
                }
            }
            Err(err) => return Err(TerminationReason::IoFailed(err.kind())),
        }
    }
}
