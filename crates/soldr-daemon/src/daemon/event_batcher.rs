//! L4 (issue soldr#980): coalesce per-compile state-DB transactions into a
//! background flusher.
//!
//! ## Problem
//!
//! Pre-L4, every `Request::RecordCompile` IPC call landed in
//! [`crate::daemon::db::append_event`], which opens the shared
//! `state.sqlite3`, runs a write txn to bump `next_event_id` (fsync #1) and
//! a second write txn to insert the event row (fsync #2). The cold
//! profile recorded 171 compile misses ≈ ~342 fsyncs ≈ ~3.4 s of
//! pure-sync wait on Windows/WSL2 at ~10 ms/fsync. None of those events
//! is critical-path for the build itself; they are diagnostics consumed
//! by `soldr daemon status` and `soldr daemon ls-builds` after the build
//! finishes.
//!
//! ## Design
//!
//! [`EventBatcher::start`] spawns one background tokio task that owns the
//! SQLite writer. The hot path ([`EventBatcher::record`]) just pushes a
//! [`crate::daemon::db::Event`] onto a bounded mpsc channel — a few
//! microseconds at most. The drain task batches up to
//! [`MAX_BATCH_ROWS`] rows OR up to [`MAX_BATCH_LATENCY`] of wall time
//! before opening a single SQLite write txn that allocates a contiguous
//! range of event IDs and inserts every staged row in one fsync.
//!
//! On `BuildSessionEnd` and on daemon shutdown the server sends an
//! explicit [`BatcherCmd::Flush`] with a oneshot acknowledgement so the
//! caller can confirm every staged row landed before the session is
//! treated as finalized.
//!
//! soldr#1536: the batcher additionally maintains an in-memory
//! [`SessionAggregate`] per build session, updated synchronously in
//! [`EventBatcher::record`]. `BuildSessionEnd` consumes it via
//! [`EventBatcher::take_session_aggregate`] so finalization is
//! proportional to the current session instead of scanning (and
//! prost-decoding) the entire retained `daemon_events` table; the
//! historical `aggregate_session` scan remains only as the fallback for
//! sessions this daemon process did not observe from their start.
//!
//! ## Race window
//!
//! A reader querying the state DB between two flushes (e.g. a `soldr daemon
//! status` racing with an in-progress build) sees a snapshot that does
//! NOT include rows still buffered in memory. This is acceptable for the
//! per-compile diagnostic path — at worst the operator sees one or two
//! fewer events than the daemon will eventually persist; the next
//! interval tick / batch-fullness trip will flush the rest. Shutdown and
//! `BuildSessionEnd` both force a flush before they complete.
//!
//! ## Unwritable state DB (soldr#3688)
//!
//! A failed write keeps its rows for retry, but at most
//! [`MAX_RETAINED_ROWS`]; beyond that the oldest rows are dropped and
//! counted ([`EventBatcher::dropped_events`], logged at `warn`).
//! Opportunistic flushes (batch-full / heartbeat) back off exponentially
//! from [`INITIAL_RETRY_BACKOFF`] to [`MAX_RETRY_BACKOFF`] after a failure;
//! explicit `Flush` / `Shutdown` always try.
//!
//! ## One writer connection (soldr#4344)
//!
//! Every write goes to one dedicated `soldr-event-writer` thread that keeps
//! one long-lived state-DB connection. Before this, each flush ran
//! `open_state_db` on a fresh `spawn_blocking` thread. On a loaded host those
//! opens piled up as separate SQLite connections asleep in the busy handler
//! (a gdb dump of v0.9.62 had 11 `flush_batch` threads in `open_state_db`,
//! with 15 `store_successful_compile` threads waiting behind them). The
//! writer drops its connection after a failed write, so the next try opens a
//! fresh one. It also drops it after [`WRITER_IDLE_CLOSE`] of quiet and on
//! shutdown, so an idle daemon holds no handle on `state.sqlite3`. `Flush`
//! commands queued behind an in-flight flush, along with the rows ahead of
//! them, are folded into the next write, so one write answers all of them.

use crate::cache_lib::state_store::{open_state_db, StateDbHandle};
use crate::daemon::db::{Event, EventKind};
use crate::daemon::wire::{self, prost_tagged_bytes};
use crate::platform::sync::Mutex;
use kernal_api::log::tracing;
use kernal_api::rt::tokio::sync::{mpsc, oneshot};
use std::collections::{HashMap, VecDeque};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicU64, AtomicUsize, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};

/// Mirrors [`crate::daemon::db`]'s meta key. Kept private here so the
/// batcher can allocate a contiguous ID range in one write instead of
/// re-allocating IDs one at a time through `daemon::db` (which would
/// defeat the entire point of L4).
const META_NEXT_EVENT_ID: &str = "next_event_id";

