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
//! Rows live in the shared `state.sqlite3` table `unit_memory_history` as
//! `[0x01][prost WireUnitMemory]`, like every other persisted row.

use crate::platform::sync::Condvar;
use std::collections::HashMap;
use std::path::PathBuf;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Arc;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use kernal_api::rt::tokio::sync::{mpsc, oneshot, watch};
use rusqlite::{params, Connection, OptionalExtension};

use crate::cache_lib::target_registry::RegistryError;
use crate::core::wire::{prost_tagged_bytes, proto::WireUnitMemory, REDB_TAG_PROST};
use crate::platform::sync::Mutex;
use prost::Message;

/// One unit's last measured peak memory.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct UnitMemory {
    pub peak_rss_bytes: u64,
    pub tree_peak_rss_bytes: u64,
    pub updated_ms: i64,
    /// How many measurements have replaced this row.
    pub samples: u64,
}

fn invalid_data(message: impl Into<Box<dyn std::error::Error + Send + Sync>>) -> RegistryError {
    RegistryError::Io(std::io::Error::new(
        std::io::ErrorKind::InvalidData,
        message,
    ))
}

fn decode(bytes: &[u8]) -> Result<UnitMemory, RegistryError> {
    let Some((&REDB_TAG_PROST, body)) = bytes.split_first() else {
        return Err(invalid_data(
            "unit_memory_history row is not a tagged prost row",
        ));
    };
    let wire = WireUnitMemory::decode(body).map_err(invalid_data)?;
    Ok(UnitMemory {
        peak_rss_bytes: wire.peak_rss_bytes,
        tree_peak_rss_bytes: wire.tree_peak_rss_bytes,
        updated_ms: wire.updated_ms,
        samples: wire.samples,
    })
}

/// The unit's last measured peak, or `None` when it has never been measured.
pub fn lookup_in(db: &Connection, unit_key: &str) -> Result<Option<UnitMemory>, RegistryError> {
    let row: Option<Vec<u8>> = db
        .query_row(
            "SELECT value FROM unit_memory_history WHERE key = ?1",
            params![unit_key],
            |row| row.get(0),
        )
        .optional()?;
    row.as_deref().map(decode).transpose()
}

/// Record a new measurement for `unit_key`. The latest measurement replaces
/// the stored peaks, so a unit that got cheaper is not held to an old figure;
/// `samples` counts how many measurements the row has seen.
pub fn record_in(
    db: &Connection,
    unit_key: &str,
    peak_rss_bytes: u64,
    tree_peak_rss_bytes: u64,
    now_ms: i64,
) -> Result<(), RegistryError> {
    // SQLite errors propagate. An undecodable existing row counts as "no prior
    // samples" so a fresh valid row overwrites it (soldr#3646).
    let existing: Option<Vec<u8>> = db
        .query_row(
            "SELECT value FROM unit_memory_history WHERE key = ?1",
            params![unit_key],
            |row| row.get(0),
        )
        .optional()?;
    let samples = existing
        .as_deref()
        .map(decode)
        .and_then(Result::ok)
        .map_or(0, |unit| unit.samples)
        .saturating_add(1);
    let bytes = prost_tagged_bytes(&WireUnitMemory {
        peak_rss_bytes,
        tree_peak_rss_bytes,
        updated_ms: now_ms,
        samples,
    });
    db.execute(
        "INSERT INTO unit_memory_history(key, value, updated_ms) VALUES(?1, ?2, ?3)
         ON CONFLICT(key) DO UPDATE SET value = excluded.value, updated_ms = excluded.updated_ms",
        params![unit_key, bytes, now_ms],
    )?;
    Ok(())
}

/// Every recorded unit, for tests and explicit full inspection.
pub fn load_all_in(db: &Connection) -> Result<Vec<(String, UnitMemory)>, RegistryError> {
    let mut statement = db.prepare("SELECT key, value FROM unit_memory_history")?;
    let rows = statement.query_map([], |row| {
        Ok((row.get::<_, String>(0)?, row.get::<_, Vec<u8>>(1)?))
    })?;
    let mut units = Vec::new();
    for row in rows {
        let (key, bytes) = row?;
        match decode(&bytes) {
            Ok(unit) => units.push((key, unit)),
            Err(error) => eprintln!(
                "soldr-daemon: unit memory history: skipping undecodable row {key:?}: {error}"
            ),
        }
    }
    Ok(units)
}

