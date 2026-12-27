//! Bounded sync & async execution transport for [`super::InvocationPlan`].
//!
//! Spawns through `wait::spawn_owned` (process-group isolation + parent death),
//! never introducing raw `Command::spawn` calls outside the allowlisted boundary. Dropping an in-flight async future sets a shared
//! cancellation flag so the blocking supervisor immediately terminates ONLY
//! the child's own process group and reaps it before returning.

use std::io::{self, Read};
use std::process::{Child, ExitStatus, Stdio};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};

use super::{CommandError, CommandOutput, InvocationPlan, StreamPolicy};
use crate::platform::{process, wait};

/// Execution backend for [`InvocationPlan`].
///
/// Production callers use [`SystemRunner`]; unit tests inject a stub runner to
/// assert exact argv, quoting, env policy, privilege class, and error mapping
/// without spawning external tools or mutating the host.
pub trait CommandRunner: Send + Sync {
    /// Execute a rendered invocation plan synchronously on a worker thread.
    fn execute(&self, plan: &InvocationPlan) -> Result<CommandOutput, CommandError>;

    /// Execute a rendered invocation plan with cooperative cancellation support.
    fn execute_cancellable(
        &self,
        plan: &InvocationPlan,
        cancelled: &AtomicBool,
    ) -> Result<CommandOutput, CommandError> {
        if cancelled.load(Ordering::Acquire) {
            return Err(CommandError::Cancelled {
                context: plan.context(),
            });
        }
        self.execute(plan)
    }
}

/// Real OS process runner backed by `soldr-platform`'s owned spawn, timeout,
/// and process-tree cleanup primitives.
#[derive(Debug, Default, Clone, Copy)]
pub struct SystemRunner;

impl SystemRunner {
    /// Construct the default OS runner.
    #[must_use]
    pub const fn new() -> Self {
        Self
    }
}

impl CommandRunner for SystemRunner {
    fn execute(&self, plan: &InvocationPlan) -> Result<CommandOutput, CommandError> {
        let never_cancelled = AtomicBool::new(false);
        run_system_plan(plan, &never_cancelled)
    }

    fn execute_cancellable(
        &self,
        plan: &InvocationPlan,
        cancelled: &AtomicBool,
    ) -> Result<CommandOutput, CommandError> {
        run_system_plan(plan, cancelled)
    }
}

/// Drop guard that flips `cancelled` when an async future is dropped before
/// completion, triggering immediate process-group cleanup on the supervisor
/// thread.
struct CancelOnDrop {
    cancelled: Arc<AtomicBool>,
    completed: bool,
}

impl CancelOnDrop {
    fn new() -> (Self, Arc<AtomicBool>) {
        let cancelled = Arc::new(AtomicBool::new(false));
        (
            Self {
                cancelled: Arc::clone(&cancelled),
                completed: false,
            },
            cancelled,
        )
    }

    fn disarm(&mut self) {
        self.completed = true;
    }
}

impl Drop for CancelOnDrop {
    fn drop(&mut self) {
        if !self.completed {
            self.cancelled.store(true, Ordering::Release);
        }
    }
}

/// Run `plan` on Tokio's blocking pool with drop-triggered cancellation.
pub(crate) async fn execute_async<R: CommandRunner + 'static>(
    runner: Arc<R>,
    plan: InvocationPlan,
) -> Result<CommandOutput, CommandError> {
    let context = plan.context();
    let (mut guard, cancelled) = CancelOnDrop::new();
    let result = kernal_api::rt::tokio::task::spawn_blocking(move || {
        runner.execute_cancellable(&plan, &cancelled)
    })
    .await
    .map_err(|err| CommandError::Io {
        context,
        detail: format!("blocking command worker failed: {err}"),
    })?;
    guard.disarm();
    result
}

fn run_system_plan(
    plan: &InvocationPlan,
    cancelled: &AtomicBool,
) -> Result<CommandOutput, CommandError> {
    if cancelled.load(Ordering::Acquire) {
        return Err(CommandError::Cancelled {
            context: plan.context(),
        });
    }
    let mut command = plan.to_command();
    match plan.stream_policy() {
        StreamPolicy::Capture => run_captured(&mut command, plan, cancelled),
        StreamPolicy::Inherit => run_inherited(&mut command, plan, cancelled),
    }
}