/// Flush whenever the staged batch reaches this many rows. Picked to
/// keep one write txn small enough to commit in a single fsync without
/// stalling the daemon's IPC accept loop.
const MAX_BATCH_ROWS: usize = 256;

/// Flush at least this often, even when fewer than [`MAX_BATCH_ROWS`]
/// rows have accumulated. Keeps `soldr daemon status` snapshots fresh
/// during slow builds.
const MAX_BATCH_LATENCY: Duration = Duration::from_secs(1);

/// Bounded backpressure on the producer side. 4096 in-flight events is
/// far more than any realistic build session generates between flushes;
/// the channel acts mostly as a queue, not a buffer.
const CHANNEL_CAPACITY: usize = 4096;

/// Upper bound on concurrently tracked per-session aggregates
/// (soldr#1536). Realistic hosts run a handful of parallel builds; the
/// cap only exists so sessions that never receive a `BuildSessionEnd`
/// (wrapper killed mid-build) cannot grow the map without bound. On
/// overflow the entry with the oldest last-observed timestamp is
/// evicted; its finalization then falls back to the state-DB scan.
const MAX_TRACKED_SESSIONS: usize = 128;

/// Upper bound on per-unit compile events (`CompileStart` / `CompileEnd`) kept
/// in the daemon's in-memory diagnostic ring buffer (soldr#4703).
/// `CompileStart` rows are no longer persisted to `state.sqlite3`, cutting
/// SQLite event write volume in half while keeping recent per-unit compile
/// lifecycle events inspectable in memory.
const MAX_RECENT_COMPILE_EVENTS: usize = 1024;

/// Upper bound on rows retained in memory while the state DB refuses
/// writes (soldr#3688). Past this the oldest rows are dropped and counted
/// in [`EventBatcher::dropped_events`]; without it the daemon grew for as
/// long as the store stayed unwritable.
const MAX_RETAINED_ROWS: usize = 16 * MAX_BATCH_ROWS;

/// First retry delay after a failed opportunistic flush; doubles on each
/// further failure up to [`MAX_RETRY_BACKOFF`]. Explicit `Flush` /
/// `Shutdown` commands always attempt a write regardless of backoff.
const INITIAL_RETRY_BACKOFF: Duration = Duration::from_millis(250);
const MAX_RETRY_BACKOFF: Duration = Duration::from_secs(30);

/// The writer thread closes its connection after this long without a write
/// (soldr#4344), so a quiet daemon holds no handle on the state DB.
const WRITER_IDLE_CLOSE: Duration = Duration::from_secs(30);

/// Counters shared between the drain task and every handle (soldr#3688).
#[derive(Debug, Default)]
struct BatcherStats {
    /// Rows currently staged in the drain task's buffer.
    retained: AtomicUsize,
    /// Rows discarded because the retained buffer hit its cap (or a flush
    /// task panicked) since the batcher started.
    dropped: AtomicU64,
    /// State-DB connections opened for event writes since start
    /// (soldr#4344). Must stay at one per batcher.
    opens: AtomicU64,
}

/// Daemon-owned per-session rollup (soldr#1536). Mirrors the semantics
/// of [`crate::daemon::db::aggregate_session`] — crate count is the
/// number of `CompileEnd` events (falling back to `CompileStart` when
/// no compile completed) and the slowest crate is tracked across every
/// event that carries a `duration_us` — but is maintained incrementally
/// as events flow through [`EventBatcher::record`], so build-session
/// finalization no longer has to decode the entire retained event
/// table.
#[derive(Debug, Clone, Default)]
pub struct SessionAggregate {
    start_count: u32,
    end_count: u32,
    slowest_us: Option<u64>,
    slowest_name: Option<String>,
    /// True only when the aggregate observed the session from its
    /// `SessionStart` event. A session first seen via a compile event
    /// was started before this daemon process existed (daemon restart /
    /// late auto-start mid-build), so earlier events may already sit in
    /// the state DB — the aggregate is incomplete and finalization must fall
    /// back to the historical scan.
    complete: bool,
    /// Timestamp of the most recent observed event; used only for
    /// oldest-first eviction when [`MAX_TRACKED_SESSIONS`] overflows.
    last_seen_ms: i64,
}

impl SessionAggregate {
    fn observe(&mut self, event: &Event) {
        self.last_seen_ms = self.last_seen_ms.max(event.ts_ms);
        match event.kind {
            EventKind::CompileStart => self.start_count = self.start_count.saturating_add(1),
            EventKind::CompileEnd => self.end_count = self.end_count.saturating_add(1),
            EventKind::SessionStart | EventKind::SessionEnd => {}
        }
        if let Some(d) = event.duration_us {
            if d > self.slowest_us.unwrap_or(0) {
                self.slowest_us = Some(d);
                self.slowest_name = event.crate_name.clone();
            }
        }
    }

