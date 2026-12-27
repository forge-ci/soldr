//! Deferred durability for reconstructible files published by atomic rename.

use std::collections::BTreeSet;
use std::fs::{File, OpenOptions};
use std::io;
use std::path::{Path, PathBuf};
use std::sync::{mpsc, Arc, OnceLock};
use std::time::Duration;

use crate::sync::Mutex;

/// Maximum time a caller waits for the durability worker.
pub const FLUSH_BUDGET: Duration = Duration::from_secs(30);
const BACKGROUND_FLUSH_THRESHOLD: usize = 1024;
const MAX_DEFERRED_PATHS: usize = 4096;

/// Persistence policy for reconstructible cache data.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum DurabilityMode {
    /// Batch disk barriers for background drains, explicit flush and clean exit.
    AsyncOnExit,
    /// Rely on OS writeback.
    None,
    /// Sync files before publishing them.
    Strict,
}

impl DurabilityMode {
    /// Resolve the policy from the process environment.
    pub fn current() -> Self {
        match crate::bootstrap_env::EnvKey::SoldrDurability
            .var()
            .as_deref()
        {
            Ok("none") => Self::None,
            Ok("strict") => Self::Strict,
            _ => Self::AsyncOnExit,
        }
    }
}

type FlushReply = mpsc::SyncSender<io::Result<()>>;

enum FlushRequest {
    Background,
    Checkpoint(FlushReply),
}

#[derive(Default)]
struct Pending {
    paths: BTreeSet<PathBuf>,
    draining: usize,
    background_requested: bool,
}

impl Pending {
    fn record(&mut self, path: PathBuf) -> Result<bool, PathBuf> {
        if !self.paths.contains(&path) {
            // Reserve space for the active batch so failed syncs can be retried
            // without growing the queue past its limit.
            if self.paths.len() + self.draining >= MAX_DEFERRED_PATHS {
                return Err(path);
            }
            self.paths.insert(path);
        }
        if self.paths.len() < BACKGROUND_FLUSH_THRESHOLD || self.background_requested {
            return Ok(false);
        }
        self.background_requested = true;
        Ok(true)
    }
}

/// Writes remain visible in the page cache. This worker handles durability
/// barriers in batches. When it falls behind, only the overflow publication
/// is synced inline, keeping already queued writes available for retry.
pub struct AsyncFlushHandle {
    pending: Arc<Mutex<Pending>>,
    worker: Mutex<Option<mpsc::Sender<FlushRequest>>>,
}

impl Default for AsyncFlushHandle {
    fn default() -> Self {
        Self {
            pending: Arc::new(Mutex::new(Pending::default())),
            worker: Mutex::new(None),
        }
    }
}

impl AsyncFlushHandle {
    /// Queue a path after its atomic publication succeeds.
    pub fn record(&self, path: &Path) {
        let path = match std::path::absolute(path) {
            Ok(path) => path,
            Err(error) => {
                eprintln!(
                    "soldr: could not record {} for flush: {error}",
                    path.display()
                );
                return;
            }
        };
        let recorded = self.pending.lock().record(path);
        match recorded {
            Ok(false) => {}
            Ok(true) => {
                if let Err(error) = self.request_flush(FlushRequest::Background) {
                    self.pending.lock().background_requested = false;
                    eprintln!("soldr: could not schedule a deferred durability drain: {error}");
                }
            }
            Err(path) => {
                if let Err(error) = sync_paths(&BTreeSet::from([path])) {
                    eprintln!("soldr: durability queue overflow: {error}");
                }
            }
        }
    }

    /// Trigger an asynchronous background drain without blocking the caller.
    pub fn schedule_background(&self) {
        let should_request = {
            let mut pending = self.pending.lock();
            if pending.paths.is_empty() || pending.background_requested {
                false
            } else {
                pending.background_requested = true;
                true
            }
        };
        if should_request {
            if let Err(error) = self.request_flush(FlushRequest::Background) {
                self.pending.lock().background_requested = false;
                eprintln!("soldr: could not schedule a deferred durability drain: {error}");
            }
        }
    }

