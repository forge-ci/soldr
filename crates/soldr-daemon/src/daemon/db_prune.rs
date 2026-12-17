//! O(log N) binary-search + bounded chunked idle eventual purge for
//! `daemon_events` and `daemon_builds` (soldr#4703).
//!
//! Previously, `prune_events_older_than` loaded the entire `daemon_events`
//! table (4.23M rows / ~600 MiB) into a `Vec` in RAM, prost-decoded every row,
//! and deleted row-by-row inside one giant write transaction — and
//! `daemon_builds` had zero `DELETE` anywhere in the repo.
//!
//! This module replaces both with bounded, yield-aware idle chunks:
//!
//! * `daemon_events`: binary-searches the strictly monotonic `key` primary key
//!   (~22 single-row B-tree lookups for 4M rows) to find the `ts_ms < cutoff_ms`
//!   boundary, combines it with `max_key - max_rows`, and deletes in bounded
//!   sub-chunks capped at ≤5,000 rows and ≤50 ms per tick.
//! * `daemon_builds`: lazily backfills `started_at_ms` on legacy rows in
//!   bounded chunks, then deletes rows older than `cutoff_ms` and excess rows
//!   beyond `max_rows` (5,000) in `LIMIT 1000` chunks.

use std::time::{Duration, Instant};

use rusqlite::{params, OptionalExtension};

use crate::cache_lib::state_store::{open_db, BuildsDomain, DbPath, EventsDomain, StateDbHandle};
use crate::cache_lib::target_registry::RegistryError;
use crate::daemon::db::{decode_build_row, decode_event_row};

/// Default per-tick caps for `daemon_events` idle eventual purge (soldr#4703).
pub const DEFAULT_EVENT_PURGE_CHUNK: usize = 5_000;
/// Sub-chunk size inside one event tick so active compiles can preempt within
/// a few milliseconds instead of waiting for all 5,000 deletes.
pub const DEFAULT_EVENT_SUB_CHUNK: usize = 1_000;
/// Default per-tick cap for `daemon_builds` and `unit_memory_history`
/// (`LIMIT 1000` idle chunks, soldr#4703).
pub const DEFAULT_BUILD_PURGE_CHUNK: usize = 1_000;
/// Default per-tick wall-clock budget for idle SQLite purge ticks (soldr#4703).
pub const DEFAULT_IDLE_PURGE_BUDGET: Duration = Duration::from_millis(50);

/// Execution budget for one idle purge tick.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct PruneBudget {
    pub max_rows_per_tick: usize,
    pub sub_chunk_rows: usize,
    pub max_duration: Duration,
}

impl PruneBudget {
    pub const fn events_default() -> Self {
        Self {
            max_rows_per_tick: DEFAULT_EVENT_PURGE_CHUNK,
            sub_chunk_rows: DEFAULT_EVENT_SUB_CHUNK,
            max_duration: DEFAULT_IDLE_PURGE_BUDGET,
        }
    }

    pub const fn builds_default() -> Self {
        Self {
            max_rows_per_tick: DEFAULT_BUILD_PURGE_CHUNK,
            sub_chunk_rows: DEFAULT_BUILD_PURGE_CHUNK,
            max_duration: DEFAULT_IDLE_PURGE_BUDGET,
        }
    }

    pub const fn unit_memory_default() -> Self {
        Self {
            max_rows_per_tick: DEFAULT_BUILD_PURGE_CHUNK,
            sub_chunk_rows: DEFAULT_BUILD_PURGE_CHUNK,
            max_duration: DEFAULT_IDLE_PURGE_BUDGET,
        }
    }
}

/// Outcome of one bounded idle purge tick.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct PruneChunkReport {
    pub removed: u64,
    pub backfilled: u64,
    pub has_more: bool,
    pub yielded: bool,
    pub lookups: usize,
}