    /// Collapse into the `(crate_count, slowest_us, slowest_name)` tuple
    /// [`crate::daemon::db::aggregate_session`] returns.
    pub fn finalize(self) -> (u32, Option<u64>, Option<String>) {
        let count = if self.end_count > 0 {
            self.end_count
        } else {
            self.start_count
        };
        (count, self.slowest_us, self.slowest_name)
    }
}

type SessionAggregates = Arc<Mutex<HashMap<u64, SessionAggregate>>>;
type RecentCompileEvents = Arc<Mutex<VecDeque<Event>>>;

/// The synchronous persistence operation, owned by the single writer thread
/// (soldr#4344). It is injectable so the retention contract can be tested
/// without manufacturing a filesystem or SQLite failure whose lock lifetime
/// belongs to the OS.
trait BatchSink: Send {
    fn write(&mut self, db_path: &Path, batch: &[Event]) -> std::io::Result<()>;
    /// Release any held connection. Called when the writer goes idle and on
    /// shutdown.
    fn close(&mut self) {}

    fn checkpoint(&mut self, _db_path: &Path) -> std::io::Result<()> {
        Ok(())
    }
}

type BatchWriter = Box<dyn BatchSink>;

/// Test seam: a stateless closure as a sink.
#[cfg(test)]
struct FnSink<F>(F);

#[cfg(test)]
impl<F> BatchSink for FnSink<F>
where
    F: FnMut(&Path, &[Event]) -> std::io::Result<()> + Send,
{
    fn write(&mut self, db_path: &Path, batch: &[Event]) -> std::io::Result<()> {
        (self.0)(db_path, batch)
    }
}

/// Production sink: one long-lived connection, opened on first use. A failed
/// write drops it (the next write reopens); see the module docs.
struct PersistentWriter {
    conn: Option<StateDbHandle>,
    stats: Arc<BatcherStats>,
}

impl BatchSink for PersistentWriter {
    fn write(&mut self, db_path: &Path, batch: &[Event]) -> std::io::Result<()> {
        // Take the handle out so a failure or a panic leaves `None` and the
        // next write starts from a fresh connection.
        let handle = match self.conn.take() {
            Some(handle) => handle,
            None => {
                let handle = open_state_db(db_path)?;
                self.stats.opens.fetch_add(1, Ordering::Relaxed);
                handle
            }
        };
        write_batch_on(&handle, batch)?;
        // soldr#4704: when leased from `DaemonExclusiveGuard`, release the
        // lease immediately so sibling daemon tasks can share the single
        // exclusive connection without waiting for `WRITER_IDLE_CLOSE`.
        if !handle.is_daemon_exclusive() {
            self.conn = Some(handle);
        }
        Ok(())
    }

    fn close(&mut self) {
        self.conn = None;
    }

    fn checkpoint(&mut self, db_path: &Path) -> std::io::Result<()> {
        // soldr#4742: under SOLDR_DURABILITY=none, pending batches have already
        // been committed by `flush_batch`; skip blocking full WAL truncation.
        if soldr_platform::durability::DurabilityMode::current()
            == soldr_platform::durability::DurabilityMode::None
        {
            return Ok(());
        }
        if self.conn.is_none() {
            if !db_path.try_exists()? {
                return Ok(());
            }
            self.conn = Some(open_state_db(db_path)?);
        }
        let conn = self.conn.as_ref().expect("checkpoint connection open");
        let busy: i32 = conn
            .query_row("PRAGMA wal_checkpoint(TRUNCATE)", [], |row| row.get(0))
            .map_err(std::io::Error::other)?;
        if busy != 0 {
            if conn.is_daemon_exclusive() {
                self.conn = None;
            }
            return Err(std::io::Error::other(
                "state database WAL checkpoint was blocked",
            ));
        }
        if conn.is_daemon_exclusive() {
            self.conn = None;
        }
        soldr_platform::durability::record_published(db_path);
        Ok(())
    }
}

/// Work for the writer thread.
enum WriteJob {
    /// Write the batch and hand it back with the result, so a failed batch
    /// can be retained. `Err` in the outer result means the sink panicked.
    Write {
        batch: Vec<Event>,
        reply: oneshot::Sender<WriteReply>,
    },
    /// Close the connection, then acknowledge.
    Checkpoint(oneshot::Sender<Result<(), String>>),
    Close(oneshot::Sender<()>),
}

type WriteReply = (Result<std::io::Result<()>, String>, Vec<Event>);

