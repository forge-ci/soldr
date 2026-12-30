//! Demand-driven streaming transport extracted from `async_transport.rs`
//! (`soldr#5548`, `soldr#5661`).

use std::process::{Command, Stdio};
use std::time::Instant;

use kernal_api::rt::tokio;
use kernal_api::rt::tokio::io::AsyncReadExt as _;
use kernal_api::rt::tokio::process::{ChildStderr, ChildStdout};

use super::{
    finish_child_wait, pre_cancelled_outcome, prepare_command, wait_cancelled, AsyncCommandOutcome,
    AsyncCommandPolicy, CleanupState, DrainBuffers, OutputStream, OwnedChildGuard,
    PartialOutputStatus, PipeDrainState, TerminationReason,
};

/// One bounded output chunk emitted by [`AsyncCommandStream`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct StreamChunk {
    pub stream: OutputStream,
    pub bytes: Vec<u8>,
}

/// Demand-driven, drop-safe async output stream with bounded backpressure and
/// an awaitable final [`AsyncCommandOutcome`].
///
/// Chunks are read directly from the OS pipes only when the consumer polls
/// [`AsyncCommandStream::next_chunk`], so a slow consumer exerts natural
/// backpressure without spawning background tasks or growing unbounded queues.
/// Dropping the stream early immediately terminates the owned process group.
pub struct AsyncCommandStream {
    guard: OwnedChildGuard,
    stdout_pipe: Option<ChildStdout>,
    stderr_pipe: Option<ChildStderr>,
    stdout_bytes: usize,
    stderr_bytes: usize,
    stdout_state: PipeDrainState,
    stderr_state: PipeDrainState,
    policy: AsyncCommandPolicy,
    started: Instant,
    deadline_at: tokio::time::Instant,
    terminal: Option<AsyncCommandOutcome>,
}

impl AsyncCommandStream {
    /// Spawn `command` for streaming consumption under `policy`.
    ///
    /// Returns `Err(AsyncCommandOutcome)` when cancelled before launch or when
    /// spawning fails, preserving the exact terminal classification.
    pub fn spawn(
        command: Command,
        policy: AsyncCommandPolicy,
    ) -> Result<Self, AsyncCommandOutcome> {
        let started = Instant::now();
        let deadline_at = tokio::time::Instant::now() + policy.deadline;
        if policy.is_cancelled() {
            return Err(pre_cancelled_outcome(started));
        }
        let prepared = prepare_command(command, Stdio::null(), &policy);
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
        let mut guard = OwnedChildGuard::new(child);
        let stdout_pipe = guard.take_stdout();
        let stderr_pipe = guard.take_stderr();
        let stdout_state = if stdout_pipe.is_some() {
            PipeDrainState::Partial
        } else {
            PipeDrainState::Complete
        };
        let stderr_state = if stderr_pipe.is_some() {
            PipeDrainState::Partial
        } else {
            PipeDrainState::Complete
        };
        Ok(Self {
            guard,
            stdout_pipe,
            stderr_pipe,
            stdout_bytes: 0,
            stderr_bytes: 0,
            stdout_state,
            stderr_state,
            policy,
            started,
            deadline_at,
            terminal: None,
        })
    }

    /// Return the OS process ID of the running child, if still alive.
    #[must_use]
    pub fn pid(&self) -> Option<u32> {
        self.guard.pid()
    }