    /// Wait for writes recorded before this barrier.
    pub fn flush_blocking(&self, timeout: Duration) -> io::Result<()> {
        let (ack, reply) = mpsc::sync_channel(1);
        let has_work = {
            let pending = self.pending.lock();
            !pending.paths.is_empty() || pending.draining != 0
        };
        if !has_work {
            return Ok(());
        }
        self.request_flush(FlushRequest::Checkpoint(ack))?;
        reply.recv_timeout(timeout).map_err(|error| match error {
            mpsc::RecvTimeoutError::Timeout => io::Error::new(io::ErrorKind::TimedOut, error),
            mpsc::RecvTimeoutError::Disconnected => io::Error::other(error),
        })?
    }

    fn request_flush(&self, request: FlushRequest) -> io::Result<()> {
        let mut worker = self.worker.lock();
        if worker.is_none() {
            let (tx, rx) = mpsc::channel();
            let pending = Arc::clone(&self.pending);
            std::thread::Builder::new()
                .name("soldr-flush".into())
                .spawn(move || flush_worker(&pending, rx))?;
            *worker = Some(tx);
        }
        worker
            .as_ref()
            .expect("worker started")
            .send(request)
            .map_err(io::Error::other)
    }
}

fn flush_worker(pending: &Mutex<Pending>, requests: mpsc::Receiver<FlushRequest>) {
    for request in requests {
        let paths = {
            let mut pending = pending.lock();
            let paths = std::mem::take(&mut pending.paths);
            pending.draining = paths.len();
            paths
        };
        let result = sync_paths(&paths);
        {
            let mut pending = pending.lock();
            pending.draining = 0;
            if result.is_err() {
                pending.paths.extend(paths);
            }
            if matches!(request, FlushRequest::Background) {
                pending.background_requested = false;
            }
        }
        match request {
            FlushRequest::Checkpoint(ack) => {
                let _ = ack.try_send(result);
            }
            FlushRequest::Background => {
                if let Err(error) = result {
                    eprintln!("soldr: background durability drain failed: {error}");
                }
            }
        }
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

/// Flush a file barrier unless `SOLDR_DURABILITY=none` disables disk syncs
/// (for disposable CI runners whose state does not outlive host power loss).
pub fn sync_file_unless_none(file: &File) -> io::Result<()> {
    if DurabilityMode::current() != DurabilityMode::None {
        file.sync_all()?;
    }
    Ok(())
}

/// Best-effort directory barrier unless `SOLDR_DURABILITY=none` disables disk syncs.
pub fn sync_parent_dir_unless_none(path: &Path) {
    if DurabilityMode::current() == DurabilityMode::None {
        return;
    }
    if let Some(parent) = path.parent() {
        let _ = sync_directory(parent);
    }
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
    kernal_api::rt::tokio::task::spawn_blocking(flush_process_blocking)
        .await
        .map_err(io::Error::other)?
}

/// Synchronously drain this process’s queued durability barriers right
/// before `std::process::exit`, logging any failure to stderr.
///
/// Unlike [`FlushGuard::drop`], this always blocks on
/// [`flush_process_blocking`] even when invoked from inside a Tokio runtime
/// (`runtime.block_on(...)`), because `std::process::exit` skips destructors
/// and immediately terminates the detached `"soldr-flush"` worker thread
/// (soldr#5567).
pub fn flush_before_process_exit() {
    if let Err(error) = flush_process_blocking() {
        eprintln!("soldr: deferred durability drain failed: {error}");
    }
}

/// A process owner drains after its producers have stopped. The fallback
/// covers ordinary return and unwinding. Explicit exit handoff sites use
/// [`flush_before_process_exit`] and exec handoff sites use
/// [`flush_process_blocking`] because they skip destructors.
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
        if kernal_api::rt::tokio::runtime::Handle::try_current().is_ok() {
            // Never block a Tokio runtime thread (especially a `current_thread`
            // executor) on synchronous `fsync()` barriers when a guarded async
            // owner is aborted or dropped without calling `shutdown().await`
            // (soldr#5501). Queue a non-blocking background drain instead;
            // process-level sync `FlushGuard`s outside the runtime still drain
            // synchronously.
            if let Some(handle) = PROCESS_FLUSH.get() {
                handle.schedule_background();
            }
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
        let dir = kernal_api::fs::TemporaryDirectory::new().unwrap();
        let file = dir.path().join("blob");
        std::fs::write(&file, b"complete").unwrap();

        let handle = AsyncFlushHandle::default();
        handle.record(&file);
        handle.record(&file);
        handle.record(&dir.path().join("evicted"));
        assert_eq!(handle.pending.lock().paths.len(), 2);
        handle.flush_blocking(FLUSH_BUDGET).unwrap();
        assert!(handle.pending.lock().paths.is_empty());
        assert_eq!(std::fs::read(file).unwrap(), b"complete");
    }

    #[test]
    fn coalesces_background_requests_and_reserves_space_for_failed_drains() {
        let mut pending = Pending::default();
        for index in 1..=BACKGROUND_FLUSH_THRESHOLD {
            let path = PathBuf::from(index.to_string());
            assert_eq!(
                pending.record(path),
                Ok(index == BACKGROUND_FLUSH_THRESHOLD)
            );
        }
        assert_eq!(pending.record(PathBuf::from("1")), Ok(false));
        pending.draining = MAX_DEFERRED_PATHS - pending.paths.len();
        let overflow = PathBuf::from("overflow");
        assert_eq!(pending.record(overflow.clone()), Err(overflow));
        assert_eq!(pending.record(PathBuf::from("1")), Ok(false));
        assert_eq!(pending.paths.len() + pending.draining, MAX_DEFERRED_PATHS);
    }

    #[test]
    fn threshold_starts_a_worker_before_an_explicit_checkpoint() {
        let dir = kernal_api::fs::TemporaryDirectory::new().unwrap();
        let handle = AsyncFlushHandle::default();
        for index in 0..BACKGROUND_FLUSH_THRESHOLD {
            handle.record(&dir.path().join(index.to_string()));
        }
        assert!(handle.worker.lock().is_some());
        handle.flush_blocking(FLUSH_BUDGET).unwrap();
        assert!(handle.pending.lock().paths.is_empty());
    }

    static PROCESS_FLUSH_TEST_LOCK: OnceLock<Mutex<()>> = OnceLock::new();

    #[test]
    fn flush_before_process_exit_drains_synchronously_inside_tokio_runtime() {
        let _guard = PROCESS_FLUSH_TEST_LOCK
            .get_or_init(|| Mutex::new(()))
            .lock();
        let dir = kernal_api::fs::TemporaryDirectory::new().unwrap();
        let handle = PROCESS_FLUSH.get_or_init(AsyncFlushHandle::default);
        handle.flush_blocking(FLUSH_BUDGET).unwrap();

        for index in 0..32 {
            let file = dir.path().join(format!("blob-{index}"));
            std::fs::write(&file, b"payload").unwrap();
            handle.record(&file);
        }
        assert!(
            !handle.pending.lock().paths.is_empty(),
            "test setup must queue pending durability paths"
        );

        let runtime = kernal_api::rt::tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        runtime.block_on(async {
            assert!(
                kernal_api::rt::tokio::runtime::Handle::try_current().is_ok(),
                "must execute inside an active Tokio runtime"
            );
            flush_before_process_exit();
            let pending = handle.pending.lock();
            assert!(
                pending.paths.is_empty(),
                "flush_before_process_exit must drain all queued paths before process exit"
            );
            assert_eq!(
                pending.draining, 0,
                "flush_before_process_exit must wait until the active drain finishes"
            );
        });
    }

    #[test]
    fn flush_guard_drop_inside_tokio_runtime_does_not_block_executor() {
        let _guard = PROCESS_FLUSH_TEST_LOCK
            .get_or_init(|| Mutex::new(()))
            .lock();
        let dir = kernal_api::fs::TemporaryDirectory::new().unwrap();
        let file = dir.path().join("blob");
        std::fs::write(&file, b"payload").unwrap();
        let handle = AsyncFlushHandle::default();
        handle.record(&file);
        handle.schedule_background();
        assert!(handle.worker.lock().is_some());
        handle.flush_blocking(FLUSH_BUDGET).unwrap();
        assert!(handle.pending.lock().paths.is_empty());

        let runtime = kernal_api::rt::tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        runtime.block_on(async {
            let guard = FlushGuard::default();
            drop(guard);
        });
    }
}