/// Handle to the batcher's one writer thread. Dropping it ends the thread,
/// which closes the connection.
struct WriterThread {
    tx: std::sync::mpsc::Sender<WriteJob>,
}

impl WriterThread {
    fn spawn(db_path: PathBuf, mut sink: BatchWriter) -> Self {
        let (tx, rx) = std::sync::mpsc::channel::<WriteJob>();
        std::thread::Builder::new()
            .name("soldr-event-writer".into())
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
                    WriteJob::Write { batch, reply } => {
                        let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                            sink.write(&db_path, &batch)
                        }))
                        .map_err(|panic| {
                            sink.close();
                            panic
                                .downcast_ref::<&str>()
                                .map(|s| (*s).to_string())
                                .or_else(|| panic.downcast_ref::<String>().cloned())
                                .unwrap_or_else(|| "panic".into())
                        });
                        let _ = reply.send((result, batch));
                    }
                    WriteJob::Checkpoint(ack) => {
                        let _ =
                            ack.send(sink.checkpoint(&db_path).map_err(|error| error.to_string()));
                    }
                    WriteJob::Close(ack) => {
                        sink.close();
                        let _ = ack.send(());
                    }
                }
            })
            .expect("spawn soldr-event-writer thread");
        Self { tx }
    }

    async fn write(&self, batch: Vec<Event>) -> Result<WriteReply, String> {
        let (reply, rx) = oneshot::channel();
        self.tx
            .send(WriteJob::Write { batch, reply })
            .map_err(|_| "event writer thread stopped".to_string())?;
        rx.await
            .map_err(|_| "event writer thread dropped its reply".to_string())
    }

    async fn checkpoint(&self) -> Result<(), String> {
        let (ack, rx) = oneshot::channel();
        self.tx
            .send(WriteJob::Checkpoint(ack))
            .map_err(|_| "event writer thread stopped".to_string())?;
        rx.await
            .map_err(|_| "event writer thread dropped its checkpoint reply".to_string())?
    }

    async fn close(&self) {
        let (ack, rx) = oneshot::channel();
        if self.tx.send(WriteJob::Close(ack)).is_ok() {
            let _ = rx.await;
        }
    }
}

/// Commands accepted by the drain task.
enum BatcherCmd {
    /// Stage a new event for the next batch.
    Insert(Event),
    /// Flush whatever is buffered NOW; reply via the oneshot after the
    /// commit succeeds (or after the failed write is logged).
    Flush(oneshot::Sender<Result<(), String>>),
    Checkpoint(oneshot::Sender<Result<(), String>>),
    /// Drain and exit. Reply via the oneshot to acknowledge.
    Shutdown(oneshot::Sender<Result<(), String>>),
}

#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
#[error("{0}")]
pub struct EventBatcherError(pub String);

/// Cheap-to-clone handle. Each request handler in
/// [`crate::daemon::server`] holds one; the inner `mpsc::Sender` is
/// itself a clone-friendly handle so the wrapper just forwards.
#[derive(Clone)]
pub struct EventBatcher {
    tx: mpsc::Sender<BatcherCmd>,
    /// soldr#1536: incrementally-maintained per-session rollups, updated
    /// synchronously in [`record`](Self::record) before the event is
    /// staged for persistence. `Request::BuildSessionEnd` consumes an
    /// entry via [`take_session_aggregate`](Self::take_session_aggregate)
    /// instead of scanning the whole `daemon_events` table.
    aggregates: SessionAggregates,
    /// soldr#4703: bounded in-memory ring buffer for fine-grained per-unit
    /// compile events (`CompileStart` / `CompileEnd`). `CompileStart` rows
    /// live here and in `aggregates` rather than bloating `state.sqlite3`.
    recent_compile_events: RecentCompileEvents,
    stats: Arc<BatcherStats>,
}

impl EventBatcher {
    /// Start the background drain task. The returned handle can be
    /// freely cloned across request handlers and outlives every
    /// in-flight IPC call; the task itself exits cleanly when
    /// [`shutdown`] is called or when the last [`EventBatcher`] is
    /// dropped (the receiver returns `None`, which the loop treats as a
    /// final flush + exit).
    pub fn start(db_path: PathBuf) -> Self {
        let stats = Arc::new(BatcherStats::default());
        let writer: BatchWriter = Box::new(PersistentWriter {
            conn: None,
            stats: Arc::clone(&stats),
        });
        Self::start_inner(db_path, writer, stats)
    }

    /// Start the drain task with its persistence operation. Production always
    /// uses [`write_batch`]; tests use a deterministic one-shot failure to
    /// prove that the same staged batch is retained for a later retry.
    fn start_with_batch_writer(db_path: PathBuf, writer: BatchWriter) -> Self {
        Self::start_inner(db_path, writer, Arc::new(BatcherStats::default()))
    }

