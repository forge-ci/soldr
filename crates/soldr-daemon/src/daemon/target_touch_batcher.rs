//! Coalescing background batcher for `Request::RecordTargetTouch` against
//! `targets.sqlite3` (soldr#4534).
//!
//! Mirrors [`crate::daemon::event_batcher`] (soldr#4344) so concurrent builds
//! do not contend on `targets.sqlite3` with per-compile opens:
//! - [`TargetTouchBatcher::record`] pushes `(PathBuf, i64)` onto a bounded
//!   channel off the hot path.
//! - The drain task coalesces touches by path (keeping the newest timestamp)
//!   and flushes on [`MAX_BATCH_LATENCY`], [`MAX_BATCH_PATHS`], or explicit
//!   [`TargetTouchBatcher::flush`] / [`TargetTouchBatcher::shutdown`].
//! - One dedicated `soldr-target-touch-writer` OS thread owns a single
//!   long-lived [`TargetRegistry`] handle (closed after [`WRITER_IDLE_CLOSE`]
//!   of quiet, on error, or on shutdown) and commits batches via
//!   [`TargetRegistry::upsert_many`].
//! - Transient write failures merge the batch back and retry with exponential
//!   backoff and rate-limited diagnostics.

use crate::cache_lib::target_registry::{RegistryError, TargetRegistry};
use kernal_api::rt::tokio::sync::{mpsc, oneshot};
use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};

/// Flush immediately once this many distinct target paths are staged.
const MAX_BATCH_PATHS: usize = 64;

/// Maximum time a staged touch waits before being committed.
const MAX_BATCH_LATENCY: Duration = Duration::from_millis(100);

/// Bounded producer channel capacity.
const CHANNEL_CAPACITY: usize = 4096;

/// Upper bound on distinct paths retained while the store is unwritable.
const MAX_PENDING_PATHS: usize = 4096;

/// Retry backoff after an opportunistic flush fails.
const INITIAL_RETRY_BACKOFF: Duration = Duration::from_millis(100);
const MAX_RETRY_BACKOFF: Duration = Duration::from_secs(5);

/// Minimum interval between repeated failure log lines on daemon stderr.
const ERROR_LOG_INTERVAL: Duration = Duration::from_secs(30);

/// Close the persistent SQLite connection after this long with no writes.
const WRITER_IDLE_CLOSE: Duration = Duration::from_secs(30);

#[derive(Debug, Default)]
struct BatcherStats {
    opens: AtomicU64,
    failed_flushes: AtomicU64,
}

trait TouchSink: Send {
    fn write(&mut self, db_path: &Path, entries: &[(PathBuf, i64)]) -> Result<(), RegistryError>;
    fn close(&mut self) {}
}

type TouchWriter = Box<dyn TouchSink>;

struct PersistentTouchWriter {
    registry: Option<TargetRegistry>,
    stats: Arc<BatcherStats>,
}

impl TouchSink for PersistentTouchWriter {
    fn write(&mut self, db_path: &Path, entries: &[(PathBuf, i64)]) -> Result<(), RegistryError> {
        let registry = match self.registry.take() {
            Some(registry) => registry,
            None => {
                let registry = TargetRegistry::open(db_path)?;
                self.stats.opens.fetch_add(1, Ordering::Relaxed);
                registry
            }
        };
        registry.upsert_many(entries)?;
        self.registry = Some(registry);
        Ok(())
    }

    fn close(&mut self) {
        self.registry = None;
    }
}

enum WriteJob {
    Write {
        entries: Vec<(PathBuf, i64)>,
        reply: oneshot::Sender<Result<(), String>>,
    },
    Close(oneshot::Sender<()>),
}

struct WriterThread {
    tx: std::sync::mpsc::Sender<WriteJob>,
}

