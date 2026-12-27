//! Managed async subprocess transport for typed external tools (`soldr#5548`).
//!
//! All execution runs on the caller's existing Tokio runtime (safe on both
//! `current_thread` and multi-thread runtimes) with structured concurrency:
//!
//! - Zero background tasks spawned (zero leaked tasks on drop/cancel/shutdown).
//! - Zero locks held across `.await`.
//! - One monotonic deadline covering pre-spawn async resolution, concurrent
//!   stdout/stderr draining, and child exit wait.
//! - Bounded output caps and on-demand streaming backpressure.
//! - Drop-safe and cancellation-safe process-group / descendant cleanup within
//!   a bounded cleanup budget, preserving partial output and primary reason.

use std::ffi::OsString;
use std::io;
use std::path::Path;
use std::process::{Command, ExitStatus, Output, Stdio};
use std::sync::Arc;
use std::time::{Duration, Instant};

use kernal_api::rt::tokio;
use kernal_api::rt::tokio::io::AsyncReadExt as _;
use kernal_api::rt::tokio::process::{Child, ChildStderr, ChildStdout};
use kernal_api::rt::tokio::sync::watch;

use crate::core::{CommandEnvExt as _, EnvKey, SoldrError};

/// Default maximum buffered stdout bytes for non-streaming async commands.
pub const DEFAULT_MAX_STDOUT_BYTES: usize = 16 * 1024 * 1024;
/// Default maximum buffered stderr bytes for non-streaming async commands.
pub const DEFAULT_MAX_STDERR_BYTES: usize = 4 * 1024 * 1024;
/// Default chunk size used when draining pipes or yielding streaming chunks.
pub const DEFAULT_READ_CHUNK_BYTES: usize = 8 * 1024;
/// Default bounded teardown budget for process-group termination and reaping.
pub const DEFAULT_CLEANUP_BUDGET: Duration = Duration::from_secs(2);

/// Cooperative, cloneable cancellation handle backed by a Tokio watch channel.
///
/// Never holds a lock across `.await`, works on single-thread runtimes, and
/// wakes all awaiters immediately when [`CancellationToken::cancel`] is called.
#[derive(Clone, Debug)]
pub struct CancellationToken {
    tx: Arc<watch::Sender<bool>>,
}

impl Default for CancellationToken {
    fn default() -> Self {
        Self::new()
    }
}

impl CancellationToken {
    /// Create a fresh uncancelled token.
    #[must_use]
    pub fn new() -> Self {
        let (tx, _rx) = watch::channel(false);
        Self { tx: Arc::new(tx) }
    }

    /// Signal cancellation to all current and future awaiters.
    pub fn cancel(&self) {
        let _ = self.tx.send_replace(true);
    }

    /// True once [`CancellationToken::cancel`] has been called.
    #[must_use]
    pub fn is_cancelled(&self) -> bool {
        *self.tx.borrow()
    }

    /// Resolve immediately if already cancelled, or wait until cancelled.
    pub async fn cancelled(&self) {
        let mut rx = self.tx.subscribe();
        if *rx.borrow_and_update() {
            return;
        }
        while rx.changed().await.is_ok() {
            if *rx.borrow_and_update() {
                return;
            }
        }
    }
}

/// Which standard output stream produced a chunk or hit its byte limit.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum OutputStream {
    Stdout,
    Stderr,
}

impl std::fmt::Display for OutputStream {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Stdout => f.write_str("stdout"),
            Self::Stderr => f.write_str("stderr"),
        }
    }
}

/// Bounded output capture and streaming chunk settings.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct OutputLimits {
    pub max_stdout_bytes: usize,
    pub max_stderr_bytes: usize,
    pub read_chunk_bytes: usize,
}

impl Default for OutputLimits {
    fn default() -> Self {
        Self {
            max_stdout_bytes: DEFAULT_MAX_STDOUT_BYTES,
            max_stderr_bytes: DEFAULT_MAX_STDERR_BYTES,
            read_chunk_bytes: DEFAULT_READ_CHUNK_BYTES,
        }
    }
}

