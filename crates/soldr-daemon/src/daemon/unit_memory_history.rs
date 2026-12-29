//! Per-unit measured peak memory, remembered across builds (soldr#3152 step 4).
//!
//! The owner's decision for memory-aware admission: remember the last measured
//! peak of each compile unit and admit on it, instead of predicting peak memory
//! from command-line features. The first 1,161 joined CI units showed those
//! features barely predict it (R\u{b2} 0.09 on `--extern` bytes), while a unit's
//! measured peak is stable from run to run.
//!
//! Units are keyed by `memory_estimate::unit_key` (`<crate name>/<cargo -C
//! metadata>`), the identity that survives zccache rewriting the argument
//! vector. The measurement comes from zccache's per-compile `ChildMemory`:
//! the compiler's own high-water mark and the sampled peak of its whole live
//! process tree, which is the one that includes a linking `rustc`'s `ld`.
//!
//! Rows live in the daemon-private Fjall KV store `~/.soldr/unit-memory-kv/`
//! (`unit_memory_kv::UnitMemoryKv`) as `[0x01][prost WireUnitMemory]`, keeping
//! high-churn per-compile telemetry completely isolated from SQLite locks.

use crate::platform::sync::{Condvar, Mutex};
use std::collections::HashMap;
use std::path::PathBuf;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Arc;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use kernal_api::rt::tokio::sync::{mpsc, oneshot, watch};

pub use crate::daemon::unit_memory_kv::UnitMemoryKv;

/// One unit's last measured peak memory.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct UnitMemory {
    pub peak_rss_bytes: u64,
    pub tree_peak_rss_bytes: u64,
    pub updated_ms: i64,
    /// How many measurements have replaced this row.
    pub samples: u64,
}

/// Upper bound on persisted rows kept in `unit-memory-kv/`
/// (`2 × MAX_IN_MEMORY_UNITS`, soldr#4703).
pub const MAX_STORED_UNITS: u64 = crate::cache_lib::gc_policy::UNIT_MEMORY_HISTORY_MAX_ROWS;

/// Bounded so a stalled disk cannot grow memory without limit; a full channel
/// drops the write, never the compile. The in-memory map still has the value.
const CHANNEL_CAPACITY: usize = 1024;

/// Most rows written in one Fjall batch before flushing `PersistMode::Buffer`.
const MAX_BATCH_ROWS: usize = 256;

/// Upper bound on in-memory history entries kept resident in the daemon
/// (soldr#4519 P1.1). Older entries are evicted by `updated_ms` so long-lived
/// daemons cannot grow this map without limit.
pub const MAX_IN_MEMORY_UNITS: usize = 8192;

/// Idle duration after which the background writer closes its open Fjall
/// handle to release the 4 MiB block cache and directory lock when no builds
/// are active.
const WRITER_IDLE_CLOSE: Duration = Duration::from_secs(2);

/// Trigger an incremental cap prune every N persisted writes so the on-disk
/// KV store stays bounded by [`MAX_STORED_UNITS`] without needing SQLite idle
/// maintenance locks.
const PRUNE_EVERY_WRITES: u64 = 1024;

fn prune_excess_units(units: &mut HashMap<String, UnitMemory>) {
    if units.len() <= MAX_IN_MEMORY_UNITS {
        return;
    }
    let excess = units.len() - MAX_IN_MEMORY_UNITS;
    let mut by_age: Vec<(i64, String)> = units
        .iter()
        .map(|(key, value)| (value.updated_ms, key.clone()))
        .collect();
    by_age.select_nth_unstable_by_key(excess - 1, |(updated_ms, _)| *updated_ms);
    for (_, key) in by_age.into_iter().take(excess) {
        units.remove(&key);
    }
}

/// Smallest peak treated as a real measurement of a unit (soldr#3152).
///
/// zccache's watchdog takes its first memory sample at spawn, before rustc has
/// grown. A compile that finishes within about one 250 ms tick reports only
/// that reading. In a local two-pass build of `soldr-core`, the 90 first-pass
/// rows below 8 MiB ran a median 212 ms (max 338 ms) and read as little as
/// 36-40 KiB for units whose next compile peaked at 1-144 MiB, while every
/// healthy row read above it. Below this floor a reading is ignored, so it can
/// neither create a history nor overwrite a real one; a unit that genuinely
/// peaks lower simply has no history and admission falls back to the classifier.
pub const MIN_TRUSTED_PEAK_BYTES: u64 = 8 * 1024 * 1024;