fn run_captured(
    command: &mut std::process::Command,
    plan: &InvocationPlan,
    cancelled: &AtomicBool,
) -> Result<CommandOutput, CommandError> {
    command
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped());
    let mut child = wait::spawn_owned(command).map_err(|err| map_spawn_io_error(plan, &err))?;
    let started = Instant::now();
    let stdout_reader = spawn_pipe_reader(child.stdout.take());
    let stderr_reader = spawn_pipe_reader(child.stderr.take());

    let outcome = supervise_captured_child(&mut child, started, plan, cancelled);
    let status = match outcome {
        Ok(status) => status,
        Err(error) => {
            terminate_and_reap(&mut child);
            drain_reader_best_effort(stdout_reader);
            drain_reader_best_effort(stderr_reader);
            return Err(error);
        }
    };

    let drain_budget = plan
        .deadline()
        .saturating_sub(started.elapsed())
        .max(Duration::from_millis(50));
    let stdout = match wait::join_for(stdout_reader, drain_budget) {
        Ok(bytes) => bytes,
        Err(_) => {
            terminate_and_reap(&mut child);
            drain_reader_best_effort(stderr_reader);
            return Err(CommandError::TimedOut {
                context: plan.context(),
                deadline: plan.deadline(),
            });
        }
    };
    let remaining = plan
        .deadline()
        .saturating_sub(started.elapsed())
        .max(Duration::from_millis(50));
    let stderr = match wait::join_for(stderr_reader, remaining) {
        Ok(bytes) => bytes,
        Err(_) => {
            terminate_and_reap(&mut child);
            return Err(CommandError::TimedOut {
                context: plan.context(),
                deadline: plan.deadline(),
            });
        }
    };

    Ok(CommandOutput {
        exit_code: status.code(),
        stdout,
        stderr,
    })
}

fn run_inherited(
    command: &mut std::process::Command,
    plan: &InvocationPlan,
    cancelled: &AtomicBool,
) -> Result<CommandOutput, CommandError> {
    if cancelled.load(Ordering::Acquire) {
        return Err(CommandError::Cancelled {
            context: plan.context(),
        });
    }
    let mut child = wait::spawn_owned(command).map_err(|err| map_spawn_io_error(plan, &err))?;
    let started = Instant::now();
    let status = match supervise_captured_child(&mut child, started, plan, cancelled) {
        Ok(status) => status,
        Err(error) => {
            terminate_and_reap(&mut child);
            return Err(error);
        }
    };
    Ok(CommandOutput {
        exit_code: status.code(),
        stdout: Vec::new(),
        stderr: Vec::new(),
    })
}

fn supervise_captured_child(
    child: &mut Child,
    started: Instant,
    plan: &InvocationPlan,
    cancelled: &AtomicBool,
) -> Result<ExitStatus, CommandError> {
    const POLL_SLICE: Duration = Duration::from_millis(20);
    loop {
        if cancelled.load(Ordering::Acquire) {
            return Err(CommandError::Cancelled {
                context: plan.context(),
            });
        }
        let remaining = plan.deadline().saturating_sub(started.elapsed());
        if remaining.is_zero() {
            return Err(CommandError::TimedOut {
                context: plan.context(),
                deadline: plan.deadline(),
            });
        }
        match wait::try_wait_for(child, remaining.min(POLL_SLICE)) {
            Ok(Some(status)) => return Ok(status),
            Ok(None) => {}
            Err(err) => {
                return Err(CommandError::Io {
                    context: plan.context(),
                    detail: err.to_string(),
                });
            }
        }
    }
}

fn spawn_pipe_reader<R: Read + Send + 'static>(
    pipe: Option<R>,
) -> std::thread::JoinHandle<Vec<u8>> {
    std::thread::spawn(move || {
        let mut buf = Vec::new();
        if let Some(mut pipe) = pipe {
            let _ = pipe.read_to_end(&mut buf);
        }
        buf
    })
}

fn drain_reader_best_effort(reader: std::thread::JoinHandle<Vec<u8>>) {
    match wait::join_for(reader, Duration::from_secs(5)) {
        Ok(_) | Err(_) => {}
    }
}

fn terminate_and_reap(child: &mut Child) {
    let _ = process::terminate::terminate_tree(child);
    match wait::try_wait_for(child, Duration::from_secs(5)) {
        Ok(_) | Err(_) => {}
    }
}

fn map_spawn_io_error(plan: &InvocationPlan, err: &io::Error) -> CommandError {
    if err.kind() == io::ErrorKind::NotFound {
        return CommandError::AbsentTool {
            context: plan.context(),
            program: plan.program().to_string_lossy().into_owned(),
        };
    }
    if err.kind() == io::ErrorKind::TimedOut {
        return CommandError::TimedOut {
            context: plan.context(),
            deadline: plan.deadline(),
        };
    }
    CommandError::Io {
        context: plan.context(),
        detail: err.to_string(),
    }
}