impl OutputLimits {
    fn effective_chunk_size(self) -> usize {
        self.read_chunk_bytes.max(256)
    }
}

/// Explicit typed execution policy for one async command invocation.
#[derive(Debug, Clone)]
pub struct AsyncCommandPolicy {
    pub deadline: Duration,
    pub cleanup_budget: Duration,
    pub output_limits: OutputLimits,
    pub cancellation: Option<CancellationToken>,
    pub env_overrides: Vec<(EnvKey, Option<OsString>)>,
}

impl AsyncCommandPolicy {
    /// Construct a policy with one monotonic operation deadline and default
    /// bounded output limits and cleanup budget.
    #[must_use]
    pub fn new(deadline: Duration) -> Self {
        Self {
            deadline,
            cleanup_budget: DEFAULT_CLEANUP_BUDGET,
            output_limits: OutputLimits::default(),
            cancellation: None,
            env_overrides: Vec::new(),
        }
    }

    #[must_use]
    pub fn with_cleanup_budget(mut self, cleanup_budget: Duration) -> Self {
        self.cleanup_budget = cleanup_budget;
        self
    }

    #[must_use]
    pub fn with_output_limits(mut self, output_limits: OutputLimits) -> Self {
        self.output_limits = output_limits;
        self
    }

    #[must_use]
    pub fn with_cancellation(mut self, token: CancellationToken) -> Self {
        self.cancellation = Some(token);
        self
    }

    #[must_use]
    pub fn with_env_override(mut self, key: EnvKey, value: impl Into<OsString>) -> Self {
        self.env_overrides.push((key, Some(value.into())));
        self
    }

    #[must_use]
    pub fn with_env_remove(mut self, key: EnvKey) -> Self {
        self.env_overrides.push((key, None));
        self
    }

    fn is_cancelled(&self) -> bool {
        self.cancellation
            .as_ref()
            .is_some_and(CancellationToken::is_cancelled)
    }
}

/// Primary terminal outcome of one managed async command execution.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TerminationReason {
    Completed(ExitStatus),
    TimedOut,
    Cancelled,
    OutputLimitExceeded { stream: OutputStream },
    SpawnFailed(io::ErrorKind),
    IoFailed(io::ErrorKind),
}

/// Drain completion state for a single captured output pipe.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PipeDrainState {
    /// Pipe reached EOF cleanly within the configured byte cap.
    Complete,
    /// Pipe was still open when teardown began; partial bytes were preserved.
    Partial,
    /// Pipe exceeded the configured byte cap and triggered bounded teardown.
    Truncated,
}

/// Process-tree cleanup status recorded on abnormal termination.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CleanupState {
    /// Child completed and drained cleanly; no forced teardown was needed.
    NotNeeded,
    /// Owned process group / verified descendant tree terminated and reaped.
    TreeVerified,
    /// Tree termination could not be fully verified or fallback kill was used.
    ProcessFallback,
}

/// Explicit partial-output and cleanup metadata preserved on every outcome.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct PartialOutputStatus {
    pub stdout: PipeDrainState,
    pub stderr: PipeDrainState,
    pub cleanup: CleanupState,
}

/// Complete typed result of running one managed async command.
#[derive(Debug)]
pub struct AsyncCommandOutcome {
    pub reason: TerminationReason,
    pub stdout: Vec<u8>,
    pub stderr: Vec<u8>,
    pub partial: PartialOutputStatus,
    pub elapsed: Duration,
}

impl AsyncCommandOutcome {
    /// Return the process exit status when the command completed normally.
    #[must_use]
    pub const fn exit_status(&self) -> Option<ExitStatus> {
        match self.reason {
            TerminationReason::Completed(status) => Some(status),
            TerminationReason::TimedOut
            | TerminationReason::Cancelled
            | TerminationReason::OutputLimitExceeded { .. }
            | TerminationReason::SpawnFailed(_)
            | TerminationReason::IoFailed(_) => None,
        }
    }