/// Load at most `limit` most recently updated units using the
/// `unit_memory_history_by_updated` index so daemon startup never reads or
/// decodes 200K+ stale rows (soldr#4703).
pub fn load_recent_in(
    db: &Connection,
    limit: usize,
) -> Result<Vec<(String, UnitMemory)>, RegistryError> {
    let mut statement =
        db.prepare("SELECT key, value FROM unit_memory_history ORDER BY updated_ms DESC LIMIT ?1")?;
    let rows = statement.query_map(params![limit as i64], |row| {
        Ok((row.get::<_, String>(0)?, row.get::<_, Vec<u8>>(1)?))
    })?;
    let mut units = Vec::new();
    for row in rows {
        let (key, bytes) = row?;
        match decode(&bytes) {
            Ok(unit) => units.push((key, unit)),
            Err(error) => eprintln!(
                "soldr-daemon: unit memory history: skipping undecodable row {key:?}: {error}"
            ),
        }
    }
    Ok(units)
}

/// Backfill `updated_ms` on up to `limit` legacy rows where `updated_ms IS NULL`.
fn backfill_updated_ms_chunk(db: &Connection, limit: usize) -> Result<(u64, u64), RegistryError> {
    let rows: Vec<(String, Vec<u8>)> = {
        let mut stmt = db.prepare(
            "SELECT key, value FROM unit_memory_history WHERE updated_ms IS NULL LIMIT ?1",
        )?;
        let iter = stmt.query_map(params![limit as i64], |row| {
            Ok((row.get::<_, String>(0)?, row.get::<_, Vec<u8>>(1)?))
        })?;
        iter.collect::<Result<Vec<_>, _>>()?
    };
    if rows.is_empty() {
        return Ok((0, 0));
    }
    let tx = db.unchecked_transaction()?;
    let mut backfilled = 0_u64;
    let mut deleted_corrupt = 0_u64;
    for (key, bytes) in &rows {
        match decode(bytes) {
            Ok(unit) => {
                tx.execute(
                    "UPDATE unit_memory_history SET updated_ms = ?2 WHERE key = ?1",
                    params![key, unit.updated_ms],
                )?;
                backfilled = backfilled.saturating_add(1);
            }
            Err(_) => {
                tx.execute(
                    "DELETE FROM unit_memory_history WHERE key = ?1",
                    params![key],
                )?;
                deleted_corrupt = deleted_corrupt.saturating_add(1);
            }
        }
    }
    tx.commit()?;
    Ok((backfilled, deleted_corrupt))
}