/// Binary-search the strictly monotonic `daemon_events.key` B-tree to find the
/// largest `key` in `[min_key, max_key]` whose decoded `Event.ts_ms < cutoff_ms`.
///
/// Performs at most `ceil(log2(max_key - min_key + 1)) + 1` single-row index
/// probes (~22 lookups for 4.23M rows) with O(1) memory.
pub fn binary_search_event_cutoff_key(
    db: &StateDbHandle<EventsDomain>,
    min_key: i64,
    max_key: i64,
    cutoff_ms: i64,
) -> Result<(Option<i64>, usize), RegistryError> {
    if min_key > max_key {
        return Ok((None, 0));
    }
    let mut stmt = db
        .prepare("SELECT key, value FROM daemon_events WHERE key >= ?1 ORDER BY key ASC LIMIT 1")?;
    let mut lo = min_key;
    let mut hi = max_key;
    let mut best: Option<i64> = None;
    let mut lookups: usize = 0;

    while lo <= hi {
        let span = (hi as i128 - lo as i128) / 2;
        let mid = (lo as i128 + span) as i64;
        lookups += 1;

        let found: Option<(i64, Vec<u8>)> = stmt
            .query_row(params![mid], |row| {
                Ok((row.get::<_, i64>(0)?, row.get::<_, Vec<u8>>(1)?))
            })
            .optional()?;

        let Some((actual_key, bytes)) = found else {
            // No rows exist at or above `mid`.
            match mid.checked_sub(1) {
                Some(next_hi) => hi = next_hi,
                None => break,
            }
            continue;
        };

        if actual_key > hi {
            // Every row in [mid, hi] is absent; restrict search below `mid`.
            match mid.checked_sub(1) {
                Some(next_hi) => hi = next_hi,
                None => break,
            }
            continue;
        }

        // Treat undecodable/corrupt rows as expired so they never wedge pruning.
        let is_old = decode_event_row(&bytes)
            .map(|event| event.ts_ms < cutoff_ms)
            .unwrap_or(true);
        if is_old {
            best = Some(actual_key);
            match actual_key.checked_add(1) {
                Some(next_lo) => lo = next_lo,
                None => break,
            }
        } else {
            match mid.checked_sub(1) {
                Some(next_hi) => hi = next_hi,
                None => break,
            }
        }
    }

    Ok((best, lookups))
}

/// Run one bounded idle purge tick on `daemon_events`.
///
/// Locates the effective `cutoff_key = max(age_cutoff_key, max_key - max_rows)`
/// in O(log N) lookups and deletes matching rows in sub-chunks until either
/// `budget.max_rows_per_tick`, `budget.max_duration`, `should_yield()`, or no
/// rows remain.
pub fn prune_events_chunk_in(
    db: &StateDbHandle<EventsDomain>,
    cutoff_ms: i64,
    max_rows: Option<u64>,
    budget: &PruneBudget,
    should_yield: &dyn Fn() -> bool,
) -> Result<PruneChunkReport, RegistryError> {
    if should_yield() {
        return Ok(PruneChunkReport {
            yielded: true,
            ..PruneChunkReport::default()
        });
    }
    let (min_key, max_key): (Option<i64>, Option<i64>) =
        db.query_row("SELECT MIN(key), MAX(key) FROM daemon_events", [], |row| {
            Ok((row.get(0)?, row.get(1)?))
        })?;
    let (Some(min_key), Some(max_key)) = (min_key, max_key) else {
        return Ok(PruneChunkReport::default());
    };

    let started = Instant::now();
    let (age_cutoff, lookups) = binary_search_event_cutoff_key(db, min_key, max_key, cutoff_ms)?;
    let cap_cutoff = max_rows.and_then(|cap| {
        let cap_i64 = i64::try_from(cap).unwrap_or(i64::MAX);
        let candidate = max_key.saturating_sub(cap_i64);
        (candidate >= min_key).then_some(candidate)
    });
    let cutoff_key = match (age_cutoff, cap_cutoff) {
        (Some(a), Some(b)) => a.max(b),
        (Some(a), None) => a,
        (None, Some(b)) => b,
        (None, None) => {
            return Ok(PruneChunkReport {
                lookups,
                ..PruneChunkReport::default()
            });
        }
    };
    if cutoff_key < min_key {
        return Ok(PruneChunkReport {
            lookups,
            ..PruneChunkReport::default()
        });
    }

    let max_per_tick = budget.max_rows_per_tick.max(1);
    let sub_chunk = budget.sub_chunk_rows.clamp(1, max_per_tick);
    let mut removed: u64 = 0;
    let mut yielded = false;

    while (removed as usize) < max_per_tick {
        if should_yield() {
            yielded = true;
            break;
        }
        if removed > 0 && started.elapsed() >= budget.max_duration {
            break;
        }
        let limit = (max_per_tick - removed as usize).min(sub_chunk) as i64;
        let deleted = crate::cache_lib::sqlite_open::retry_write_txn(
            db,
            crate::cache_lib::sqlite_open::DEFAULT_BUSY_TIMEOUT,
            |tx| {
                Ok(tx.execute(
                    "DELETE FROM daemon_events
                     WHERE key IN (
                         SELECT key FROM daemon_events WHERE key <= ?1 ORDER BY key ASC LIMIT ?2
                     )",
                    params![cutoff_key, limit],
                )? as u64)
            },
        )?;
        removed = removed.saturating_add(deleted);
        if deleted < limit as u64 {
            break;
        }
    }

    let has_more: bool = db.query_row(
        "SELECT EXISTS(SELECT 1 FROM daemon_events WHERE key <= ?1 LIMIT 1)",
        params![cutoff_key],
        |row| row.get::<_, i64>(0).map(|v| v != 0),
    )?;

    Ok(PruneChunkReport {
        removed,
        backfilled: 0,
        has_more,
        yielded,
        lookups,
    })
}

