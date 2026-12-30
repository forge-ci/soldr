//! Progress-based async watchdog over [`AsyncCommandStream`] (`soldr#5729`).
//!
//! Preserves every invariant of `installer_watchdog.rs` (stall timeout with
//! process-tree CPU progress checks, held rustup-home-lock heartbeats
//! `soldr#4834`, output-silence heartbeats `soldr#2359`, porcelain stdout
//! routing `soldr#2892`, 16 KiB stderr tail capture `soldr#4841`, and bounded
//! safety timeout) with zero pipe-reader OS threads and drop-safe process-group
//! cleanup via [`AsyncCommandStream`].

use std::io::Write as _;
use std::process::{ExitStatus, Output};
use std::time::{Duration, Instant};

use kernal_api::rt::tokio;

use super::{AsyncCommandStream, OutputStream};
use crate::core::installer_watchdog::{
    child_stdout_route, heartbeat_due, heartbeat_line, ChildStdoutRoute, InstallerWatchdogConfig,
};
use crate::core::rustup_home_lock::beat_held_rustup_home_locks;
use crate::core::SoldrError;

const STDERR_TAIL_BYTES: usize = 16 * 1024;

/// How [`drive_stream_with_watchdog`] handles child stdout and stderr.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum StreamWatchdogMode {
    /// Forward chunks live to this process's terminal streams (honoring
    /// `suppress_child_output` / `stdout_is_payload` / `discard_stdout`),
    /// optionally retaining the last 16 KiB of stderr for transient-retry
    /// classification.
    Forward {
        capture_stderr_tail: bool,
        discard_stdout: bool,
    },
    /// Buffer stdout and stderr in memory for machine-readable callers while
    /// still enforcing the progress watchdog and heartbeats.
    Capture,
}

/// Configuration for one watchdog-supervised async streaming command.
#[derive(Clone, Debug)]
pub struct StreamWatchdogConfig {
    pub context: String,
    pub phase: String,
    pub watchdog: InstallerWatchdogConfig,
    pub mode: StreamWatchdogMode,
}

impl StreamWatchdogConfig {
    pub fn forward(
        context: impl Into<String>,
        phase: impl Into<String>,
        watchdog: InstallerWatchdogConfig,
    ) -> Self {
        Self {
            context: context.into(),
            phase: phase.into(),
            watchdog,
            mode: StreamWatchdogMode::Forward {
                capture_stderr_tail: false,
                discard_stdout: false,
            },
        }
    }

    pub fn forward_with_stderr_tail(
        context: impl Into<String>,
        phase: impl Into<String>,
        watchdog: InstallerWatchdogConfig,
    ) -> Self {
        Self {
            context: context.into(),
            phase: phase.into(),
            watchdog,
            mode: StreamWatchdogMode::Forward {
                capture_stderr_tail: true,
                discard_stdout: false,
            },
        }
    }

    pub fn forward_discard_stdout(
        context: impl Into<String>,
        phase: impl Into<String>,
        watchdog: InstallerWatchdogConfig,
    ) -> Self {
        Self {
            context: context.into(),
            phase: phase.into(),
            watchdog,
            mode: StreamWatchdogMode::Forward {
                capture_stderr_tail: false,
                discard_stdout: true,
            },
        }
    }

    pub fn capture(
        context: impl Into<String>,
        phase: impl Into<String>,
        watchdog: InstallerWatchdogConfig,
    ) -> Self {
        Self {
            context: context.into(),
            phase: phase.into(),
            watchdog,
            mode: StreamWatchdogMode::Capture,
        }
    }

    #[must_use]
    pub const fn is_forwarding(&self) -> bool {
        matches!(self.mode, StreamWatchdogMode::Forward { .. })
    }
}

/// Result of one watchdog-supervised async streaming command.
#[derive(Debug)]
pub struct WatchdogOutcome {
    pub status: ExitStatus,
    pub stdout: Vec<u8>,
    pub stderr: Vec<u8>,
    pub stderr_tail: String,
}

impl WatchdogOutcome {
    #[must_use]
    pub fn into_output(self) -> Output {
        Output {
            status: self.status,
            stdout: self.stdout,
            stderr: self.stderr,
        }
    }
}

fn append_stderr_tail(tail: &mut Vec<u8>, bytes: &[u8]) {
    tail.extend_from_slice(bytes);
    let excess = tail.len().saturating_sub(STDERR_TAIL_BYTES);
    if excess > 0 {
        tail.drain(..excess);
    }
}

fn handle_stream_chunk(
    chunk: super::StreamChunk,
    mode: StreamWatchdogMode,
    captured_stdout: &mut Vec<u8>,
    captured_stderr: &mut Vec<u8>,
    stderr_tail: &mut Vec<u8>,
) {
    match mode {
        StreamWatchdogMode::Forward {
            capture_stderr_tail,
            discard_stdout,
        } => match chunk.stream {
            OutputStream::Stdout => {
                if !discard_stdout {
                    let route = child_stdout_route(
                        crate::core::quiet::diagnostics_suppressed(),
                        crate::core::quiet::stdout_carries_payload(),
                    );
                    match route {
                        ChildStdoutRoute::Discard => {}
                        ChildStdoutRoute::Stderr => {
                            let mut err = std::io::stderr();
                            let _ = err.write_all(&chunk.bytes);
                            let _ = err.flush();
                        }
                        ChildStdoutRoute::Stdout => {
                            let mut out = std::io::stdout();
                            let _ = out.write_all(&chunk.bytes);
                            let _ = out.flush();
                        }
                    }
                }
            }
            OutputStream::Stderr => {
                if !crate::core::quiet::diagnostics_suppressed() {
                    let mut err = std::io::stderr();
                    let _ = err.write_all(&chunk.bytes);
                    let _ = err.flush();
                }
                if capture_stderr_tail {
                    append_stderr_tail(stderr_tail, &chunk.bytes);
                }
            }
        },
        StreamWatchdogMode::Capture => match chunk.stream {
            OutputStream::Stdout => captured_stdout.extend_from_slice(&chunk.bytes),
            OutputStream::Stderr => captured_stderr.extend_from_slice(&chunk.bytes),
        },
    }
}