    /// Convert a completed outcome into `std::process::Output`, mapping every
    /// non-completed terminal reason into a distinct [`SoldrError`].
    pub fn into_output(self, context: &str, program: &str) -> Result<Output, SoldrError> {
        match self.reason {
            TerminationReason::Completed(status) => Ok(Output {
                status,
                stdout: self.stdout,
                stderr: self.stderr,
            }),
            TerminationReason::TimedOut => Err(SoldrError::CommandWait {
                context: format!(
                    "{context} (timed out after {:?}; stdout={:?}, stderr={:?}, cleanup={:?})",
                    self.elapsed, self.partial.stdout, self.partial.stderr, self.partial.cleanup
                ),
                source: io::Error::new(io::ErrorKind::TimedOut, "async command timed out"),
            }),
            TerminationReason::Cancelled => Err(SoldrError::CommandWait {
                context: format!(
                    "{context} (cancelled; stdout={:?}, stderr={:?}, cleanup={:?})",
                    self.partial.stdout, self.partial.stderr, self.partial.cleanup
                ),
                source: io::Error::new(io::ErrorKind::Interrupted, "async command cancelled"),
            }),
            TerminationReason::OutputLimitExceeded { stream } => Err(SoldrError::CommandWait {
                context: format!(
                    "{context} ({stream} exceeded output limit; cleanup={:?})",
                    self.partial.cleanup
                ),
                source: io::Error::other(format!("async command {stream} exceeded output limit")),
            }),
            TerminationReason::SpawnFailed(kind) => Err(SoldrError::CommandWait {
                context: format!("{context} (spawn `{program}` failed)"),
                source: io::Error::new(kind, format!("failed to spawn `{program}`")),
            }),
            TerminationReason::IoFailed(kind) => Err(SoldrError::CommandWait {
                context: format!("{context} (pipe I/O failed)"),
                source: io::Error::new(kind, "async command pipe I/O failed"),
            }),
        }
    }
}

/// Drop-safe owner for a spawned async child process and its process group.
struct OwnedChildGuard {
    child: Option<Child>,
    pid: Option<u32>,
}

impl OwnedChildGuard {
    fn new(child: Child) -> Self {
        let pid = child.id();
        Self {
            child: Some(child),
            pid,
        }
    }

    fn take_stdout(&mut self) -> Option<ChildStdout> {
        self.child.as_mut().and_then(|c| c.stdout.take())
    }

    fn take_stderr(&mut self) -> Option<ChildStderr> {
        self.child.as_mut().and_then(|c| c.stderr.take())
    }

    fn child_mut(&mut self) -> Option<&mut Child> {
        self.child.as_mut()
    }

    fn disarm(&mut self) {
        self.child = None;
        self.pid = None;
    }

    async fn teardown(&mut self, cleanup_budget: Duration) -> CleanupState {
        let Some(mut child) = self.child.take() else {
            self.pid = None;
            return CleanupState::NotNeeded;
        };
        let state = match crate::platform::process::terminate::terminate_child_tree_async(
            &mut child,
            cleanup_budget,
        )
        .await
        {
            Ok(crate::platform::process::terminate::TreeKill::TreeKilled) => {
                CleanupState::TreeVerified
            }
            Ok(crate::platform::process::terminate::TreeKill::ProcessKilled) | Err(_) => {
                CleanupState::ProcessFallback
            }
        };
        self.pid = None;
        state
    }
}

impl Drop for OwnedChildGuard {
    fn drop(&mut self) {
        if let Some(mut child) = self.child.take() {
            if let Some(pid) = self.pid.take() {
                crate::platform::process::terminate::kill_process_group_now(pid);
            }
            let _ = child.start_kill();
        }
    }
}

/// Resolve a filesystem path asynchronously within the operation's monotonic
/// deadline and cancellation policy, keeping blocking FS calls out of pure
/// `ToolManifest::render` implementations.
pub async fn canonicalize_under_policy(
    path: &Path,
    deadline_at: tokio::time::Instant,
    cancellation: Option<&CancellationToken>,
) -> Result<std::path::PathBuf, TerminationReason> {
    if cancellation.is_some_and(CancellationToken::is_cancelled) {
        return Err(TerminationReason::Cancelled);
    }
    let path_owned = path.to_path_buf();
    let resolve = tokio::fs::canonicalize(path_owned);
    tokio::pin!(resolve);
    let sleep = tokio::time::sleep_until(deadline_at);
    tokio::pin!(sleep);
    tokio::select! {
        biased;
        () = wait_cancelled(cancellation) => Err(TerminationReason::Cancelled),
        () = &mut sleep => Err(TerminationReason::TimedOut),
        res = &mut resolve => res.map_err(|err| TerminationReason::IoFailed(err.kind())),
    }
}