impl WriterThread {
    fn spawn(db_path: PathBuf, mut sink: TouchWriter) -> Self {
        let (tx, rx) = std::sync::mpsc::channel::<WriteJob>();
        std::thread::Builder::new()
            .name("soldr-target-touch-writer".into())
            .spawn(move || loop {
                let job = match rx.recv_timeout(WRITER_IDLE_CLOSE) {
                    Ok(job) => job,
                    Err(std::sync::mpsc::RecvTimeoutError::Timeout) => {
                        sink.close();
                        continue;
                    }
                    Err(std::sync::mpsc::RecvTimeoutError::Disconnected) => {
                        sink.close();
                        return;
                    }
                };
                match job {
                    WriteJob::Write { entries, reply } => {
                        let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                            sink.write(&db_path, &entries).map_err(|e| e.to_string())
                        }))
                        .unwrap_or_else(|_| {
                            sink.close();
                            Err("target-touch writer panicked".to_string())
                        });
                        let _ = reply.send(result);
                    }
                    WriteJob::Close(ack) => {
                        sink.close();
                        let _ = ack.send(());
                    }
                }
            })
            .expect("spawn soldr-target-touch-writer thread");
        Self { tx }
    }

    async fn write(&self, entries: Vec<(PathBuf, i64)>) -> Result<(), String> {
        let (reply, rx) = oneshot::channel();
        self.tx
            .send(WriteJob::Write { entries, reply })
            .map_err(|_| "target-touch writer thread stopped".to_string())?;
        rx.await
            .map_err(|_| "target-touch writer thread dropped its reply".to_string())?
    }

    async fn close(&self) {
        let (ack, rx) = oneshot::channel();
        if self.tx.send(WriteJob::Close(ack)).is_ok() {
            let _ = rx.await;
        }
    }
}

enum BatcherCmd {
    Touch { path: PathBuf, unix_seconds: i64 },
    Flush(oneshot::Sender<Result<(), String>>),
    Shutdown(oneshot::Sender<Result<(), String>>),
}

/// Cloneable handle to the daemon's coalescing target-touch writer.
#[derive(Clone)]
pub struct TargetTouchBatcher {
    tx: mpsc::Sender<BatcherCmd>,
    stats: Arc<BatcherStats>,
}

impl TargetTouchBatcher {
    pub fn start(db_path: PathBuf) -> Self {
        let stats = Arc::new(BatcherStats::default());
        let writer: TouchWriter = Box::new(PersistentTouchWriter {
            registry: None,
            stats: Arc::clone(&stats),
        });
        Self::start_inner(db_path, writer, stats)
    }

    #[cfg(test)]
    fn start_with_writer(db_path: PathBuf, writer: TouchWriter) -> Self {
        Self::start_inner(db_path, writer, Arc::new(BatcherStats::default()))
    }

    fn start_inner(db_path: PathBuf, writer: TouchWriter, stats: Arc<BatcherStats>) -> Self {
        let (tx, rx) = mpsc::channel::<BatcherCmd>(CHANNEL_CAPACITY);
        let writer = WriterThread::spawn(db_path, writer);
        kernal_api::rt::tokio::spawn(drain_loop(rx, writer, Arc::clone(&stats)));
        Self { tx, stats }
    }

    /// Stage a target-directory touch for the next coalesced commit.
    pub async fn record(&self, path: PathBuf, unix_seconds: i64) {
        let _ = self.tx.send(BatcherCmd::Touch { path, unix_seconds }).await;
    }

    /// Flush all currently staged target touches and wait for commit.
    pub async fn flush(&self) -> Result<(), String> {
        let (ack_tx, ack_rx) = oneshot::channel();
        if self.tx.send(BatcherCmd::Flush(ack_tx)).await.is_err() {
            return Err("target-touch batcher drain task stopped".into());
        }
        ack_rx
            .await
            .map_err(|_| "target-touch batcher dropped flush ack".to_string())?
    }

    /// Final flush + connection close before daemon exit.
    pub async fn shutdown(&self) -> Result<(), String> {
        let (ack_tx, ack_rx) = oneshot::channel();
        if self.tx.send(BatcherCmd::Shutdown(ack_tx)).await.is_err() {
            return Err("target-touch batcher drain task stopped".into());
        }
        ack_rx
            .await
            .map_err(|_| "target-touch batcher dropped shutdown ack".to_string())?
    }

    /// Number of state-DB connections opened by this batcher since start.
    pub fn state_db_opens(&self) -> u64 {
        self.stats.opens.load(Ordering::Relaxed)
    }