    fn start_inner(db_path: PathBuf, writer: BatchWriter, stats: Arc<BatcherStats>) -> Self {
        let (tx, rx) = mpsc::channel::<BatcherCmd>(CHANNEL_CAPACITY);
        let writer = WriterThread::spawn(db_path, writer);
        kernal_api::rt::tokio::spawn(drain_loop(rx, writer, Arc::clone(&stats)));
        Self {
            tx,
            aggregates: Arc::new(Mutex::new(HashMap::new())),
            recent_compile_events: Arc::new(Mutex::new(VecDeque::with_capacity(
                MAX_RECENT_COMPILE_EVENTS,
            ))),
            stats,
        }
    }

    /// Snapshot of recent per-unit compile events (`CompileStart` / `CompileEnd`)
    /// retained in the daemon's bounded in-memory ring buffer (soldr#4703).
    pub fn recent_compile_events(&self) -> Vec<Event> {
        self.recent_compile_events.lock().iter().cloned().collect()
    }

    /// Total rows dropped since start because the state DB stayed
    /// unwritable long enough to overflow [`MAX_RETAINED_ROWS`].
    pub fn dropped_events(&self) -> u64 {
        self.stats.dropped.load(Ordering::Relaxed)
    }

    /// State-DB connections opened for event writes since start
    /// (soldr#4344): one long-lived writer connection, never one per flush.
    pub fn state_db_opens(&self) -> u64 {
        self.stats.opens.load(Ordering::Relaxed)
    }

    /// Rows currently staged in memory awaiting a successful write.
    pub fn retained_events(&self) -> usize {
        self.stats.retained.load(Ordering::Relaxed)
    }

    /// Hot path. Non-blocking on the common case (channel has free
    /// capacity); the await is microseconds. On a full channel the send
    /// awaits until the drain task makes room, which is the desired
    /// backpressure shape — we never want to silently drop diagnostic
    /// events.
    pub async fn record(&self, event: Event) -> Result<(), EventBatcherError> {
        self.observe_for_aggregate(&event);
        if matches!(event.kind, EventKind::CompileStart | EventKind::CompileEnd) {
            let mut ring = self.recent_compile_events.lock();
            if ring.len() >= MAX_RECENT_COMPILE_EVENTS {
                ring.pop_front();
            }
            ring.push_back(event.clone());
        }
        // soldr#4703: stop persisting redundant `CompileStart` rows to SQLite
        // (they accounted for ~48.9% of the 4.23M-row table). In-memory
        // `SessionAggregate` and `recent_compile_events` still observe them.
        if matches!(event.kind, EventKind::CompileStart) {
            if self.tx.is_closed() {
                return Err(EventBatcherError("event batcher drain task stopped".into()));
            }
            return Ok(());
        }
        if self.tx.send(BatcherCmd::Insert(event)).await.is_err() {
            return Err(EventBatcherError("event batcher drain task stopped".into()));
        }
        Ok(())
    }

    /// Update the in-memory per-session rollup (soldr#1536). Runs on the
    /// caller's task before the event is staged so the aggregate is
    /// never behind the persistence channel.
    fn observe_for_aggregate(&self, event: &Event) {
        let Some(session_id) = event.session_id else {
            return;
        };
        let mut map = self.aggregates.lock();
        match event.kind {
            EventKind::SessionStart => {
                // Session observed from birth: the aggregate is
                // authoritative for the whole session.
                let entry = map.entry(session_id).or_default();
                entry.complete = true;
                entry.observe(event);
            }
            EventKind::CompileStart | EventKind::CompileEnd => {
                // First sight mid-session (daemon auto-started or
                // restarted mid-build): track it, but leave `complete`
                // false so finalization falls back to the state-DB scan.
                map.entry(session_id).or_default().observe(event);
            }
            // The terminator is recorded by the finalizer AFTER the
            // aggregate was consumed — never resurrect an entry for it.
            EventKind::SessionEnd => return,
        }
        if map.len() > MAX_TRACKED_SESSIONS {
            if let Some(oldest) = map
                .iter()
                .min_by_key(|(_, agg)| agg.last_seen_ms)
                .map(|(id, _)| *id)
            {
                map.remove(&oldest);
            }
        }
    }

    /// Consume the per-session rollup for `session_id` (soldr#1536).
    /// Returns `None` when the daemon did not observe the session from
    /// its `SessionStart` (restart / late auto-start mid-build) or never
    /// saw it at all — callers must then fall back to
    /// [`crate::daemon::db::aggregate_session`]. The entry is removed
    /// either way; the session is over.
    pub fn take_session_aggregate(&self, session_id: u64) -> Option<SessionAggregate> {
        let mut map = self.aggregates.lock();
        map.remove(&session_id).filter(|agg| agg.complete)
    }