enum Command {
    Record {
        unit_key: String,
        peak_rss_bytes: u64,
        tree_peak_rss_bytes: u64,
        now_ms: i64,
    },
    Flush(oneshot::Sender<Result<(), String>>),
    Shutdown(oneshot::Sender<Result<(), String>>),
}

/// The daemon's live view of [`unit_memory_history`](self).
///
/// Admission reads [`UnitMemoryHistory::lookup`] on the compile path, so it
/// never touches disk: lookups answer from an in-memory map that
/// [`UnitMemoryHistory::record`] updates immediately. One background task owns
/// the daemon-private Fjall KV directory (`~/.soldr/unit-memory-kv/`). It warms
/// the map at start, then writes recorded measurements in batches through
/// `spawn_blocking` using `PersistMode::Buffer`.
#[derive(Clone, Debug)]
pub struct UnitMemoryHistory {
    units: Arc<Mutex<HashMap<String, UnitMemory>>>,
    tx: mpsc::Sender<Command>,
    loaded: watch::Receiver<bool>,
    /// Set by the blocking load itself, so a synchronous waiter never depends
    /// on the async owner task being scheduled (soldr#3686).
    load_done: Arc<(Mutex<bool>, Condvar)>,
    dropped: Arc<AtomicU64>,
}

/// How long admission waits for the warm load before answering from what is
/// already in memory (soldr#3686). Bounded so a stalled disk delays a compile
/// by at most this much, once, right after a daemon start.
pub const ADMISSION_LOAD_WAIT: Duration = Duration::from_secs(2);

/// Fold the warm-loaded rows into the live map (soldr#3686). A unit recorded
/// while the load ran keeps its newer timestamp, adds the stored sample count
/// (that record is a further sample of the same unit, and the persisted row
/// will count it the same way) and keeps the larger of each peak, so a
/// measurement taken during the load cannot erase a trusted history.
pub(crate) fn merge_loaded(
    map: &mut HashMap<String, UnitMemory>,
    stored: Vec<(String, UnitMemory)>,
) {
    for (key, unit) in stored {
        map.entry(key)
            .and_modify(|live| {
                live.samples = live.samples.saturating_add(unit.samples);
                live.peak_rss_bytes = live.peak_rss_bytes.max(unit.peak_rss_bytes);
                live.tree_peak_rss_bytes = live.tree_peak_rss_bytes.max(unit.tree_peak_rss_bytes);
                live.updated_ms = live.updated_ms.max(unit.updated_ms);
            })
            .or_insert(unit);
    }
    prune_excess_units(map);
}

impl UnitMemoryHistory {
    /// Start the owner task backed by the Fjall KV directory `kv_dir`.
    /// Must be called inside a tokio runtime.
    pub fn start(kv_dir: PathBuf) -> Self {
        Self::spawn(KvOwner::new(kv_dir))
    }

    /// [`Self::start`] with `hook` run before every store write, so a test
    /// can stall the disk (soldr#5252).
    #[cfg(test)]
    pub(crate) fn start_with_write_hook(kv_dir: PathBuf, hook: WriteHook) -> Self {
        let mut owner = KvOwner::new(kv_dir);
        owner.write_hook = Some(hook);
        Self::spawn(owner)
    }

    fn spawn(owner: KvOwner) -> Self {
        let units = Arc::new(Mutex::new(HashMap::new()));
        let (tx, rx) = mpsc::channel(CHANNEL_CAPACITY);
        let (loaded_tx, loaded) = watch::channel(false);
        let load_done = Arc::new((Mutex::new(false), Condvar::new()));
        kernal_api::rt::tokio::spawn(drain(
            owner,
            Arc::clone(&units),
            rx,
            loaded_tx,
            Arc::clone(&load_done),
        ));
        Self {
            units,
            tx,
            loaded,
            load_done,
            dropped: Arc::new(AtomicU64::new(0)),
        }
    }

    /// The unit's last measured peak, if this daemon has one.
    pub fn lookup(&self, unit_key: &str) -> Option<UnitMemory> {
        self.units.lock().get(unit_key).copied()
    }

    /// [`Self::lookup`] after waiting at most `timeout` for the warm load, so
    /// admission right after a restart sees the trusted history (soldr#3686).
    pub fn lookup_after_load(&self, unit_key: &str, timeout: Duration) -> Option<UnitMemory> {
        let (lock, cvar) = &*self.load_done;
        let done = lock.lock();
        let _ = cvar.wait_timeout_while(done, timeout, |done| !*done);
        self.lookup(unit_key)
    }