/// Run one bounded idle purge tick on `unit_memory_history` (soldr#4703).
///
/// Lazily backfills `updated_ms` on legacy rows in bounded chunks, then deletes
/// oldest rows exceeding `max_rows` (default [`MAX_STORED_UNITS`] = 16,384)
/// in `LIMIT 1000` chunks while honoring `budget` and `should_yield`.
pub fn prune_unit_memory_chunk_in(
    db: &Connection,
    max_rows: u64,
    budget: &crate::daemon::db_prune::PruneBudget,
    should_yield: &dyn Fn() -> bool,
) -> Result<crate::daemon::db_prune::PruneChunkReport, RegistryError> {
    if should_yield() {
        return Ok(crate::daemon::db_prune::PruneChunkReport {
            yielded: true,
            ..Default::default()
        });
    }
    let started = std::time::Instant::now();
    let max_per_tick = budget.max_rows_per_tick.max(1);
    let sub_chunk = budget.sub_chunk_rows.clamp(1, max_per_tick);

    let (backfilled, corrupt_deleted) = backfill_updated_ms_chunk(db, sub_chunk)?;
    let mut removed = corrupt_deleted;
    let mut yielded = false;

    let total_indexed: u64 = db
        .query_row(
            "SELECT COUNT(*) FROM unit_memory_history WHERE updated_ms IS NOT NULL",
            [],
            |row| row.get::<_, i64>(0),
        )?
        .max(0) as u64;

    if total_indexed > max_rows && (removed as usize) < max_per_tick {
        let mut excess = total_indexed - max_rows;
        while excess > 0 && (removed as usize) < max_per_tick {
            if should_yield() {
                yielded = true;
                break;
            }
            if (removed > 0 || backfilled > 0) && started.elapsed() >= budget.max_duration {
                break;
            }
            let remaining_budget = (max_per_tick - removed as usize) as u64;
            let limit = excess.min(remaining_budget).min(sub_chunk as u64) as i64;
            let tx = db.unchecked_transaction()?;
            let deleted = tx.execute(
                "DELETE FROM unit_memory_history
                 WHERE key IN (
                     SELECT key FROM unit_memory_history
                     WHERE updated_ms IS NOT NULL
                     ORDER BY updated_ms ASC, key ASC
                     LIMIT ?1
                 )",
                params![limit],
            )? as u64;
            tx.commit()?;
            removed = removed.saturating_add(deleted);
            excess = excess.saturating_sub(deleted);
            if deleted == 0 {
                break;
            }
        }
    }

    let has_nulls: bool = db.query_row(
        "SELECT EXISTS(SELECT 1 FROM unit_memory_history WHERE updated_ms IS NULL LIMIT 1)",
        [],
        |row| row.get::<_, i64>(0).map(|v| v != 0),
    )?;
    let total_after: u64 = db
        .query_row("SELECT COUNT(*) FROM unit_memory_history", [], |row| {
            row.get::<_, i64>(0)
        })?
        .max(0) as u64;

    Ok(crate::daemon::db_prune::PruneChunkReport {
        removed,
        backfilled,
        has_more: has_nulls || total_after > max_rows,
        yielded,
        lookups: 0,
    })
}

/// Convenience wrapper opening `db_path` once and running
/// [`prune_unit_memory_chunk_in`].
pub fn prune_unit_memory_chunk(
    db_path: &std::path::Path,
    max_rows: u64,
    budget: &crate::daemon::db_prune::PruneBudget,
    should_yield: &dyn Fn() -> bool,
) -> Result<crate::daemon::db_prune::PruneChunkReport, RegistryError> {
    let db = crate::cache_lib::state_store::open_state_db(db_path)?;
    prune_unit_memory_chunk_in(&db, max_rows, budget, should_yield)
}

/// Upper bound on persisted rows kept in `unit_memory_history`
/// (`2 × MAX_IN_MEMORY_UNITS`, soldr#4703).
pub const MAX_STORED_UNITS: u64 = crate::cache_lib::gc_policy::UNIT_MEMORY_HISTORY_MAX_ROWS;

/// Bounded so a stalled disk cannot grow memory without limit; a full channel
/// drops the write, never the compile. The in-memory map still has the value.
const CHANNEL_CAPACITY: usize = 1024;

/// Most rows written in one SQLite transaction batch.
const MAX_BATCH_ROWS: usize = 256;

/// Upper bound on in-memory history entries kept resident in the daemon
/// (soldr#4519 P1.1). Older entries are evicted by `updated_ms` so long-lived
/// daemons cannot grow this map without limit.
pub const MAX_IN_MEMORY_UNITS: usize = 8192;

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
}