    /// Put a consumed aggregate back when finalization could not be persisted.
    /// This keeps a later retry lossless.
    pub fn restore_session_aggregate(&self, session_id: u64, aggregate: SessionAggregate) {
        let mut map = self.aggregates.lock();
        map.insert(session_id, aggregate);
    }

    /// Force a flush and wait for the drain task to acknowledge. Called
    /// from `Request::BuildSessionEnd` before the session-level
    /// aggregation runs, so the aggregator sees every event recorded
    /// during the session.
    pub async fn flush(&self) -> Result<(), EventBatcherError> {
        let (ack_tx, ack_rx) = oneshot::channel();
        if self.tx.send(BatcherCmd::Flush(ack_tx)).await.is_err() {
            return Err(EventBatcherError("event batcher drain task stopped".into()));
        }
        ack_rx
            .await
            .map_err(|_| EventBatcherError("event batcher dropped flush acknowledgement".into()))?
            .map_err(EventBatcherError)
    }

    /// Flush event rows and checkpoint the WAL at a persistence boundary.
    pub async fn checkpoint(&self) -> Result<(), EventBatcherError> {
        let (ack, rx) = oneshot::channel();
        self.tx
            .send(BatcherCmd::Checkpoint(ack))
            .await
            .map_err(|_| EventBatcherError("event batcher drain task stopped".into()))?;
        rx.await
            .map_err(|_| {
                EventBatcherError("event batcher dropped checkpoint acknowledgement".into())
            })?
            .map_err(EventBatcherError)
    }

    /// Final flush + drain task exit. Called from the daemon shutdown
    /// path before the state DB is released.
    pub async fn shutdown(&self) -> Result<(), EventBatcherError> {
        let (ack_tx, ack_rx) = oneshot::channel();
        if self.tx.send(BatcherCmd::Shutdown(ack_tx)).await.is_err() {
            return Err(EventBatcherError("event batcher drain task stopped".into()));
        }
        ack_rx
            .await
            .map_err(|_| {
                EventBatcherError("event batcher dropped shutdown acknowledgement".into())
            })?
            .map_err(EventBatcherError)
    }
}

/// Retry pacing for opportunistic flushes after a failure (soldr#3688).
struct RetryBackoff {
    delay: Duration,
    next_attempt: Option<Instant>,
}

impl RetryBackoff {
    fn new() -> Self {
        Self {
            delay: INITIAL_RETRY_BACKOFF,
            next_attempt: None,
        }
    }

    fn ready(&self) -> bool {
        self.next_attempt.is_none_or(|at| Instant::now() >= at)
    }

    fn record(&mut self, result: &Result<(), String>) {
        if result.is_ok() {
            *self = Self::new();
        } else {
            self.next_attempt = Some(Instant::now() + self.delay);
            self.delay = (self.delay * 2).min(MAX_RETRY_BACKOFF);
        }
    }
}

/// Drop the oldest staged rows beyond [`MAX_RETAINED_ROWS`], counting them.
fn enforce_retention_cap(buf: &mut Vec<Event>, stats: &BatcherStats) {
    if buf.len() <= MAX_RETAINED_ROWS {
        return;
    }
    let excess = buf.len() - MAX_RETAINED_ROWS;
    buf.drain(..excess);
    let total = stats.dropped.fetch_add(excess as u64, Ordering::Relaxed) + excess as u64;
    // Log once per batch-sized chunk of drops, not per row.
    if total.is_multiple_of(MAX_BATCH_ROWS as u64) || excess > 1 {
        tracing::warn!(
            "event_batcher: state DB unwritable; dropped {total} event rows so far \
             (retaining newest {MAX_RETAINED_ROWS})"
        );
    }
}