    /// Record a compile's measured memory. A measurement whose larger peak is
    /// below [`MIN_TRUSTED_PEAK_BYTES`] is ignored: that covers both a cache hit
    /// (no compiler ran, so nothing was measured) and a spawn-instant reading.
    pub fn record(&self, unit_key: &str, peak_rss_bytes: u64, tree_peak_rss_bytes: u64) {
        if peak_rss_bytes.max(tree_peak_rss_bytes) < MIN_TRUSTED_PEAK_BYTES {
            return;
        }
        let now_ms = SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map(|elapsed| i64::try_from(elapsed.as_millis()).unwrap_or(i64::MAX))
            .unwrap_or(0);
        {
            let mut units = self.units.lock();
            let samples = units
                .get(unit_key)
                .map_or(0, |unit| unit.samples)
                .saturating_add(1);
            units.insert(
                unit_key.to_string(),
                UnitMemory {
                    peak_rss_bytes,
                    tree_peak_rss_bytes,
                    updated_ms: now_ms,
                    samples,
                },
            );
            prune_excess_units(&mut units);
        }
        let sent = self.tx.try_send(Command::Record {
            unit_key: unit_key.to_string(),
            peak_rss_bytes,
            tree_peak_rss_bytes,
            now_ms,
        });
        if sent.is_err() && self.dropped.fetch_add(1, Ordering::Relaxed) == 0 {
            eprintln!(
                "soldr-daemon: unit memory history: write queue full or closed; \
                 dropping persisted measurements (first dropped: {unit_key})"
            );
        }
    }

    /// How many measurements were not queued for persistence.
    pub fn dropped_writes(&self) -> u64 {
        self.dropped.load(Ordering::Relaxed)
    }

    /// Resolve once the warm load from the KV store has finished.
    pub async fn ready(&self) -> Result<(), String> {
        let mut loaded = self.loaded.clone();
        loaded
            .wait_for(|done| *done)
            .await
            .map(|_| ())
            .map_err(|_| "unit memory history task stopped before loading".to_string())
    }

    /// Resolve once every measurement recorded so far is flushed to the OS page
    /// cache (`PersistMode::Buffer`). Keeps the Fjall handle warm so SIGTERM
    /// fast flushes stay in the single-digit millisecond range.
    pub async fn flush(&self) -> Result<(), String> {
        let (reply, done) = oneshot::channel();
        self.tx
            .send(Command::Flush(reply))
            .await
            .map_err(|_| "unit memory history task stopped".to_string())?;
        done.await
            .map_err(|_| "unit memory history task dropped the flush".to_string())?
    }

    /// Flush buffered rows and close the underlying Fjall handle cleanly,
    /// releasing the directory lock before returning.
    pub async fn shutdown(&self) -> Result<(), String> {
        let (reply, done) = oneshot::channel();
        self.tx
            .send(Command::Shutdown(reply))
            .await
            .map_err(|_| "unit memory history task stopped".to_string())?;
        done.await
            .map_err(|_| "unit memory history task dropped the shutdown".to_string())?
    }
}

#[cfg(test)]
pub(crate) type WriteHook = Box<dyn FnMut() + Send>;

struct KvOwner {
    dir: PathBuf,
    store: Option<UnitMemoryKv>,
    writes_since_prune: u64,
    #[cfg(test)]
    write_hook: Option<WriteHook>,
}

impl KvOwner {
    fn new(dir: PathBuf) -> Self {
        Self {
            dir,
            store: None,
            writes_since_prune: 0,
            #[cfg(test)]
            write_hook: None,
        }
    }

    fn write_batch(
        &mut self,
        batch: &[(String, u64, u64, i64)],
        close_after: bool,
    ) -> Result<(), String> {
        #[cfg(test)]
        if let Some(hook) = self.write_hook.as_mut() {
            hook();
        }
        let result = if batch.is_empty() {
            if let Some(store) = self.store.as_ref() {
                store.persist_buffer().map_err(|err| err.to_string())
            } else {
                Ok(())
            }
        } else {
            let store = match self.store.as_ref() {
                Some(store) => store,
                None => {
                    let opened =
                        UnitMemoryKv::open_or_recover(&self.dir).map_err(|err| err.to_string())?;
                    self.store.insert(opened)
                }
            };
            let res = store.record_batch(batch).map_err(|err| err.to_string());
            if res.is_ok() {
                self.writes_since_prune =
                    self.writes_since_prune.saturating_add(batch.len() as u64);
                if self.writes_since_prune >= PRUNE_EVERY_WRITES {
                    self.writes_since_prune = 0;
                    if let Err(err) = store.prune_to_cap(MAX_STORED_UNITS) {
                        eprintln!("soldr-daemon: unit memory history: cap prune failed: {err}");
                    }
                }
            }
            res
        };
        if close_after || result.is_err() {
            self.store = None;
        }
        result
    }