/// The daemon's live view of [`unit_memory_history`](self).
///
/// Admission reads [`UnitMemoryHistory::lookup`] on the compile path, so it
/// never touches SQLite: lookups answer from an in-memory map that
/// [`UnitMemoryHistory::record`] updates immediately. One background task owns
/// the database. It warms the map from the table at start, then writes
/// recorded measurements in batches through `spawn_blocking`, the same shape
/// as the event batcher (soldr#980).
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
    /// Start the owner task. Must be called inside a tokio runtime.
    pub fn start(db_path: PathBuf) -> Self {
        let units = Arc::new(Mutex::new(HashMap::new()));
        let (tx, rx) = mpsc::channel(CHANNEL_CAPACITY);
        let (loaded_tx, loaded) = watch::channel(false);
        let load_done = Arc::new((Mutex::new(false), Condvar::new()));
        kernal_api::rt::tokio::spawn(drain(
            db_path,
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

    /// Resolve once the warm load from the table has finished.
    pub async fn ready(&self) -> Result<(), String> {
        let mut loaded = self.loaded.clone();
        loaded
            .wait_for(|done| *done)
            .await
            .map(|_| ())
            .map_err(|_| "unit memory history task stopped before loading".to_string())
    }

    /// Resolve once every measurement recorded so far is on disk.
    pub async fn flush(&self) -> Result<(), String> {
        let (reply, done) = oneshot::channel();
        self.tx
            .send(Command::Flush(reply))
            .await
            .map_err(|_| "unit memory history task stopped".to_string())?;
        done.await
            .map_err(|_| "unit memory history task dropped the flush".to_string())?
    }
}

async fn drain(
    db_path: PathBuf,
    units: Arc<Mutex<HashMap<String, UnitMemory>>>,
    mut rx: mpsc::Receiver<Command>,
    loaded: watch::Sender<bool>,
    load_done: Arc<(Mutex<bool>, Condvar)>,
) {
    let load_path = db_path.clone();
    let signal = Arc::clone(&load_done);
    let load = kernal_api::rt::tokio::task::spawn_blocking(move || {
        let stored = load_stored(&load_path);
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
    while let Some(command) = rx.recv().await {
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
            }
            if pending.len() < MAX_BATCH_ROWS {
                next = rx.try_recv().ok();
            }
        }
        let result = write_batch(db_path.clone(), std::mem::take(&mut pending)).await;
        if let Err(error) = &result {
            eprintln!("soldr-daemon: unit memory history: write failed: {error}");
        }
        for reply in flushes {
            let _ = reply.send(result.clone());
        }
    }
}

fn signal_done(signal: &(Mutex<bool>, Condvar)) {
    *signal.0.lock() = true;
    signal.1.notify_all();
}

fn load_stored(load_path: &std::path::Path) -> Vec<(String, UnitMemory)> {
    // soldr#4684: on a fresh cache root there is no stored history to load;
    // avoid opening and creating `state.sqlite3` in parallel with startup
    // `TargetRegistry::open`.
    if !load_path.exists() {
        return Vec::new();
    }
    let db = match crate::cache_lib::state_store::open_state_db(load_path) {
        Ok(db) => db,
        Err(error) => {
            eprintln!("soldr-daemon: unit memory history: open failed: {error}");
            return Vec::new();
        }
    };
    match load_recent_in(&db, MAX_IN_MEMORY_UNITS) {
        Ok(units) => units,
        Err(error) => {
            eprintln!("soldr-daemon: unit memory history: warm load failed: {error}");
            Vec::new()
        }
    }
}

async fn write_batch(db_path: PathBuf, batch: Vec<(String, u64, u64, i64)>) -> Result<(), String> {
    if batch.is_empty() {
        return Ok(());
    }
    kernal_api::rt::tokio::task::spawn_blocking(move || {
        let db = crate::cache_lib::state_store::open_state_db(&db_path)
            .map_err(|error| error.to_string())?;
        // soldr#3288/#3290: this used to be up to MAX_BATCH_ROWS (256)
        // separate autocommit writes, each one a commit that could
        // invalidate another connection's WAL snapshot mid-read — the
        // likely antagonist behind #3288's `event_batcher` failure, since
        // this fires on every compile response with several concurrent
        // compile streams feeding it. One transaction means one commit for
        // the whole batch, and it also fixes a latent partial-write: a
        // `record_in` error used to return early with earlier rows in the
        // batch already committed.
        let describe =
            |error: rusqlite::Error| crate::cache_lib::state_store::describe_sqlite_error(&error);
        let tx = db.unchecked_transaction().map_err(describe)?;
        for (unit_key, peak, tree_peak, now_ms) in batch {
            record_in(&tx, &unit_key, peak, tree_peak, now_ms)
                .map_err(|error| error.to_string())?;
        }
        tx.commit().map_err(describe)?;
        Ok(())
    })
    .await
    .map_err(|error| error.to_string())?
}

#[cfg(test)]
#[path = "unit_memory_history_tests.rs"]
mod tests;