/// Convenience wrapper opening `db_path` once and running [`prune_events_chunk_in`].
pub fn prune_events_chunk(
    db_path: &DbPath<EventsDomain>,
    cutoff_ms: i64,
    max_rows: Option<u64>,
    budget: &PruneBudget,
    should_yield: &dyn Fn() -> bool,
) -> Result<PruneChunkReport, RegistryError> {
    let db = open_db(db_path)?;
    prune_events_chunk_in(&db, cutoff_ms, max_rows, budget, should_yield)
}

/// Backfill up to `limit` legacy `daemon_builds` rows whose `started_at_ms`
/// column is `NULL` by decoding `WireBuildRecord.started_at_ms`. Undecodable
/// corrupt rows are deleted so backfill always makes forward progress.
fn backfill_build_timestamps_chunk(
    db: &StateDbHandle<BuildsDomain>,
    limit: usize,
) -> Result<(u64, u64), RegistryError> {
    let rows: Vec<(i64, Vec<u8>)> = {
        let mut stmt = db
            .prepare("SELECT key, value FROM daemon_builds WHERE started_at_ms IS NULL LIMIT ?1")?;
        let iter = stmt.query_map(params![limit as i64], |row| {
            Ok((row.get::<_, i64>(0)?, row.get::<_, Vec<u8>>(1)?))
        })?;
        iter.collect::<Result<Vec<_>, _>>()?
    };
    if rows.is_empty() {
        return Ok((0, 0));
    }
    let (backfilled, deleted_corrupt) = crate::cache_lib::sqlite_open::retry_write_txn(
        db,
        crate::cache_lib::sqlite_open::DEFAULT_BUSY_TIMEOUT,
        |tx| {
            let mut backfilled = 0_u64;
            let mut deleted_corrupt = 0_u64;
            for (key, bytes) in &rows {
                match decode_build_row(bytes) {
                    Ok(record) => {
                        tx.execute(
                            "UPDATE daemon_builds SET started_at_ms = ?2 WHERE key = ?1",
                            params![key, record.started_at_ms],
                        )?;
                        backfilled = backfilled.saturating_add(1);
                    }
                    Err(_) => {
                        tx.execute("DELETE FROM daemon_builds WHERE key = ?1", params![key])?;
                        deleted_corrupt = deleted_corrupt.saturating_add(1);
                    }
                }
            }
            Ok((backfilled, deleted_corrupt))
        },
    )?;
    Ok((backfilled, deleted_corrupt))
}

fn delete_builds_before_cutoff(
    db: &StateDbHandle<BuildsDomain>,
    cutoff_ms: i64,
    limit: i64,
) -> Result<u64, RegistryError> {
    Ok(crate::cache_lib::sqlite_open::retry_write_txn(
        db,
        crate::cache_lib::sqlite_open::DEFAULT_BUSY_TIMEOUT,
        |tx| {
            Ok(tx.execute(
                "DELETE FROM daemon_builds
                 WHERE key IN (
                     SELECT key FROM daemon_builds
                     WHERE started_at_ms IS NOT NULL AND started_at_ms < ?1
                     ORDER BY started_at_ms ASC, key ASC
                     LIMIT ?2
                 )",
                params![cutoff_ms, limit],
            )? as u64)
        },
    )?)
}

