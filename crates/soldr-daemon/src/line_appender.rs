//! Single-writer line appends for the daemon's JSONL files (soldr#5255).
//!
//! Each [`LineAppender`] owns one writer thread fed by a bounded queue, so no
//! watched lock spans file I/O: a stalled disk must not let the lock watchdog
//! (soldr#3836) abort the shared daemon. Lines are written whole, in the order
//! they were queued.

use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::mpsc::{sync_channel, SyncSender, TrySendError};
use std::time::Duration;

use kernal_api::rt::tokio::sync::oneshot;
use kernal_api::rt::tokio::time::{sleep, timeout};

use crate::platform::wait::{recv_for, WaitError};

/// Bounded so a stalled disk cannot grow memory without limit.
pub(crate) const QUEUE_CAPACITY: usize = 4096;

/// How long daemon shutdown waits for queued lines to reach their files.
pub(crate) const SHUTDOWN_FLUSH_LIMIT: Duration = Duration::from_secs(5);

/// How often an async caller retries a full queue.
const FULL_QUEUE_RETRY: Duration = Duration::from_millis(5);

/// Appends one complete line to a file; runs on the writer thread only.
pub(crate) type Sink = Box<dyn FnMut(&Path, &[u8]) -> std::io::Result<()> + Send>;

/// A sink that opens the file for each line.
pub(crate) fn reopening_sink() -> Sink {
    Box::new(|path, line| {
        std::fs::OpenOptions::new()
            .create(true)
            .append(true)
            .open(path)?
            .write_all(line)
    })
}

enum Command {
    Line {
        path: PathBuf,
        line: Vec<u8>,
        written: Option<oneshot::Sender<()>>,
    },
    Flush(oneshot::Sender<()>),
}

pub(crate) struct LineAppender {
    tx: SyncSender<Command>,
    dropped: AtomicU64,
}

impl LineAppender {
    /// Start the writer thread. It drains the queue before exiting.
    pub(crate) fn start(name: &str, mut sink: Sink) -> std::io::Result<Self> {
        let (tx, rx) = sync_channel(QUEUE_CAPACITY);
        std::thread::Builder::new()
            .name(name.to_string())
            .spawn(move || {
                loop {
                    let command = match recv_for(&rx, Duration::from_secs(1)) {
                        Ok(command) => command,
                        Err(WaitError::TimedOut(_)) => continue,
                        Err(WaitError::Disconnected) => break,
                    };
                    match command {
                        Command::Line {
                            path,
                            line,
                            written,
                        } => {
                            // These files are diagnostics; a failed write is
                            // not a failed compile.
                            let _ = sink(&path, &line);
                            if let Some(written) = written {
                                let _ = written.send(());
                            }
                        }
                        Command::Flush(done) => {
                            let _ = done.send(());
                        }
                    }
                }
            })?;
        Ok(Self {
            tx,
            dropped: AtomicU64::new(0),
        })
    }

    /// Queue a line without ever blocking. A full queue drops and counts it.
    pub(crate) fn append(&self, path: &Path, line: Vec<u8>) -> bool {
        let command = Command::Line {
            path: path.to_path_buf(),
            line,
            written: None,
        };
        let queued = self.tx.try_send(command).is_ok();
        if !queued {
            self.count_drop(path);
        }
        queued
    }

    /// Queue a line and wait until it is written, so a reader sees it as soon
    /// as this returns `true`. A full queue drops and counts the line; after
    /// `limit` the wait ends and the line stays queued.
    pub(crate) async fn append_and_wait(
        &self,
        path: &Path,
        line: Vec<u8>,
        limit: Duration,
    ) -> bool {
        let (written, done) = oneshot::channel();
        let command = Command::Line {
            path: path.to_path_buf(),
            line,
            written: Some(written),
        };
        if self.tx.try_send(command).is_err() {
            self.count_drop(path);
            return false;
        }
        matches!(timeout(limit, done).await, Ok(Ok(())))
    }

    /// Wait until every line queued before this call has been written.
    pub(crate) async fn flush(&self) {
        let (done, flushed) = oneshot::channel();
        let mut command = Command::Flush(done);
        while let Err(TrySendError::Full(back)) = self.tx.try_send(command) {
            command = back;
            sleep(FULL_QUEUE_RETRY).await;
        }
        // A stopped writer drops `done`, which also ends this wait.
        let _ = flushed.await;
        if self.dropped() > 0 {
            kernal_api::log::tracing::warn!(dropped = self.dropped(), "writer queue dropped lines");
        }
    }

    /// Lines discarded because the queue was full.
    pub(crate) fn dropped(&self) -> u64 {
        self.dropped.load(Ordering::Relaxed)
    }

    fn count_drop(&self, path: &Path) {
        let dropped = self.dropped.fetch_add(1, Ordering::Relaxed) + 1;
        // Powers of two: visible at once, without a warning per line.
        if dropped.is_power_of_two() {
            kernal_api::log::tracing::warn!(
                dropped,
                "writer queue full, dropping lines for {}",
                path.display()
            );
        }
    }
}

/// Write out every queued line, giving up after `limit` on a stalled disk.
pub(crate) async fn flush_all(limit: Duration) {
    let flushes = async {
        crate::ci_test_report::flush().await;
        crate::daemon::compile_trace::flush().await;
    };
    if timeout(limit, flushes).await.is_err() {
        kernal_api::log::tracing::warn!("queued report or trace lines were not written in time");
    }
}

#[cfg(test)]
#[path = "line_appender_tests.rs"]
mod tests;