/// Drain-loop entry point. Owns the in-memory staging buffer and the
/// One-second heartbeat that flushes a partial batch.
async fn drain_loop(
    mut rx: mpsc::Receiver<BatcherCmd>,
    writer: WriterThread,
    stats: Arc<BatcherStats>,
) {
    let mut buf: Vec<Event> = Vec::with_capacity(MAX_BATCH_ROWS);
    let mut backoff = RetryBackoff::new();
    let mut interval = kernal_api::rt::tokio::time::interval(MAX_BATCH_LATENCY);
    // Skip the first tick — `interval` fires immediately on the first
    // poll otherwise, which would flush an empty buffer for no reason.
    interval.set_missed_tick_behavior(kernal_api::rt::tokio::time::MissedTickBehavior::Delay);
    interval.tick().await;
    loop {
        kernal_api::rt::tokio::select! {
            // Queued commands before the heartbeat, so rows and flushes
            // already waiting coalesce into one write (soldr#4344) instead
            // of a tick splitting them.
            biased;
            cmd = rx.recv() => match cmd {
                Some(BatcherCmd::Insert(event)) => {
                    buf.push(event);
                    enforce_retention_cap(&mut buf, &stats);
                    if buf.len() >= MAX_BATCH_ROWS && backoff.ready() {
                        let result = flush_batch(&mut buf, &writer, &stats).await;
                        backoff.record(&result);
                    }
                }
                Some(BatcherCmd::Flush(ack)) => {
                    // soldr#4344: fold every flush already queued behind this
                    // one into a single write.
                    let mut acks = vec![ack];
                    let boundary = absorb_queued(&mut rx, &mut buf, &mut acks, &stats);
                    let result = flush_batch(&mut buf, &writer, &stats).await;
                    backoff.record(&result);
                    stats.retained.store(buf.len(), Ordering::Relaxed);
                    for ack in acks {
                        let _ = ack.send(result.clone());
                    }
                    match boundary {
                        Some(BatcherCmd::Shutdown(ack)) => {
                            if finish_shutdown(ack, &mut buf, &writer, &stats, &mut backoff).await {
                                return;
                            }
                        }
                        Some(BatcherCmd::Checkpoint(ack)) => {
                            let result = match result {
                                Ok(()) => writer.checkpoint().await,
                                Err(error) => Err(error),
                            };
                            let _ = ack.send(result);
                        }
                        _ => {}
                    }
                }
                Some(BatcherCmd::Checkpoint(ack)) => {
                    let result = flush_batch(&mut buf, &writer, &stats).await;
                    backoff.record(&result);
                    stats.retained.store(buf.len(), Ordering::Relaxed);
                    let result = match result {
                        Ok(()) => writer.checkpoint().await,
                        Err(error) => Err(error),
                    };
                    let _ = ack.send(result);
                }
                Some(BatcherCmd::Shutdown(ack)) => {
                    if finish_shutdown(ack, &mut buf, &writer, &stats, &mut backoff).await {
                        return;
                    }
                }
                None => {
                    // Last sender dropped. Drain whatever is left and
                    // exit — no one is around to receive an ack.
                    let _ = flush_batch(&mut buf, &writer, &stats).await;
                    writer.close().await;
                    return;
                }
            },
            _ = interval.tick() => {
                if !buf.is_empty() && backoff.ready() {
                    let result = flush_batch(&mut buf, &writer, &stats).await;
                    backoff.record(&result);
                }
            }
        }
        stats.retained.store(buf.len(), Ordering::Relaxed);
    }
}

/// Pull every command already queued without waiting: rows join `buf`, and
/// flush acknowledgements join `acks` so one write answers them all
/// (soldr#4344). Stops at a `Shutdown`, which is returned for the caller to
/// run after the flush.
fn absorb_queued(
    rx: &mut mpsc::Receiver<BatcherCmd>,
    buf: &mut Vec<Event>,
    acks: &mut Vec<oneshot::Sender<Result<(), String>>>,
    stats: &BatcherStats,
) -> Option<BatcherCmd> {
    while let Ok(cmd) = rx.try_recv() {
        match cmd {
            BatcherCmd::Insert(event) => {
                buf.push(event);
                enforce_retention_cap(buf, stats);
            }
            BatcherCmd::Flush(ack) => acks.push(ack),
            cmd @ (BatcherCmd::Shutdown(_) | BatcherCmd::Checkpoint(_)) => return Some(cmd),
        }
    }
    None
}

/// Final flush for `Shutdown`. Returns true when the drain loop should exit;
/// on success the writer's connection is closed before the caller is
/// acknowledged, so nothing holds the state DB after `shutdown()` returns.
async fn finish_shutdown(
    ack: oneshot::Sender<Result<(), String>>,
    buf: &mut Vec<Event>,
    writer: &WriterThread,
    stats: &BatcherStats,
    backoff: &mut RetryBackoff,
) -> bool {
    let result = flush_batch(buf, writer, stats).await;
    let done = result.is_ok();
    backoff.record(&result);
    if done {
        let checkpoint = writer.checkpoint().await;
        writer.close().await;
        let _ = ack.send(checkpoint);
    } else {
        let _ = ack.send(result);
    }
    done
}