    /// Number of failed flush attempts observed since start.
    pub fn failed_flushes(&self) -> u64 {
        self.stats.failed_flushes.load(Ordering::Relaxed)
    }
}

struct RetryBackoff {
    delay: Duration,
    next_attempt: Option<Instant>,
    last_log: Option<Instant>,
}

impl RetryBackoff {
    fn new() -> Self {
        Self {
            delay: INITIAL_RETRY_BACKOFF,
            next_attempt: None,
            last_log: None,
        }
    }

    fn ready(&self) -> bool {
        self.next_attempt.is_none_or(|at| Instant::now() >= at)
    }

    fn record(&mut self, result: &Result<(), String>, batch_len: usize) {
        match result {
            Ok(()) => {
                self.delay = INITIAL_RETRY_BACKOFF;
                self.next_attempt = None;
            }
            Err(error) => {
                let now = Instant::now();
                let should_log = self
                    .last_log
                    .is_none_or(|at| now.duration_since(at) >= ERROR_LOG_INTERVAL);
                if should_log {
                    eprintln!(
                        "soldr-daemon: target-touch batch upsert failed ({batch_len} path(s), will retry): {error}"
                    );
                    self.last_log = Some(now);
                }
                self.next_attempt = Some(now + self.delay);
                self.delay = (self.delay * 2).min(MAX_RETRY_BACKOFF);
            }
        }
    }
}

fn stage_touch(pending: &mut HashMap<PathBuf, i64>, path: PathBuf, unix_seconds: i64) {
    if let Some(existing) = pending.get_mut(&path) {
        *existing = (*existing).max(unix_seconds);
        return;
    }
    if pending.len() >= MAX_PENDING_PATHS {
        if let Some(oldest) = pending
            .iter()
            .min_by_key(|(_, ts)| **ts)
            .map(|(path, _)| path.clone())
        {
            pending.remove(&oldest);
        }
    }
    pending.insert(path, unix_seconds);
}

fn absorb_queued(
    rx: &mut mpsc::Receiver<BatcherCmd>,
    pending: &mut HashMap<PathBuf, i64>,
    flush_acks: &mut Vec<oneshot::Sender<Result<(), String>>>,
) -> Option<oneshot::Sender<Result<(), String>>> {
    let mut shutdown_ack = None;
    while let Ok(cmd) = rx.try_recv() {
        match cmd {
            BatcherCmd::Touch { path, unix_seconds } => stage_touch(pending, path, unix_seconds),
            BatcherCmd::Flush(ack) => flush_acks.push(ack),
            BatcherCmd::Shutdown(ack) => {
                shutdown_ack = Some(ack);
                break;
            }
        }
    }
    shutdown_ack
}

async fn flush_pending(
    pending: &mut HashMap<PathBuf, i64>,
    writer: &WriterThread,
    stats: &BatcherStats,
    backoff: &mut RetryBackoff,
) -> Result<(), String> {
    if pending.is_empty() {
        return Ok(());
    }
    let batch: Vec<(PathBuf, i64)> = pending.drain().collect();
    let batch_len = batch.len();
    let result = writer.write(batch.clone()).await;
    if result.is_err() {
        stats.failed_flushes.fetch_add(1, Ordering::Relaxed);
        for (path, ts) in batch {
            stage_touch(pending, path, ts);
        }
    }
    backoff.record(&result, batch_len);
    result
}

