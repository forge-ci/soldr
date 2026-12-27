//! Typed child stdout/stderr stream pumping and drain diagnostics (soldr#5449).
//!
//! Each child output pipe is pumped on its own thread and returns a typed
//! [`StreamOutcome`] distinguishing clean EOF, read error, forwarding
//! (write/flush) error, and incomplete drain. Interrupted reads (`EINTR`) are
//! retried; sink errors stop further writes to the broken sink while continuing
//! to drain the child's pipe into [`OutputTail`] so the child never deadlocks
//! and memory-signature matching still sees surviving output.

use crate::tail::OutputTail;
use soldr_platform::sync::Mutex;
use std::io::{self, Read, Write};
use std::sync::mpsc::{self, RecvTimeoutError};
use std::sync::Arc;
use std::time::Instant;

const PUMP_BUFFER_BYTES: usize = 64 * 1024;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum StreamKind {
    Stdout,
    Stderr,
}

impl StreamKind {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Stdout => "stdout",
            Self::Stderr => "stderr",
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ForwardOp {
    Write,
    Flush,
}

impl ForwardOp {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Write => "write",
            Self::Flush => "flush",
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum StreamOutcome {
    /// Pipe reached EOF cleanly and every read byte was written and flushed.
    CleanEof { bytes_read: u64 },
    /// Reading from the child's pipe failed with a non-`Interrupted` I/O error.
    ReadError {
        bytes_read: u64,
        kind: io::ErrorKind,
        message: String,
    },
    /// Forwarding bytes to the wrapper's stdout/stderr failed on write or flush.
    ForwardError {
        bytes_read: u64,
        bytes_forwarded: u64,
        bytes_unforwarded: u64,
        op: ForwardOp,
        kind: io::ErrorKind,
        message: String,
        read_error: Option<(io::ErrorKind, String)>,
    },
    /// Pump thread did not finish before the drain deadline (e.g. stuck pipe).
    IncompleteDrain,
}

impl StreamOutcome {
    pub fn is_clean(&self) -> bool {
        matches!(self, Self::CleanEof { .. })
    }

    pub fn is_incomplete(&self) -> bool {
        matches!(self, Self::IncompleteDrain)
    }