/// Hand the staged rows to the writer thread as one SQLite write txn that
/// allocates a contiguous range of event IDs and inserts every row. Empty
/// buffer is a no-op. On a write error the rows are put back for a later
/// retry and the error is logged at `error` and returned; the caller paces
/// retries and [`enforce_retention_cap`] bounds what is kept (soldr#3688).
async fn flush_batch(
    buf: &mut Vec<Event>,
    writer: &WriterThread,
    stats: &BatcherStats,
) -> Result<(), String> {
    if buf.is_empty() {
        return Ok(());
    }
    let count = buf.len();
    tracing::debug!("event_batcher: flushing {count} pending event rows");

    // The write is synchronous and genuinely slow (busy timeout, then a
    // commit), so it never runs on a Tokio worker (#1669). It runs on the
    // batcher's one writer thread, which reuses one connection (soldr#4344).
    // `buf` cannot grow while we await: `drain_loop` holds `&mut buf` across
    // this call, so inbound events queue in the bounded channel.
    let batch = std::mem::take(buf);
    let reply = writer.write(batch).await;
    settle_flush(reply, buf, stats, count)
}

/// Account for one writer reply: restore the rows on a write error so the
/// next flush retries them, count them as dropped when the writer is gone.
fn settle_flush(
    reply: Result<WriteReply, String>,
    buf: &mut Vec<Event>,
    stats: &BatcherStats,
    count: usize,
) -> Result<(), String> {
    match reply {
        Ok((Ok(Ok(())), _consumed)) => Ok(()),
        Ok((Ok(Err(err)), batch)) => {
            // Put the rows back so the next flush retries them.
            *buf = batch;
            tracing::error!(
                "event_batcher: flush failed; retaining {count} pending event rows: {err}"
            );
            Err(err.to_string())
        }
        Ok((Err(panic), _batch)) => {
            // A panic in the writer loses that batch — these are best-effort
            // diagnostic rows, and a panic in `write_batch` would be a bug
            // worth surfacing rather than silently retrying.
            stats.dropped.fetch_add(count as u64, Ordering::Relaxed);
            tracing::error!("event_batcher: flush task failed; dropped {count} rows: {panic}");
            Err(format!("event flush task failed: {panic}"))
        }
        Err(gone) => {
            stats.dropped.fetch_add(count as u64, Ordering::Relaxed);
            tracing::error!("event_batcher: dropped {count} rows: {gone}");
            Err(gone)
        }
    }
}

/// Open the state store, allocate `count` consecutive event IDs in a
/// single `daemon_meta` write, and insert every row in the same
/// transaction. One commit covers the entire batch.
///
/// `pub(crate)` so tests (soldr#1536 finalization-scaling guards) can
/// seed large event histories in a single transaction.
pub(crate) fn write_batch(db_path: &Path, buf: &[Event]) -> std::io::Result<()> {
    write_batch_on(&open_state_db(db_path)?, buf)
}

/// [`write_batch`] on an already open connection: the writer thread's
/// long-lived one (soldr#4344).
fn write_batch_on(handle: &StateDbHandle, buf: &[Event]) -> std::io::Result<()> {
    use rusqlite::{params, OptionalExtension};

    // soldr#3290: carry the SQLite extended code, so a `database is locked`
    // here says whether it was an instant snapshot conflict (517) or a
    // genuine timed-out wait (5). soldr#3288 could not tell them apart.
    let sql_io = |e: rusqlite::Error| {
        std::io::Error::other(format!(
            "sqlite: {}",
            crate::cache_lib::state_store::describe_sqlite_error(&e)
        ))
    };
    let tx = handle.unchecked_transaction().map_err(sql_io)?;
    // Allocate `count` consecutive IDs in one daemon_meta write.
    let current: i64 = tx
        .query_row(
            "SELECT value FROM daemon_meta WHERE key = ?1",
            params![META_NEXT_EVENT_ID],
            |row| row.get(0),
        )
        .optional()
        .map_err(sql_io)?
        .unwrap_or(1);
    let start_id = current as u64;
    let next = start_id.saturating_add(buf.len() as u64);
    tx.execute(
        "INSERT INTO daemon_meta(key, value) VALUES(?1, ?2)
         ON CONFLICT(key) DO UPDATE SET value = excluded.value",
        params![META_NEXT_EVENT_ID, next as i64],
    )
    .map_err(sql_io)?;
    for (i, event) in buf.iter().enumerate() {
        let id = start_id.saturating_add(i as u64);
        let bytes = prost_tagged_bytes(&wire::event_to_wire(event));
        tx.execute(
            "INSERT INTO daemon_events(key, value, session_id) VALUES(?1, ?2, ?3)
             ON CONFLICT(key) DO UPDATE SET value = excluded.value, session_id = excluded.session_id",
            params![id as i64, bytes, crate::daemon::db::event_session_column(event)],
        )
        .map_err(sql_io)?;
    }
    tx.commit().map_err(sql_io)?;
    Ok(())
}

#[cfg(test)]
#[allow(unused_must_use)]
#[path = "event_batcher_tests.rs"]
mod tests;