/// Resolve the Git `safe.directory` trust root asynchronously within the
/// operation's monotonic deadline and cancellation policy.
///
/// Canonicalizes `path` and walks up to the enclosing `.git` worktree root so
/// invocations from nested subdirectories trust the repository worktree root
/// that Git's ownership check compares against, falling back to the canonical
/// `path` when outside a repository (and never treating the filesystem root or
/// OS temp directory as a repository root per soldr#5484).
pub async fn resolve_git_trust_root_under_policy(
    path: &Path,
    deadline_at: tokio::time::Instant,
    cancellation: Option<&CancellationToken>,
) -> Result<std::path::PathBuf, TerminationReason> {
    let canonical = canonicalize_under_policy(path, deadline_at, cancellation).await?;
    let temp = std::env::temp_dir();
    let canon_temp = match canonicalize_under_policy(&temp, deadline_at, cancellation).await {
        Ok(resolved) => Some(resolved),
        Err(reason @ (TerminationReason::Cancelled | TerminationReason::TimedOut)) => {
            return Err(reason);
        }
        Err(_) => None,
    };

    let mut current = canonical.clone();
    loop {
        if current.parent().is_none()
            || current == temp
            || current == Path::new("/tmp")
            || canon_temp.as_deref() == Some(current.as_path())
        {
            break;
        }
        let dot_git = current.join(".git");
        let meta = {
            let probe = tokio::fs::metadata(&dot_git);
            tokio::pin!(probe);
            let sleep = tokio::time::sleep_until(deadline_at);
            tokio::pin!(sleep);
            tokio::select! {
                biased;
                () = wait_cancelled(cancellation) => return Err(TerminationReason::Cancelled),
                () = &mut sleep => return Err(TerminationReason::TimedOut),
                res = &mut probe => res,
            }
        };
        if let Ok(meta) = meta {
            if meta.is_dir() || meta.is_file() {
                return Ok(current);
            }
        }
        if !current.pop() {
            break;
        }
    }
    Ok(canonical)
}

async fn wait_cancelled(token: Option<&CancellationToken>) {
    match token {
        Some(tok) => tok.cancelled().await,
        None => std::future::pending::<()>().await,
    }
}

fn prepare_command(mut command: Command, policy: &AsyncCommandPolicy) -> Command {
    for (key, value) in &policy.env_overrides {
        match value {
            Some(v) => {
                command.env_key(*key, v);
            }
            None => {
                command.env_remove_key(*key);
            }
        }
    }
    command
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    command
}

fn pre_cancelled_outcome(started: Instant) -> AsyncCommandOutcome {
    AsyncCommandOutcome {
        reason: TerminationReason::Cancelled,
        stdout: Vec::new(),
        stderr: Vec::new(),
        partial: PartialOutputStatus {
            stdout: PipeDrainState::Partial,
            stderr: PipeDrainState::Partial,
            cleanup: CleanupState::NotNeeded,
        },
        elapsed: started.elapsed(),
    }
}

fn append_bounded(dest: &mut Vec<u8>, chunk: &[u8], limit: usize) -> bool {
    let available = limit.saturating_sub(dest.len());
    if chunk.len() > available {
        dest.extend_from_slice(&chunk[..available]);
        return false;
    }
    dest.extend_from_slice(chunk);
    true
}

struct DrainBuffers {
    stdout: Vec<u8>,
    stderr: Vec<u8>,
    stdout_state: PipeDrainState,
    stderr_state: PipeDrainState,
}

impl DrainBuffers {
    fn new() -> Self {
        Self {
            stdout: Vec::new(),
            stderr: Vec::new(),
            stdout_state: PipeDrainState::Partial,
            stderr_state: PipeDrainState::Partial,
        }
    }
}