    fn close(&mut self) {
        if let Some(store) = self.store.take() {
            let _ = store.persist_buffer();
        }
    }
}

async fn drain(
    owner: KvOwner,
    units: Arc<Mutex<HashMap<String, UnitMemory>>>,
    mut rx: mpsc::Receiver<Command>,
    loaded: watch::Sender<bool>,
    load_done: Arc<(Mutex<bool>, Condvar)>,
) {
    let signal = Arc::clone(&load_done);
    let (mut owner, load) = with_owner(owner, move |owner| {
        let stored = load_stored_into(owner);
        {
            let mut map = units.lock();
            merge_loaded(&mut map, stored);
        }
        signal_done(&signal);
    })
    .await;
    if let Err(error) = load {
        eprintln!("soldr-daemon: unit memory history: warm load task failed: {error}");
        signal_done(&load_done);
    }
    let _ = loaded.send(true);

    let mut pending = Vec::new();
    let mut shutting_down = false;
    while !shutting_down {
        let command = if owner.store.is_some() {
            match kernal_api::rt::tokio::time::timeout(WRITER_IDLE_CLOSE, rx.recv()).await {
                Ok(Some(cmd)) => cmd,
                Ok(None) => break,
                Err(_) => {
                    (owner, _) = with_owner(owner, KvOwner::close).await;
                    continue;
                }
            }
        } else {
            let Some(cmd) = rx.recv().await else {
                break;
            };
            cmd
        };

        let mut flushes = Vec::new();
        let mut next = Some(command);
        while let Some(command) = next.take() {
            match command {
                Command::Record {
                    unit_key,
                    peak_rss_bytes,
                    tree_peak_rss_bytes,
                    now_ms,
                } => pending.push((unit_key, peak_rss_bytes, tree_peak_rss_bytes, now_ms)),
                Command::Flush(reply) => flushes.push(reply),
                Command::Shutdown(reply) => {
                    shutting_down = true;
                    flushes.push(reply);
                }
            }
            if !shutting_down && pending.len() < MAX_BATCH_ROWS {
                next = rx.try_recv().ok();
            }
        }
        let close_after = shutting_down;
        let batch = std::mem::take(&mut pending);
        let (returned, result) =
            with_owner(owner, move |owner| owner.write_batch(&batch, close_after)).await;
        owner = returned;
        let result = result.and_then(|inner| inner);
        if let Err(error) = &result {
            eprintln!("soldr-daemon: unit memory history: write failed: {error}");
        }
        for reply in flushes {
            let _ = reply.send(result.clone());
        }
    }
    let _ = with_owner(owner, KvOwner::close).await;
}

/// Run one blocking store step, lending it the drain task's [`KvOwner`].
///
/// Ownership rather than a mutex: the writer is the only user of the store, and
/// a watched lock held across disk I/O makes the watchdog abort the daemon when
/// the disk stalls (soldr#5252). If the step panics the unwind drops the owner,
/// so a closed one for the same directory replaces it.
async fn with_owner<R: Send + 'static>(
    mut owner: KvOwner,
    step: impl FnOnce(&mut KvOwner) -> R + Send + 'static,
) -> (KvOwner, Result<R, String>) {
    let dir = owner.dir.clone();
    let joined = kernal_api::rt::tokio::task::spawn_blocking(move || {
        let result = step(&mut owner);
        (owner, result)
    })
    .await;
    match joined {
        Ok((owner, result)) => (owner, Ok(result)),
        Err(error) => (KvOwner::new(dir), Err(error.to_string())),
    }
}

fn signal_done(signal: &(Mutex<bool>, Condvar)) {
    *signal.0.lock() = true;
    signal.1.notify_all();
}

fn load_stored_into(owner: &mut KvOwner) -> Vec<(String, UnitMemory)> {
    let store = match UnitMemoryKv::open_or_recover(&owner.dir) {
        Ok(store) => store,
        Err(error) => {
            eprintln!("soldr-daemon: unit memory history: open failed: {error}");
            return Vec::new();
        }
    };
    let units = match store.load_recent(MAX_IN_MEMORY_UNITS) {
        Ok(units) => units,
        Err(error) => {
            eprintln!("soldr-daemon: unit memory history: warm load failed: {error}");
            Vec::new()
        }
    };
    owner.store = Some(store);
    units
}

#[cfg(test)]
#[path = "unit_memory_history_tests.rs"]
mod tests;