fn delete_oldest_builds(
    db: &StateDbHandle<BuildsDomain>,
    limit: i64,
) -> Result<u64, RegistryError> {
    Ok(crate::cache_lib::sqlite_open::retry_write_txn(
        db,
        crate::cache_lib::sqlite_open::DEFAULT_BUSY_TIMEOUT,
        |tx| {
            Ok(tx.execute(
                "DELETE FROM daemon_builds
                 WHERE key IN (
                     SELECT key FROM daemon_builds
                     WHERE started_at_ms IS NOT NULL
                     ORDER BY started_at_ms ASC, key ASC
                     LIMIT ?1
                 )",
                params![limit],
            )? as u64)
        },
    )?)
}

/// Run one bounded idle purge tick on `daemon_builds` (soldr#4703).
///
/// Keeps at most `max_rows` newest builds (default 5,000) and drops builds
/// older than `cutoff_ms` (default 14 days), deleting in bounded `LIMIT 1000`
/// chunks while respecting `budget` and `should_yield`.
pub fn prune_builds_chunk_in(
    db: &StateDbHandle<BuildsDomain>,
    cutoff_ms: i64,
    max_rows: u64,
    budget: &PruneBudget,
    should_yield: &dyn Fn() -> bool,
) -> Result<PruneChunkReport, RegistryError> {
    if should_yield() {
        return Ok(PruneChunkReport {
            yielded: true,
            ..PruneChunkReport::default()
        });
    }
    let started = Instant::now();
    let max_per_tick = budget.max_rows_per_tick.max(1);
    let sub_chunk = budget.sub_chunk_rows.clamp(1, max_per_tick);

    let (backfilled, corrupt_deleted) = backfill_build_timestamps_chunk(db, sub_chunk)?;
    let mut removed = corrupt_deleted;
    let mut yielded = false;

    // Phase 1: age-based expiration (`started_at_ms < cutoff_ms`).
    while (removed as usize) < max_per_tick {
        if should_yield() {
            yielded = true;
            break;
        }
        if (removed > 0 || backfilled > 0) && started.elapsed() >= budget.max_duration {
            break;
        }
        let limit = (max_per_tick - removed as usize).min(sub_chunk) as i64;
        let deleted = delete_builds_before_cutoff(db, cutoff_ms, limit)?;
        removed = removed.saturating_add(deleted);
        if deleted < limit as u64 {
            break;
        }
    }

    // Phase 2: row-count cap (`COUNT(*) > max_rows`).
    let total_indexed: u64 = db
        .query_row(
            "SELECT COUNT(*) FROM daemon_builds WHERE started_at_ms IS NOT NULL",
            [],
            |row| row.get::<_, i64>(0),
        )?
        .max(0) as u64;
    if total_indexed > max_rows && !yielded && (removed as usize) < max_per_tick {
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
            let deleted = delete_oldest_builds(db, limit)?;
            removed = removed.saturating_add(deleted);
            excess = excess.saturating_sub(deleted);
            if deleted == 0 {
                break;
            }
        }
    }

    let has_nulls: bool = db.query_row(
        "SELECT EXISTS(SELECT 1 FROM daemon_builds WHERE started_at_ms IS NULL LIMIT 1)",
        [],
        |row| row.get::<_, i64>(0).map(|v| v != 0),
    )?;
    let has_old: bool = db.query_row(
        "SELECT EXISTS(SELECT 1 FROM daemon_builds WHERE started_at_ms IS NOT NULL AND started_at_ms < ?1 LIMIT 1)",
        params![cutoff_ms],
        |row| row.get::<_, i64>(0).map(|v| v != 0),
    )?;
    let total_after: u64 = db
        .query_row("SELECT COUNT(*) FROM daemon_builds", [], |row| {
            row.get::<_, i64>(0)
        })?
        .max(0) as u64;

    Ok(PruneChunkReport {
        removed,
        backfilled,
        has_more: has_nulls || has_old || total_after > max_rows,
        yielded,
        lookups: 0,
    })
}

/// Convenience wrapper opening `db_path` once and running [`prune_builds_chunk_in`].
pub fn prune_builds_chunk(
    db_path: &DbPath<BuildsDomain>,
    cutoff_ms: i64,
    max_rows: u64,
    budget: &PruneBudget,
    should_yield: &dyn Fn() -> bool,
) -> Result<PruneChunkReport, RegistryError> {
    let db = open_db(db_path)?;
    prune_builds_chunk_in(&db, cutoff_ms, max_rows, budget, should_yield)
}

#[cfg(test)]
#[path = "db_prune_tests.rs"]
mod tests;