fn check_watchdog_tick(
    pid: Option<u32>,
    config: &StreamWatchdogConfig,
    started: Instant,
    last_progress: &mut Instant,
    last_output: Instant,
    last_heartbeat: &mut Instant,
    prev_cpu_ticks: &mut Option<u64>,
) -> Result<(), SoldrError> {
    let now = Instant::now();
    let cpu_progress = pid
        .and_then(crate::platform::process::cpu_ticks::process_tree_cpu_ticks)
        .is_some_and(|ticks| {
            prev_cpu_ticks
                .replace(ticks)
                .is_some_and(|prev| ticks > prev)
        });
    if cpu_progress {
        *last_progress = now;
        beat_held_rustup_home_locks();
    }
    if let Some(interval) = config.watchdog.heartbeat_interval {
        let since_output = now.duration_since(last_output);
        let since_emit = now.duration_since(*last_heartbeat);
        if heartbeat_due(since_output, since_emit, interval) {
            if !crate::core::quiet::diagnostics_suppressed() {
                eprintln!(
                    "{}",
                    heartbeat_line(&config.context, now.duration_since(started), since_output)
                );
            }
            *last_heartbeat = now;
        }
    }
    if now.duration_since(*last_progress) >= config.watchdog.stall_timeout {
        return Err(SoldrError::CommandTimedOut {
            message: format!(
                "{} stalled during {} with no output or CPU activity for {}s",
                config.context,
                config.phase,
                config.watchdog.stall_timeout.as_secs()
            ),
        });
    }
    if now.duration_since(started) >= config.watchdog.safety_timeout {
        return Err(SoldrError::CommandTimedOut {
            message: format!(
                "{} exceeded the {}s {} safety timeout ({})",
                config.context,
                config.watchdog.safety_timeout.as_secs(),
                config.phase,
                config.watchdog.safety_timeout_env_var(),
            ),
        });
    }
    Ok(())
}

/// Drive `stream` to completion under progress-based stall supervision,
/// periodic heartbeats, and the safety timeout carried by `stream`'s policy.
pub async fn drive_stream_with_watchdog(
    mut stream: AsyncCommandStream,
    config: &StreamWatchdogConfig,
) -> Result<WatchdogOutcome, SoldrError> {
    let started = Instant::now();
    let mut last_progress = started;
    let mut last_output = started;
    let mut last_heartbeat = started;
    let mut prev_cpu_ticks = stream
        .pid()
        .and_then(crate::platform::process::cpu_ticks::process_tree_cpu_ticks);

    let mut captured_stdout = Vec::new();
    let mut captured_stderr = Vec::new();
    let mut stderr_tail = Vec::new();
    let tick_interval = config
        .watchdog
        .poll_interval()
        .max(Duration::from_millis(25));

    loop {
        let sleep = tokio::time::sleep(tick_interval);
        tokio::pin!(sleep);

        tokio::select! {
            biased;
            chunk = stream.next_chunk() => {
                let Some(chunk) = chunk else {
                    break;
                };
                let now = Instant::now();
                last_progress = now;
                last_output = now;
                beat_held_rustup_home_locks();
                handle_stream_chunk(
                    chunk,
                    config.mode,
                    &mut captured_stdout,
                    &mut captured_stderr,
                    &mut stderr_tail,
                );
            }
            () = &mut sleep => {
                if let Err(err) = check_watchdog_tick(
                    stream.pid(),
                    config,
                    started,
                    &mut last_progress,
                    last_output,
                    &mut last_heartbeat,
                    &mut prev_cpu_ticks,
                ) {
                    drop(stream);
                    return Err(err);
                }
            }
        }
    }

    // EOF only means both pipes were closed. Keep the child under the
    // same stall and heartbeat policy until its exit is observed.
    let pid = stream.pid();
    let finish = stream.finish();
    tokio::pin!(finish);
    let outcome = loop {
        tokio::select! {
            biased;
            outcome = &mut finish => break outcome,
            () = tokio::time::sleep(tick_interval) => {
                check_watchdog_tick(
                    pid,
                    config,
                    started,
                    &mut last_progress,
                    last_output,
                    &mut last_heartbeat,
                    &mut prev_cpu_ticks,
                )?;
            }
        }
    };
    let output = outcome.into_output(&config.context, &config.phase)?;
    Ok(WatchdogOutcome {
        status: output.status,
        stdout: captured_stdout,
        stderr: captured_stderr,
        stderr_tail: String::from_utf8_lossy(&stderr_tail).into_owned(),
    })
}