async fn drain_loop(
    mut rx: mpsc::Receiver<BatcherCmd>,
    writer: WriterThread,
    stats: Arc<BatcherStats>,
) {
    let mut pending: HashMap<PathBuf, i64> = HashMap::new();
    let mut backoff = RetryBackoff::new();
    let mut interval = kernal_api::rt::tokio::time::interval(MAX_BATCH_LATENCY);
    interval.set_missed_tick_behavior(kernal_api::rt::tokio::time::MissedTickBehavior::Delay);
    interval.tick().await;
    loop {
        kernal_api::rt::tokio::select! {
            biased;
            cmd = rx.recv() => match cmd {
                Some(BatcherCmd::Touch { path, unix_seconds }) => {
                    stage_touch(&mut pending, path, unix_seconds);
                    if pending.len() >= MAX_BATCH_PATHS && backoff.ready() {
                        let _ = flush_pending(&mut pending, &writer, &stats, &mut backoff).await;
                    }
                }
                Some(BatcherCmd::Flush(ack)) => {
                    let mut acks = vec![ack];
                    let shutdown = absorb_queued(&mut rx, &mut pending, &mut acks);
                    let result = flush_pending(&mut pending, &writer, &stats, &mut backoff).await;
                    for ack in acks {
                        let _ = ack.send(result.clone());
                    }
                    if let Some(ack) = shutdown {
                        let res = flush_pending(&mut pending, &writer, &stats, &mut backoff).await;
                        writer.close().await;
                        let _ = ack.send(res);
                        return;
                    }
                }
                Some(BatcherCmd::Shutdown(ack)) => {
                    let mut acks = Vec::new();
                    let _ = absorb_queued(&mut rx, &mut pending, &mut acks);
                    let result = flush_pending(&mut pending, &writer, &stats, &mut backoff).await;
                    writer.close().await;
                    for flush_ack in acks {
                        let _ = flush_ack.send(result.clone());
                    }
                    let _ = ack.send(result);
                    return;
                }
                None => {
                    let _ = flush_pending(&mut pending, &writer, &stats, &mut backoff).await;
                    writer.close().await;
                    return;
                }
            },
            _ = interval.tick() => {
                if !pending.is_empty() && backoff.ready() {
                    let _ = flush_pending(&mut pending, &writer, &stats, &mut backoff).await;
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicBool, AtomicUsize};

    struct FlakySink {
        fail_first: AtomicBool,
        writes: Arc<AtomicUsize>,
    }

    impl TouchSink for FlakySink {
        fn write(
            &mut self,
            db_path: &Path,
            entries: &[(PathBuf, i64)],
        ) -> Result<(), RegistryError> {
            self.writes.fetch_add(1, Ordering::Relaxed);
            if self.fail_first.swap(false, Ordering::SeqCst) {
                return Err(RegistryError::Sqlite(rusqlite::Error::SqliteFailure(
                    rusqlite::ffi::Error {
                        code: rusqlite::ErrorCode::DatabaseBusy,
                        extended_code: 5,
                    },
                    None,
                )));
            }
            let registry = TargetRegistry::open(db_path)?;
            registry.upsert_many(entries)?;
            Ok(())
        }
    }

    #[kernal_api::rt::tokio::test(crate = "kernal_api::rt::tokio")]
    async fn concurrent_target_touches_coalesce_and_succeed_without_sqlite_busy() {
        let dir = kernal_api::fs::TemporaryDirectory::new().expect("tempdir");
        let db_path = dir.path().join("state.sqlite3");
        // The daemon initializes `targets.sqlite3` at startup, long before the
        // first touch, so start from an initialized WAL database. Without this
        // the reader's and writer's first opens race cold schema/WAL setup,
        // which is not what this test measures (soldr#4918).
        drop(TargetRegistry::open(&db_path).expect("initialize state db"));
        let batcher = TargetTouchBatcher::start(db_path.clone());

        // Simulate 16 concurrent sessions each issuing 40 overlapping touches
        // (640 total requests across 16 target dirs), alongside concurrent
        // readers polling the same `targets.sqlite3` store.
        let mut handles = Vec::new();
        for session in 0..16_usize {
            let batcher = batcher.clone();
            let target = dir.path().join(format!("session-{session}/target"));
            handles.push(kernal_api::rt::tokio::spawn(async move {
                for step in 0..40_i64 {
                    batcher.record(target.clone(), 1_700_000_000 + step).await;
                }
            }));
        }
        let reader_db = db_path.clone();
        let reader = kernal_api::rt::tokio::task::spawn_blocking(move || {
            for _ in 0..20 {
                let registry = TargetRegistry::open(&reader_db).expect("concurrent reader open");
                let _ = registry.list().expect("concurrent reader list");
            }
        });
        for handle in handles {
            handle.await.expect("touch task panicked");
        }
        batcher.flush().await.expect("flush target touches");
        reader.await.expect("reader task panicked");
        batcher.shutdown().await.expect("shutdown batcher");

        assert_eq!(
            batcher.failed_flushes(),
            0,
            "concurrent target-touch upserts must not fail with SQLITE_BUSY"
        );
        assert_eq!(
            batcher.state_db_opens(),
            1,
            "batcher should reuse one long-lived writer connection"
        );

        let registry = TargetRegistry::open(&db_path).expect("reopen registry");
        let rows = registry.list().expect("list rows");
        assert_eq!(rows.len(), 16);
        for session in 0..16_usize {
            let target = dir.path().join(format!("session-{session}/target"));
            let row = registry.get(&target).expect("get").expect("row exists");
            assert_eq!(row.last_used, 1_700_000_039, "latest timestamp must win");
        }
    }

    #[kernal_api::rt::tokio::test(crate = "kernal_api::rt::tokio")]
    async fn transient_sqlite_busy_retains_touches_for_retry() {
        let dir = kernal_api::fs::TemporaryDirectory::new().expect("tempdir");
        let db_path = dir.path().join("state.sqlite3");
        let writes = Arc::new(AtomicUsize::new(0));
        let sink = Box::new(FlakySink {
            fail_first: AtomicBool::new(true),
            writes: Arc::clone(&writes),
        });
        let batcher = TargetTouchBatcher::start_with_writer(db_path.clone(), sink);

        let target = dir.path().join("retry-project/target");
        batcher.record(target.clone(), 1_700_000_123).await;
        assert!(
            batcher.flush().await.is_err(),
            "first flush simulates transient SQLITE_BUSY"
        );
        batcher
            .flush()
            .await
            .expect("second flush must replay retained touch");
        batcher.shutdown().await.expect("shutdown");

        assert_eq!(writes.load(Ordering::Relaxed), 2);
        let registry = TargetRegistry::open(&db_path).expect("open");
        let row = registry.get(&target).expect("get").expect("retained row");
        assert_eq!(row.last_used, 1_700_000_123);
    }

    /// RED -> GREEN for soldr#5768 (T6-1): sustained target-touch commits
    /// under `build_active` must keep `targets.sqlite3-wal` bounded <= 16 MiB
    /// while concurrent readers never observe `SQLITE_BUSY`.
    #[kernal_api::rt::tokio::test(crate = "kernal_api::rt::tokio")]
    async fn sustained_target_touches_under_build_active_keep_wal_bounded() {
        use crate::cache_lib::state_store::WAL_JOURNAL_SIZE_LIMIT_BYTES;

        let dir = kernal_api::fs::TemporaryDirectory::new().expect("tempdir");
        let paths = crate::core::SoldrPaths::with_root(dir.path().join("soldr"));
        std::fs::create_dir_all(&paths.root).expect("root");
        let db_path = crate::cache_lib::targets_db_path(&paths);
        let wal_path = dir.path().join("soldr").join("targets.sqlite3-wal");
        drop(TargetRegistry::open(&db_path).expect("init targets db"));

        let _lease = crate::cache_lib::build_active::BuildActivityLease::acquire(&paths, 88)
            .expect("build lease");
        let batcher = TargetTouchBatcher::start(db_path.clone());
        let long_prefix = "w".repeat(1_024);
        for batch_idx in 0..80_i64 {
            for slot in 0..32_i64 {
                let target = dir
                    .path()
                    .join(format!("{long_prefix}/b{batch_idx}-s{slot}/target"));
                batcher.record(target, 1_700_000_000 + batch_idx).await;
            }
            batcher.flush().await.expect("flush batch");
        }
        let reader = TargetRegistry::open(&db_path).expect("concurrent reader");
        assert!(reader.len().expect("read count") >= 2_560);
        drop(reader);
        batcher.shutdown().await.expect("shutdown");

        let wal_bytes = std::fs::metadata(&wal_path).map_or(0, |m| m.len());
        assert!(
            wal_bytes <= WAL_JOURNAL_SIZE_LIMIT_BYTES as u64,
            "targets.sqlite3-wal must stay bounded <= 16 MiB under build_active, got {wal_bytes}"
        );
    }
}