    /// Pull the next bounded stdout or stderr chunk, or `None` once both pipes
    /// reach EOF or a termination condition (deadline, cancellation, byte cap)
    /// stops the stream.
    pub async fn next_chunk(&mut self) -> Option<StreamChunk> {
        if self.terminal.is_some() {
            return None;
        }
        let chunk_size = self.policy.output_limits.effective_chunk_size();
        let mut out_buf = vec![0u8; chunk_size];
        let mut err_buf = vec![0u8; chunk_size];
        loop {
            if self.stdout_pipe.is_none() && self.stderr_pipe.is_none() {
                return None;
            }
            let event = {
                let sleep = tokio::time::sleep_until(self.deadline_at);
                tokio::pin!(sleep);
                let cancel = wait_cancelled(self.policy.cancellation.as_ref());
                tokio::pin!(cancel);

                tokio::select! {
                    biased;
                    () = &mut cancel => Err(TerminationReason::Cancelled),
                    () = &mut sleep => Err(TerminationReason::TimedOut),
                    res = async {
                        match self.stdout_pipe.as_mut() {
                            Some(pipe) => pipe.read(&mut out_buf).await,
                            None => std::future::pending().await,
                        }
                    }, if self.stdout_pipe.is_some() => Ok((OutputStream::Stdout, res)),
                    res = async {
                        match self.stderr_pipe.as_mut() {
                            Some(pipe) => pipe.read(&mut err_buf).await,
                            None => std::future::pending().await,
                        }
                    }, if self.stderr_pipe.is_some() => Ok((OutputStream::Stderr, res)),
                }
            };

            match event {
                Err(reason) => {
                    self.abort_with(reason).await;
                    return None;
                }
                Ok((OutputStream::Stdout, Ok(0))) => {
                    self.stdout_pipe = None;
                    self.stdout_state = PipeDrainState::Complete;
                }
                Ok((OutputStream::Stderr, Ok(0))) => {
                    self.stderr_pipe = None;
                    self.stderr_state = PipeDrainState::Complete;
                }
                Ok((OutputStream::Stdout, Ok(n))) => {
                    let available = self
                        .policy
                        .output_limits
                        .max_stdout_bytes
                        .saturating_sub(self.stdout_bytes);
                    if n > available {
                        self.stdout_state = PipeDrainState::Truncated;
                        self.abort_with(TerminationReason::OutputLimitExceeded {
                            stream: OutputStream::Stdout,
                        })
                        .await;
                        return None;
                    }
                    self.stdout_bytes += n;
                    return Some(StreamChunk {
                        stream: OutputStream::Stdout,
                        bytes: out_buf[..n].to_vec(),
                    });
                }
                Ok((OutputStream::Stderr, Ok(n))) => {
                    let available = self
                        .policy
                        .output_limits
                        .max_stderr_bytes
                        .saturating_sub(self.stderr_bytes);
                    if n > available {
                        self.stderr_state = PipeDrainState::Truncated;
                        self.abort_with(TerminationReason::OutputLimitExceeded {
                            stream: OutputStream::Stderr,
                        })
                        .await;
                        return None;
                    }
                    self.stderr_bytes += n;
                    return Some(StreamChunk {
                        stream: OutputStream::Stderr,
                        bytes: err_buf[..n].to_vec(),
                    });
                }
                Ok((_, Err(err))) => {
                    self.abort_with(TerminationReason::IoFailed(err.kind()))
                        .await;
                    return None;
                }
            }
        }
    }

    async fn abort_with(&mut self, reason: TerminationReason) {
        let cleanup = self.guard.teardown(self.policy.cleanup_budget).await;
        self.stdout_pipe = None;
        self.stderr_pipe = None;
        self.terminal = Some(AsyncCommandOutcome {
            reason,
            stdout: Vec::new(),
            stderr: Vec::new(),
            partial: PartialOutputStatus {
                stdout: self.stdout_state,
                stderr: self.stderr_state,
                cleanup,
            },
            elapsed: self.started.elapsed(),
        });
    }

    /// Finish draining any remaining output (discarding unread bytes) and wait
    /// for the child process to exit under the shared monotonic deadline.
    pub async fn finish(mut self) -> AsyncCommandOutcome {
        while self.next_chunk().await.is_some() {}
        if let Some(outcome) = self.terminal.take() {
            return outcome;
        }
        let buffers = DrainBuffers {
            stdout: Vec::new(),
            stderr: Vec::new(),
            stdout_state: self.stdout_state,
            stderr_state: self.stderr_state,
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
