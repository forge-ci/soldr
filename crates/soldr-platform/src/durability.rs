//! Deferred durability for reconstructible files published by atomic rename.

use std::collections::BTreeSet;
use std::fs::{File, OpenOptions};
use std::io;
use std::path::{Path, PathBuf};
use std::sync::{mpsc, Arc, OnceLock};
use std::time::Duration;

use crate::sync::Mutex;

const SOLDR_DURABILITY_ENV: &str = "SOLDR_DURABILITY";
/// Maximum time a caller waits for the durability worker.
pub const FLUSH_BUDGET: Duration = Duration::from_secs(30);

/// Persistence policy for reconstructible cache data.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum DurabilityMode {
    /// Defer disk barriers to explicit flush and clean exit.
    AsyncOnExit,
    /// Rely on OS writeback.
    None,
    /// Sync files before publishing them.
    Strict,
}

impl DurabilityMode {
    /// Resolve the policy from the process environment.
    pub fn current() -> Self {
        match std::env::var(SOLDR_DURABILITY_ENV).as_deref() {
            Ok("none") => Self::None,
            Ok("strict") => Self::Strict,
            _ => Self::AsyncOnExit,
        }
    }
}

type Pending = Arc<Mutex<BTreeSet<PathBuf>>>;
type FlushReply = mpsc::SyncSender<io::Result<()>>;

/// Writes remain visible in the page cache. This worker handles durability
/// barriers only, so a producer never waits for a disk flush when recording.
pub struct AsyncFlushHandle {
    pending: Pending,
    worker: Mutex<Option<mpsc::Sender<FlushReply>>>,
}

impl Default for AsyncFlushHandle {
    fn default() -> Self {
        Self {
            pending: Arc::new(Mutex::new(BTreeSet::new())),
            worker: Mutex::new(None),
        }
    }
}

impl AsyncFlushHandle {
    /// Queue a path after its atomic publication succeeds.
    pub fn record(&self, path: &Path) {
        match std::path::absolute(path) {
            Ok(path) => {
                self.pending.lock().insert(path);
            }
            Err(error) => eprintln!(
                "soldr: could not record {} for flush: {error}",
                path.display()
            ),
        }
    }

    /// Wait for writes recorded before this barrier.
    pub fn flush_blocking(&self, timeout: Duration) -> io::Result<()> {
        let (ack, reply) = mpsc::sync_channel(1);
        {
            let mut worker = self.worker.lock();
            if worker.is_none() {
                if self.pending.lock().is_empty() {
                    return Ok(());
                }
                let (tx, rx) = mpsc::channel::<FlushReply>();
                let pending = Arc::clone(&self.pending);
                std::thread::Builder::new()
                    .name("soldr-flush".into())
                    .spawn(move || {
                        for ack in rx {
                            let paths = std::mem::take(&mut *pending.lock());
                            let result = sync_paths(&paths);
                            if result.is_err() {
                                pending.lock().extend(paths);
                            }
                            let _ = ack.try_send(result);
                        }
                    })?;
                *worker = Some(tx);
            }
            worker
                .as_ref()
                .expect("worker started")
                .send(ack)
                .map_err(io::Error::other)?;
        }
        reply.recv_timeout(timeout).map_err(|error| match error {
            mpsc::RecvTimeoutError::Timeout => io::Error::new(io::ErrorKind::TimedOut, error),
            mpsc::RecvTimeoutError::Disconnected => io::Error::other(error),
        })?
    }
}

fn sync_paths(paths: &BTreeSet<PathBuf>) -> io::Result<()> {
    let parents: BTreeSet<_> = paths.iter().filter_map(|path| path.parent()).collect();
    let mut result = Ok(());
    let files = paths.iter().map(|path| (path.as_path(), sync_file(path)));
    let directories = parents.into_iter().map(|path| (path, sync_directory(path)));
    for (path, synced) in files.chain(directories) {
        match synced {
            Err(error) if error.kind() != io::ErrorKind::NotFound && result.is_ok() => {
                result = Err(io::Error::new(
                    error.kind(),
                    format!("flush {}: {error}", path.display()),
                ));
            }
            _ => {}
        }
    }
    result
}

fn sync_file(path: &Path) -> io::Result<()> {
    // Windows FlushFileBuffers requires write access. OpenOptions uses sharing
    // for reads, writes and deletes by default on Windows.
    let file = if crate::WINDOWS_FLUSH_SEMANTICS {
        OpenOptions::new().write(true).open(path)?
    } else {
        File::open(path)?
    };
    file.sync_all()
}

fn sync_directory(path: &Path) -> io::Result<()> {
    // Windows does not provide a portable directory fsync equivalent.
    if crate::WINDOWS_FLUSH_SEMANTICS {
        return Ok(());
    }
    File::open(path)?.sync_all()
}

static PROCESS_FLUSH: OnceLock<AsyncFlushHandle> = OnceLock::new();

/// Record a final published path. Temporary files may disappear before exit.
pub fn record_published(path: &Path) {
    if DurabilityMode::current() == DurabilityMode::AsyncOnExit {
        PROCESS_FLUSH
            .get_or_init(AsyncFlushHandle::default)
            .record(path);
    }
}

/// Preserve the pre-publication barrier when strict mode is requested.
pub fn sync_before_publish(file: &File) -> io::Result<()> {
    if DurabilityMode::current() == DurabilityMode::Strict {
        file.sync_all()?;
    }
    Ok(())
}

/// Drain this process’s queued file and directory barriers.
pub fn flush_process_blocking() -> io::Result<()> {
    PROCESS_FLUSH
        .get()
        .map_or(Ok(()), |handle| handle.flush_blocking(FLUSH_BUDGET))
}

/// Drain this process’s barriers without blocking an async runtime worker.
pub async fn flush_process() -> io::Result<()> {
    if PROCESS_FLUSH.get().is_none() {
        return Ok(());
    }
    tokio::task::spawn_blocking(flush_process_blocking)
        .await
        .map_err(io::Error::other)?
}

/// A process owner drains after its producers have stopped. The fallback
/// covers ordinary return and unwinding. Explicit exit and exec drain at
/// their handoff sites because they skip destructors.
#[must_use]
pub struct FlushGuard {
    armed: bool,
}

impl Default for FlushGuard {
    fn default() -> Self {
        Self { armed: true }
    }
}

impl FlushGuard {
    /// Drain after asynchronous producers have stopped.
    pub async fn shutdown(mut self) -> io::Result<()> {
        let result = flush_process().await;
        self.armed = false;
        result
    }
}

impl Drop for FlushGuard {
    fn drop(&mut self) {
        if !self.armed {
            return;
        }
        if let Err(error) = flush_process_blocking() {
            eprintln!("soldr: deferred durability drain failed: {error}");
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn coalesces_repeated_paths_and_drains_evicted_files() {
        let dir = tempfile::tempdir().unwrap();
        let file = dir.path().join("blob");
        std::fs::write(&file, b"complete").unwrap();

        let handle = AsyncFlushHandle::default();
        handle.record(&file);
        handle.record(&file);
        handle.record(&dir.path().join("evicted"));
        assert_eq!(handle.pending.lock().len(), 2);
        handle.flush_blocking(FLUSH_BUDGET).unwrap();
        assert!(handle.pending.lock().is_empty());
        assert_eq!(std::fs::read(file).unwrap(), b"complete");
    }
}