    pub fn describe(&self) -> String {
        match self {
            Self::CleanEof { bytes_read } => format!("clean EOF ({bytes_read} bytes)"),
            Self::ReadError {
                bytes_read,
                kind,
                message,
            } => format!("read error ({kind:?}: {message}; {bytes_read} bytes read before error)"),
            Self::ForwardError {
                bytes_read,
                bytes_forwarded,
                bytes_unforwarded,
                op,
                kind,
                message,
                read_error,
            } => {
                let mut detail = match op {
                    ForwardOp::Write => format!(
                        "forwarding {} error ({kind:?}: {message}; \
                         {bytes_forwarded}/{bytes_read} bytes written, \
                         {bytes_unforwarded} bytes unwritten)",
                        op.as_str()
                    ),
                    ForwardOp::Flush => format!(
                        "forwarding {} error ({kind:?}: {message}; \
                         {bytes_forwarded}/{bytes_read} bytes written before flush failure, \
                         {bytes_unforwarded} subsequent bytes unwritten)",
                        op.as_str()
                    ),
                };
                if let Some((read_kind, read_msg)) = read_error {
                    detail.push_str(&format!(
                        "; followed by read error ({read_kind:?}: {read_msg})"
                    ));
                }
                detail
            }
            Self::IncompleteDrain => {
                "incomplete drain (pipe did not reach EOF before deadline)".to_owned()
            }
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct StreamReport {
    pub stream: StreamKind,
    pub outcome: StreamOutcome,
}

#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub struct DrainSummary {
    pub stdout: Option<StreamOutcome>,
    pub stderr: Option<StreamOutcome>,
}

impl DrainSummary {
    pub fn expect(&mut self, stream: StreamKind) {
        match stream {
            StreamKind::Stdout => self.stdout = Some(StreamOutcome::IncompleteDrain),
            StreamKind::Stderr => self.stderr = Some(StreamOutcome::IncompleteDrain),
        }
    }

    pub fn record(&mut self, report: StreamReport) {
        match report.stream {
            StreamKind::Stdout => self.stdout = Some(report.outcome),
            StreamKind::Stderr => self.stderr = Some(report.outcome),
        }
    }

    pub fn all_clean(&self) -> bool {
        self.stdout.as_ref().is_none_or(StreamOutcome::is_clean)
            && self.stderr.as_ref().is_none_or(StreamOutcome::is_clean)
    }

    pub fn has_incomplete_drain(&self) -> bool {
        self.stdout
            .as_ref()
            .is_some_and(StreamOutcome::is_incomplete)
            || self
                .stderr
                .as_ref()
                .is_some_and(StreamOutcome::is_incomplete)
    }

    pub fn describe_streams(&self) -> String {
        let mut parts = Vec::new();
        if let Some(outcome) = &self.stdout {
            parts.push(format!(
                "{}: {}",
                StreamKind::Stdout.as_str(),
                outcome.describe()
            ));
        }
        if let Some(outcome) = &self.stderr {
            parts.push(format!(
                "{}: {}",
                StreamKind::Stderr.as_str(),
                outcome.describe()
            ));
        }
        parts.join("; ")
    }

    /// Format the wrapper's post-drain stderr line, if any.
    ///
    /// Returns `None` on a clean, non-terminated run so normal passing/failing
    /// tests keep completely unchanged stderr output. Never claims
    /// `stdout/stderr drained` once any stream reports read/forwarding loss or
    /// an incomplete drain.
    pub fn format_diagnostic(&self, terminated: bool, thread_dumped: bool) -> Option<String> {
        if self.all_clean() {
            return terminated.then(|| "=== nextest timeout: stdout/stderr drained ===\n".into());
        }
        let details = self.describe_streams();
        let guidance = if thread_dumped {
            "inspect surviving output and the thread dump above"
        } else {
            "inspect surviving output above"
        };
        if terminated {
            if self.has_incomplete_drain() {
                Some(format!(
                    "=== nextest timeout: output drain incomplete after SIGKILL \
                     ({details}); primary test/timeout status preserved; {guidance} ===\n"
                ))
            } else {
                Some(format!(
                    "=== nextest timeout: output diagnostic loss \
                     ({details}); primary test/timeout status preserved; {guidance} ===\n"
                ))
            }
        } else {
            Some(format!(
                "nextest wrapper: output diagnostic loss ({details}); \
                 primary test exit status preserved; {guidance}\n"
            ))
        }
    }
}

struct ForwardFailure {
    op: ForwardOp,
    kind: io::ErrorKind,
    message: String,
}

/// Pump one stream from `source` to `sink`, updating `tail` and `last_output`.
///
/// * Retries `io::ErrorKind::Interrupted` reads rather than terminating early.
/// * On a sink `write_all` or `flush` error, records the first failure and
///   continues draining `source` into `tail` until EOF so the child process
///   cannot deadlock on a full pipe and memory-signature detection stays intact.
pub fn pump_stream(
    mut source: impl Read,
    mut sink: impl Write,
    tail: &OutputTail,
    last_output: &Mutex<Instant>,
) -> StreamOutcome {
    let mut buffer = vec![0u8; PUMP_BUFFER_BYTES];
    let mut bytes_read: u64 = 0;
    let mut bytes_forwarded: u64 = 0;
    let mut bytes_unforwarded: u64 = 0;
    let mut forward_failure: Option<ForwardFailure> = None;
    let mut read_error: Option<(io::ErrorKind, String)> = None;

    loop {
        match source.read(&mut buffer) {
            Ok(0) => break,
            Ok(read) => {
                let chunk = &buffer[..read];
                let chunk_len = read as u64;
                bytes_read += chunk_len;
                *last_output.lock() = Instant::now();
                tail.feed(chunk);

                if forward_failure.is_some() {
                    bytes_unforwarded += chunk_len;
                    continue;
                }
                if let Err(err) = sink.write_all(chunk) {
                    bytes_unforwarded += chunk_len;
                    forward_failure = Some(ForwardFailure {
                        op: ForwardOp::Write,
                        kind: err.kind(),
                        message: err.to_string(),
                    });
                    continue;
                }
                bytes_forwarded += chunk_len;
                if let Err(err) = sink.flush() {
                    forward_failure = Some(ForwardFailure {
                        op: ForwardOp::Flush,
                        kind: err.kind(),
                        message: err.to_string(),
                    });
                }
            }
            Err(err) if err.kind() == io::ErrorKind::Interrupted => {}
            Err(err) => {
                read_error = Some((err.kind(), err.to_string()));
                break;
            }
        }
    }

    if let Some(failure) = forward_failure {
        StreamOutcome::ForwardError {
            bytes_read,
            bytes_forwarded,
            bytes_unforwarded,
            op: failure.op,
            kind: failure.kind,
            message: failure.message,
            read_error,
        }
    } else if let Some((kind, message)) = read_error {
        StreamOutcome::ReadError {
            bytes_read,
            kind,
            message,
        }
    } else {
        StreamOutcome::CleanEof { bytes_read }
    }
}

pub fn pump_to_channel(
    stream: StreamKind,
    source: impl Read,
    sink: impl Write,
    tail: OutputTail,
    done: mpsc::Sender<StreamReport>,
    last_output: Arc<Mutex<Instant>>,
) {
    let outcome = pump_stream(source, sink, &tail, &last_output);
    let _ = done.send(StreamReport { stream, outcome });
}

/// Collect any remaining stream reports until `deadline` expires.
pub fn collect_until_deadline(
    done_rx: &mpsc::Receiver<StreamReport>,
    drain: &mut DrainSummary,
    pending: &mut usize,
    deadline: Instant,
) {
    while *pending > 0 {
        let remaining = deadline.saturating_duration_since(Instant::now());
        match done_rx.recv_timeout(remaining) {
            Ok(report) => {
                drain.record(report);
                *pending -= 1;
            }
            Err(RecvTimeoutError::Timeout | RecvTimeoutError::Disconnected) => break,
        }
    }
}

#[cfg(test)]
#[path = "pump_tests.rs"]
mod tests;