/// Execute `command` asynchronously under `policy`, draining stdout and stderr
/// concurrently with bounded memory, single monotonic deadline, cooperative
/// cancellation, and drop-safe process-group cleanup.
pub async fn execute_command_async(
    command: Command,
    policy: &AsyncCommandPolicy,
) -> AsyncCommandOutcome {
    let started = Instant::now();
    let deadline_at = tokio::time::Instant::now() + policy.deadline;
    execute_command_until(command, policy, started, deadline_at).await
}

/// Variant of [`execute_command_async`] that accepts a pre-started monotonic
/// clock and deadline so pre-spawn async resolution shares the exact same
/// operation budget.
pub async fn execute_command_until(
    command: Command,
    policy: &AsyncCommandPolicy,
    started: Instant,
    deadline_at: tokio::time::Instant,
) -> AsyncCommandOutcome {
    if policy.is_cancelled() {
        return pre_cancelled_outcome(started);
    }
    if tokio::time::Instant::now() >= deadline_at {
        return AsyncCommandOutcome {
            reason: TerminationReason::TimedOut,
            stdout: Vec::new(),
            stderr: Vec::new(),
            partial: PartialOutputStatus {
                stdout: PipeDrainState::Partial,
                stderr: PipeDrainState::Partial,
                cleanup: CleanupState::NotNeeded,
            },
            elapsed: started.elapsed(),
        };
    }

    let prepared = prepare_command(command, policy);
    let child = match crate::platform::wait::spawn_owned_async(prepared) {
        Ok(child) => child,
        Err(err) => {
            return AsyncCommandOutcome {
                reason: TerminationReason::SpawnFailed(err.kind()),
                stdout: Vec::new(),
                stderr: Vec::new(),
                partial: PartialOutputStatus {
                    stdout: PipeDrainState::Partial,
                    stderr: PipeDrainState::Partial,
                    cleanup: CleanupState::NotNeeded,
                },
                elapsed: started.elapsed(),
            };
        }
    };

    let mut guard = OwnedChildGuard::new(child);
    let stdout_pipe = guard.take_stdout();
    let stderr_pipe = guard.take_stderr();
    let mut buffers = DrainBuffers::new();

    let abort_reason =
        drain_pipes_concurrently(stdout_pipe, stderr_pipe, &mut buffers, policy, deadline_at).await;

    if let Some(reason) = abort_reason {
        let cleanup = guard.teardown(policy.cleanup_budget).await;
        return AsyncCommandOutcome {
            reason,
            stdout: buffers.stdout,
            stderr: buffers.stderr,
            partial: PartialOutputStatus {
                stdout: buffers.stdout_state,
                stderr: buffers.stderr_state,
                cleanup,
            },
            elapsed: started.elapsed(),
        };
    }

    finish_child_wait(&mut guard, buffers, policy, started, deadline_at).await
}

async fn drain_pipes_concurrently(
    mut stdout_pipe: Option<ChildStdout>,
    mut stderr_pipe: Option<ChildStderr>,
    buffers: &mut DrainBuffers,
    policy: &AsyncCommandPolicy,
    deadline_at: tokio::time::Instant,
) -> Option<TerminationReason> {
    if stdout_pipe.is_none() {
        buffers.stdout_state = PipeDrainState::Complete;
    }
    if stderr_pipe.is_none() {
        buffers.stderr_state = PipeDrainState::Complete;
    }
    let chunk_size = policy.output_limits.effective_chunk_size();
    let mut out_chunk = vec![0u8; chunk_size];
    let mut err_chunk = vec![0u8; chunk_size];
    let sleep = tokio::time::sleep_until(deadline_at);
    tokio::pin!(sleep);
    let cancel = wait_cancelled(policy.cancellation.as_ref());
    tokio::pin!(cancel);

    while stdout_pipe.is_some() || stderr_pipe.is_some() {
        tokio::select! {
            biased;
            () = &mut cancel => return Some(TerminationReason::Cancelled),
            () = &mut sleep => return Some(TerminationReason::TimedOut),
            res = async {
                match stdout_pipe.as_mut() {
                    Some(pipe) => pipe.read(&mut out_chunk).await,
                    None => std::future::pending().await,
                }
            }, if stdout_pipe.is_some() => {
                match res {
                    Ok(0) => {
                        stdout_pipe = None;
                        buffers.stdout_state = PipeDrainState::Complete;
                    }
                    Ok(n) => {
                        if !append_bounded(
                            &mut buffers.stdout,
                            &out_chunk[..n],
                            policy.output_limits.max_stdout_bytes,
                        ) {
                            buffers.stdout_state = PipeDrainState::Truncated;
                            return Some(TerminationReason::OutputLimitExceeded {
                                stream: OutputStream::Stdout,
                            });
                        }
                    }
                    Err(err) => return Some(TerminationReason::IoFailed(err.kind())),
                }
            }
            res = async {
                match stderr_pipe.as_mut() {
                    Some(pipe) => pipe.read(&mut err_chunk).await,
                    None => std::future::pending().await,
                }
            }, if stderr_pipe.is_some() => {
                match res {
                    Ok(0) => {
                        stderr_pipe = None;
                        buffers.stderr_state = PipeDrainState::Complete;
                    }
                    Ok(n) => {
                        if !append_bounded(
                            &mut buffers.stderr,
                            &err_chunk[..n],
                            policy.output_limits.max_stderr_bytes,
                        ) {
                            buffers.stderr_state = PipeDrainState::Truncated;
                            return Some(TerminationReason::OutputLimitExceeded {
                                stream: OutputStream::Stderr,
                            });
                        }
                    }
                    Err(err) => return Some(TerminationReason::IoFailed(err.kind())),
                }
            }
        }
    }
    None
}

async fn finish_child_wait(
    guard: &mut OwnedChildGuard,
    buffers: DrainBuffers,
    policy: &AsyncCommandPolicy,
    started: Instant,
    deadline_at: tokio::time::Instant,
) -> AsyncCommandOutcome {
    let wait_res = {
        let Some(child) = guard.child_mut() else {
            return AsyncCommandOutcome {
                reason: TerminationReason::IoFailed(io::ErrorKind::Other),
                stdout: buffers.stdout,
                stderr: buffers.stderr,
                partial: PartialOutputStatus {
                    stdout: buffers.stdout_state,
                    stderr: buffers.stderr_state,
                    cleanup: CleanupState::NotNeeded,
                },
                elapsed: started.elapsed(),
            };
        };
        let sleep = tokio::time::sleep_until(deadline_at);
        tokio::pin!(sleep);
        let cancel = wait_cancelled(policy.cancellation.as_ref());
        tokio::pin!(cancel);
        tokio::select! {
            biased;
            () = &mut cancel => Err(TerminationReason::Cancelled),
            () = &mut sleep => Err(TerminationReason::TimedOut),
            status = child.wait() => match status {
                Ok(exit) => Ok(exit),
                Err(err) => Err(TerminationReason::IoFailed(err.kind())),
            },
        }
    };

    match wait_res {
        Ok(status) => {
            guard.disarm();
            AsyncCommandOutcome {
                reason: TerminationReason::Completed(status),
                stdout: buffers.stdout,
                stderr: buffers.stderr,
                partial: PartialOutputStatus {
                    stdout: buffers.stdout_state,
                    stderr: buffers.stderr_state,
                    cleanup: CleanupState::NotNeeded,
                },
                elapsed: started.elapsed(),
            }
        }
        Err(reason) => {
            let cleanup = guard.teardown(policy.cleanup_budget).await;
            AsyncCommandOutcome {
                reason,
                stdout: buffers.stdout,
                stderr: buffers.stderr,
                partial: PartialOutputStatus {
                    stdout: buffers.stdout_state,
                    stderr: buffers.stderr_state,
                    cleanup,
                },
                elapsed: started.elapsed(),
            }
        }
    }
}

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
        let prepared = prepare_command(command, &policy);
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

#[cfg(test)]
#[path = "async_transport_tests.rs"]
mod tests;
