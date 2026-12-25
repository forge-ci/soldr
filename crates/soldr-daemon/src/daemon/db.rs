//! Daemon-side state tables for build session correlation, stored in the
//! split SQLite databases `~/.soldr/builds.sqlite3` and
//! `~/.soldr/events.sqlite3`.
//!
//! ## Open once, not once per operation (soldr#2224)
//!
//! Every public entry point comes in two shapes:
//!
//! * `foo(db_path, ..)` — opens the database, runs one operation, drops
//!   the handle. Convenient, and correct for a caller that does exactly
//!   one thing.
//! * [`foo_in(&db, ..)`](get_build_in) — runs against a handle the caller
//!   already owns.
//!
//! A caller performing several operations back to back should still open
//! one [`StateDbHandle`] via [`open_handle`] and use the `_in` variants —
//! not for lock hygiene anymore (SQLite WAL replaced redb's exclusive
//! whole-file lock, the cause of the soldr#2223 lock storm), but because
//! one connection open per logical operation is simply cheaper.
//!
//! Tables across the split daemon SQLite databases:
//! - `builds.sqlite3` / `daemon_builds` : u64 session_id → tagged-byte BuildRecord
//! - `events.sqlite3` / `daemon_events` : u64 event_id   → tagged-byte Event
//! - `events.sqlite3` / `daemon_meta`   : `&str` key     → u64 (next event id, ...)
//!
//! `u64` ids are stored bit-cast as SQLite `INTEGER` (i64); only equality
//! is used on them, which the bit-cast preserves.
//!
//! ## Serialization (issue #603)
//!
//! Every value in every table is `[0x01][prost body]` — no other shape is
//! accepted. The encoding survived the redb→SQLite engine swap verbatim;
//! the pre-#580 bincode-row sweep is gone because a legacy redb file is
//! deleted whole by `state_store` on first SQLite open.

use crate::cache_lib::state_store::{open_db, BuildsDomain, DbPath, EventsDomain, StateDbHandle};
use crate::cache_lib::target_registry::RegistryError;
use crate::daemon::protocol::{BuildRecord, WireDecodeError};
use crate::daemon::wire::{self, prost_tagged_bytes, REDB_TAG_PROST};
use prost::Message;
use rusqlite::{params, OptionalExtension};

fn wire_err(e: WireDecodeError) -> RegistryError {
    RegistryError::Io(std::io::Error::new(std::io::ErrorKind::InvalidData, e))
}

fn prost_decode_err(e: prost::DecodeError) -> RegistryError {
    RegistryError::Io(std::io::Error::new(std::io::ErrorKind::InvalidData, e))
}

const META_NEXT_EVENT_ID: &str = "next_event_id";

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum EventKind {
    SessionStart,
    SessionEnd,
    CompileStart,
    CompileEnd,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Event {
    pub ts_ms: i64,
    pub session_id: Option<u64>,
    pub kind: EventKind,
    pub crate_name: Option<String>,
    pub duration_us: Option<u64>,
    pub target_dir: Option<String>,
    pub exit_code: Option<i32>,
}

fn open_builds(path: &DbPath<BuildsDomain>) -> Result<StateDbHandle<BuildsDomain>, RegistryError> {
    Ok(open_db(path)?)
}

fn open_events(path: &DbPath<EventsDomain>) -> Result<StateDbHandle<EventsDomain>, RegistryError> {
    Ok(open_db(path)?)
}

/// Public [`open_builds`]: acquire the build-record database **once** for a
/// caller that is about to run several build operations through the `_in`
/// variants (soldr#2224).
pub fn open_handle(
    db_path: &DbPath<BuildsDomain>,
) -> Result<StateDbHandle<BuildsDomain>, RegistryError> {
    open_builds(db_path)
}

/// Public [`open_events`]: acquire the compile-event database **once** for a
/// caller performing event operations through the `_in` variants.
pub fn open_events_handle(
    db_path: &DbPath<EventsDomain>,
) -> Result<StateDbHandle<EventsDomain>, RegistryError> {
    open_events(db_path)
}

/// Open + initialize the build-record store (`builds.sqlite3`).
pub fn ensure_builds_initialized(db_path: &DbPath<BuildsDomain>) -> Result<(), RegistryError> {
    let _db = open_builds(db_path)?;
    Ok(())
}

/// Open + initialize the compile-event store (`events.sqlite3`).
pub fn ensure_events_initialized(db_path: &DbPath<EventsDomain>) -> Result<(), RegistryError> {
    let _db = open_events(db_path)?;
    Ok(())
}

/// Legacy alias initializing `builds.sqlite3`.
pub fn ensure_initialized(db_path: &DbPath<BuildsDomain>) -> Result<(), RegistryError> {
    ensure_builds_initialized(db_path)
}

/// Append one event using a handle the caller already owns (soldr#2224,
/// soldr#5083, soldr#5130). Allocates the next event ID and inserts the event
/// in one retried `BEGIN IMMEDIATE` transaction.
///
/// Requires a [`StateDbHandle<EventsDomain>`]; passing a builds handle fails to
/// compile:
///
/// Enforced by `soldr-daemon/tests/daemon_integration/compile_boundaries.rs`.
///
/// ```compile_fail
/// use soldr_cache::cache_lib::state_store::open_builds_db_in_memory;
/// use soldr_daemon::daemon::db::{append_event_in, Event, EventKind};
///
/// fn wrong_handle() {
///     let builds = open_builds_db_in_memory().unwrap();
///     let event = Event {
///         ts_ms: 1,
///         session_id: None,
///         kind: EventKind::SessionStart,
///         crate_name: None,
///         duration_us: None,
///         target_dir: None,
///         exit_code: None,
///     };
///     let _ = append_event_in(&builds, &event);
/// }
/// ```
pub fn append_event_in(
    db: &StateDbHandle<EventsDomain>,
    event: &Event,
) -> Result<(), RegistryError> {
    let bytes = prost_tagged_bytes(&wire::event_to_wire(event));
    let session_col = event_session_column(event);
    crate::cache_lib::sqlite_open::retry_write_txn(
        db,
        crate::cache_lib::sqlite_open::DEFAULT_BUSY_TIMEOUT,
        |tx| {
            let current: i64 = tx
                .query_row(
                    "SELECT value FROM daemon_meta WHERE key = ?1",
                    params![META_NEXT_EVENT_ID],
                    |row| row.get(0),
                )
                .optional()?
                .unwrap_or(1);
            let next = (current as u64).saturating_add(1);
            tx.execute(
                "INSERT INTO daemon_meta(key, value) VALUES(?1, ?2)
                 ON CONFLICT(key) DO UPDATE SET value = excluded.value",
                params![META_NEXT_EVENT_ID, next as i64],
            )?;
            tx.execute(
                "INSERT INTO daemon_events(key, value, session_id) VALUES(?1, ?2, ?3)
                 ON CONFLICT(key) DO UPDATE SET value = excluded.value, session_id = excluded.session_id",
                params![current, bytes, session_col],
            )?;
            Ok(())
        },
    )?;
    Ok(())
}

pub fn append_event(db_path: &DbPath<EventsDomain>, event: &Event) -> Result<(), RegistryError> {
    let db = open_events(db_path)?;
    append_event_in(&db, event)
}

/// Insert-or-replace a build record using a caller-owned handle (soldr#2224).
pub fn upsert_build_in(
    db: &StateDbHandle<BuildsDomain>,
    record: &BuildRecord,
) -> Result<(), RegistryError> {
    let bytes = prost_tagged_bytes(&wire::build_record_to_wire(record));
    crate::cache_lib::sqlite_open::retry_write_txn(
        db,
        crate::cache_lib::sqlite_open::DEFAULT_BUSY_TIMEOUT,
        |tx| {
            tx.execute(
                "INSERT INTO daemon_builds(key, value, started_at_ms) VALUES(?1, ?2, ?3)
                 ON CONFLICT(key) DO UPDATE SET value = excluded.value, started_at_ms = excluded.started_at_ms",
                params![record.session_id as i64, bytes, record.started_at_ms],
            )?;
            Ok(())
        },
    )?;
    Ok(())
}

pub fn upsert_build(
    db_path: &DbPath<BuildsDomain>,
    record: &BuildRecord,
) -> Result<(), RegistryError> {
    let db = open_builds(db_path)?;
    upsert_build_in(&db, record)
}

/// Read one build record using a caller-owned handle (soldr#2224).
pub fn get_build_in(
    db: &StateDbHandle<BuildsDomain>,
    session_id: u64,
) -> Result<Option<BuildRecord>, RegistryError> {
    let row: Option<Vec<u8>> = db
        .query_row(
            "SELECT value FROM daemon_builds WHERE key = ?1",
            params![session_id as i64],
            |row| row.get(0),
        )
        .optional()?;
    match row {
        Some(bytes) => decode_build_row(&bytes).map(Some),
        None => Ok(None),
    }
}

pub fn get_build(
    db_path: &DbPath<BuildsDomain>,
    session_id: u64,
) -> Result<Option<BuildRecord>, RegistryError> {
    let db = open_builds(db_path)?;
    get_build_in(&db, session_id)
}

/// Every `(session_id, value)` build row, raw.
fn raw_build_rows(db: &StateDbHandle<BuildsDomain>) -> Result<Vec<(i64, Vec<u8>)>, RegistryError> {
    let mut statement = db.prepare("SELECT key, value FROM daemon_builds")?;
    let rows = statement
        .query_map([], |row| Ok((row.get(0)?, row.get::<_, Vec<u8>>(1)?)))?
        .collect::<Result<Vec<_>, _>>()?;
    Ok(rows)
}

/// Every `(event_id, value)` event row, raw.
/// `daemon_events.session_id` for an event without a session (soldr#4354).
/// `NULL` is reserved for "not indexed yet".
const NO_SESSION: i64 = i64::MIN;

/// The indexed `daemon_events.session_id` value for `event` (soldr#4354).
pub(crate) fn event_session_column(event: &Event) -> i64 {
    event.session_id.map_or(NO_SESSION, |id| id as i64)
}

/// Rows that may belong to `session_id`: its indexed rows plus any row not
/// indexed yet. Callers still filter on the decoded event.
fn session_event_rows(
    db: &StateDbHandle<EventsDomain>,
    session_id: u64,
) -> Result<Vec<(i64, Vec<u8>)>, RegistryError> {
    let mut statement = db.prepare(
        "SELECT key, value FROM daemon_events
         WHERE session_id = ?1 OR session_id IS NULL ORDER BY key",
    )?;
    let rows = statement
        .query_map(params![session_id as i64], |row| {
            Ok((row.get(0)?, row.get::<_, Vec<u8>>(1)?))
        })?
        .collect::<Result<Vec<_>, _>>()?;
    Ok(rows)
}

/// Index rows written before `daemon_events.session_id` existed, or by an
/// older binary (soldr#4354). Works in short chunks so writers are never
/// held off for long. Returns the number of rows indexed.
pub fn backfill_event_sessions(db_path: &DbPath<EventsDomain>) -> Result<u64, RegistryError> {
    const CHUNK: i64 = 20_000;
    let db = open_events(db_path)?;
    let mut indexed = 0;
    loop {
        let rows: Vec<(i64, Vec<u8>)> = {
            let mut statement = db.prepare(
                "SELECT key, value FROM daemon_events WHERE session_id IS NULL LIMIT ?1",
            )?;
            let rows = statement
                .query_map(params![CHUNK], |row| {
                    Ok((row.get(0)?, row.get::<_, Vec<u8>>(1)?))
                })?
                .collect::<Result<Vec<_>, _>>()?;
            rows
        };
        if rows.is_empty() {
            return Ok(indexed);
        }
        crate::cache_lib::sqlite_open::retry_write_txn(
            &db,
            crate::cache_lib::sqlite_open::DEFAULT_BUSY_TIMEOUT,
            |tx| {
                for (key, bytes) in &rows {
                    // An undecodable row can never match a session; index it so the
                    // backfill makes progress.
                    let session = decode_event_row(bytes)
                        .map(|event| event_session_column(&event))
                        .unwrap_or(NO_SESSION);
                    tx.execute(
                        "UPDATE daemon_events SET session_id = ?2 WHERE key = ?1",
                        params![key, session],
                    )?;
                }
                Ok(())
            },
        )?;
        indexed += rows.len() as u64;
    }
}

/// Clear archive payload paths after history retention removes the matching
/// session directory.  Build timing/cache metadata remains queryable; readers
/// see `None` instead of a dangling path (#1763).
pub fn mark_archives_unavailable(
    db_path: &DbPath<BuildsDomain>,
    session_ids: &[u64],
) -> Result<u64, RegistryError> {
    if session_ids.is_empty() {
        return Ok(0);
    }
    mark_archives_unavailable_in(&open_builds(db_path)?, session_ids)
}

/// [`mark_archives_unavailable`] on a caller-owned handle, so a sweep that
/// clears archives one session at a time keeps one connection (soldr#5148).
pub fn mark_archives_unavailable_in(
    db: &StateDbHandle<BuildsDomain>,
    session_ids: &[u64],
) -> Result<u64, RegistryError> {
    if session_ids.is_empty() {
        return Ok(0);
    }
    let ids: Vec<u64> = session_ids
        .iter()
        .copied()
        .collect::<std::collections::HashSet<_>>()
        .into_iter()
        .collect();
    let mut decode_err: Option<RegistryError> = None;
    let updated = crate::cache_lib::sqlite_open::retry_write_txn(
        db,
        crate::cache_lib::sqlite_open::DEFAULT_BUSY_TIMEOUT,
        |tx| {
            let mut updated = 0_u64;
            for &id in &ids {
                let row: Option<Vec<u8>> = tx
                    .query_row(
                        "SELECT value FROM daemon_builds WHERE key = ?1",
                        params![id as i64],
                        |row| row.get(0),
                    )
                    .optional()?;
                let Some(bytes) = row else {
                    continue;
                };
                let mut record = match decode_build_row(&bytes) {
                    Ok(rec) => rec,
                    Err(err) => {
                        decode_err = Some(err);
                        return Ok(0);
                    }
                };
                let Some(paths) = record.log_paths.as_mut() else {
                    continue;
                };
                paths.archived_session_log_path = None;
                paths.archived_journal_path = None;
                paths.archived_session_stats_path = None;
                paths.archived_compile_journal_path = None;
                let bytes = prost_tagged_bytes(&wire::build_record_to_wire(&record));
                tx.execute(
                    "UPDATE daemon_builds SET value = ?2, started_at_ms = ?3 WHERE key = ?1",
                    params![id as i64, bytes, record.started_at_ms],
                )?;
                updated += 1;
            }
            Ok(updated)
        },
    )?;
    if let Some(err) = decode_err {
        return Err(err);
    }
    Ok(updated)
}

/// Clear only the stale fixed-name zccache session artifacts from completed
/// history rows. Build-scoped stats and compile-journal archives remain
/// available (#1827).
pub fn clear_legacy_archive_paths(
    db_path: &DbPath<BuildsDomain>,
    session_ids: &[u64],
) -> Result<u64, RegistryError> {
    if session_ids.is_empty() {
        return Ok(0);
    }
    let db = open_builds(db_path)?;
    let ids: Vec<u64> = session_ids
        .iter()
        .copied()
        .collect::<std::collections::HashSet<_>>()
        .into_iter()
        .collect();
    let mut decode_err: Option<RegistryError> = None;
    let updated = crate::cache_lib::sqlite_open::retry_write_txn(
        &db,
        crate::cache_lib::sqlite_open::DEFAULT_BUSY_TIMEOUT,
        |tx| {
            let mut updated = 0_u64;
            for &id in &ids {
                let row: Option<Vec<u8>> = tx
                    .query_row(
                        "SELECT value FROM daemon_builds WHERE key = ?1",
                        params![id as i64],
                        |row| row.get(0),
                    )
                    .optional()?;
                let Some(bytes) = row else {
                    continue;
                };
                let mut record = match decode_build_row(&bytes) {
                    Ok(rec) => rec,
                    Err(err) => {
                        decode_err = Some(err);
                        return Ok(0);
                    }
                };
                let Some(paths) = record.log_paths.as_mut() else {
                    continue;
                };
                if paths.archived_session_log_path.is_none()
                    && paths.archived_journal_path.is_none()
                    && paths.session_log_path.is_none()
                    && paths.journal_path.is_none()
                {
                    continue;
                }
                paths.session_log_path = None;
                paths.journal_path = None;
                paths.archived_session_log_path = None;
                paths.archived_journal_path = None;
                let bytes = prost_tagged_bytes(&wire::build_record_to_wire(&record));
                tx.execute(
                    "UPDATE daemon_builds SET value = ?2, started_at_ms = ?3 WHERE key = ?1",
                    params![id as i64, bytes, record.started_at_ms],
                )?;
                updated += 1;
            }
            Ok(updated)
        },
    )?;
    if let Some(err) = decode_err {
        return Err(err);
    }
    Ok(updated)
}

/// Read-modify-write finalization of a BuildRecord in ONE open + one
/// transaction (soldr#1536).
pub fn finalize_build(
    db_path: &DbPath<BuildsDomain>,
    session_id: u64,
    exit_code: i32,
    ended_at_ms: i64,
    aggregate: (u32, Option<u64>, Option<String>),
) -> Result<BuildRecord, RegistryError> {
    finalize_build_in(
        &open_builds(db_path)?,
        session_id,
        exit_code,
        ended_at_ms,
        aggregate,
    )
}

/// [`finalize_build`] on a caller-owned handle (soldr#5149).
pub fn finalize_build_in(
    db: &StateDbHandle<BuildsDomain>,
    session_id: u64,
    exit_code: i32,
    ended_at_ms: i64,
    aggregate: (u32, Option<u64>, Option<String>),
) -> Result<BuildRecord, RegistryError> {
    let (crate_count, slowest_crate_us, slowest_crate_name) = aggregate;
    let mut decode_err: Option<RegistryError> = None;
    let record = crate::cache_lib::sqlite_open::retry_write_txn(
        db,
        crate::cache_lib::sqlite_open::DEFAULT_BUSY_TIMEOUT,
        |tx| {
            let existing: Option<Vec<u8>> = tx
                .query_row(
                    "SELECT value FROM daemon_builds WHERE key = ?1",
                    params![session_id as i64],
                    |row| row.get(0),
                )
                .optional()?;
            let mut record = match existing {
                Some(bytes) => match decode_build_row(&bytes) {
                    Ok(rec) => rec,
                    Err(err) => {
                        decode_err = Some(err);
                        return Ok(None);
                    }
                },
                None => BuildRecord {
                    session_id,
                    repo_root: String::new(),
                    started_at_ms: ended_at_ms,
                    ended_at_ms: None,
                    exit_code: None,
                    total_wall_ms: None,
                    crate_count: 0,
                    slowest_crate_us: None,
                    slowest_crate_name: None,
                    cache_summary: None,
                    log_paths: None,
                    miss_reasons: Vec::new(),
                },
            };
            record.ended_at_ms = Some(ended_at_ms);
            record.exit_code = Some(exit_code);
            record.total_wall_ms = Some((ended_at_ms - record.started_at_ms).max(0) as u64);
            record.crate_count = crate_count;
            record.slowest_crate_us = slowest_crate_us;
            record.slowest_crate_name = slowest_crate_name.clone();
            let bytes = prost_tagged_bytes(&wire::build_record_to_wire(&record));
            tx.execute(
                "INSERT INTO daemon_builds(key, value, started_at_ms) VALUES(?1, ?2, ?3)
                 ON CONFLICT(key) DO UPDATE SET value = excluded.value, started_at_ms = excluded.started_at_ms",
                params![session_id as i64, bytes, record.started_at_ms],
            )?;
            Ok(Some(record))
        },
    )?;
    if let Some(err) = decode_err {
        return Err(err);
    }
    Ok(record.expect("record present when decode_err is None"))
}

/// Strict prost-only decoder. A row that doesn't carry the prost tag
/// byte surfaces an `InvalidData` error — the whole-file legacy cleanup
/// guarantees no such rows exist, so this branch only fires if the file
/// is corrupted in flight.
pub(crate) fn decode_build_row(bytes: &[u8]) -> Result<BuildRecord, RegistryError> {
    let rest = strip_prost_tag(bytes)?;
    let wire = wire::proto::WireBuildRecord::decode(rest).map_err(prost_decode_err)?;
    Ok(wire::build_record_from_wire(wire))
}

pub(crate) fn decode_event_row(bytes: &[u8]) -> Result<Event, RegistryError> {
    let rest = strip_prost_tag(bytes)?;
    let wire = wire::proto::WireEvent::decode(rest).map_err(prost_decode_err)?;
    wire::event_from_wire(wire).map_err(wire_err)
}

fn strip_prost_tag(bytes: &[u8]) -> Result<&[u8], RegistryError> {
    match bytes.split_first() {
        Some((&REDB_TAG_PROST, rest)) => Ok(rest),
        _ => Err(RegistryError::Io(std::io::Error::new(
            std::io::ErrorKind::InvalidData,
            "state row missing prost tag byte (post-#603 daemon expects every value to start with 0x01)",
        ))),
    }
}

pub fn list_builds(
    db_path: &DbPath<BuildsDomain>,
    limit: u32,
    since_ms: Option<i64>,
) -> Result<Vec<BuildRecord>, RegistryError> {
    list_builds_in(&open_builds(db_path)?, limit, since_ms)
}

/// [`list_builds`] on a caller-owned handle (soldr#5149).
pub fn list_builds_in(
    db: &StateDbHandle<BuildsDomain>,
    limit: u32,
    since_ms: Option<i64>,
) -> Result<Vec<BuildRecord>, RegistryError> {
    let mut rows: Vec<BuildRecord> = Vec::new();
    for (_, bytes) in raw_build_rows(db)? {
        let record = decode_build_row(&bytes)?;
        if let Some(cutoff) = since_ms {
            if record.started_at_ms < cutoff {
                continue;
            }
        }
        rows.push(record);
    }
    rows.sort_by_key(|row| std::cmp::Reverse(row.started_at_ms));
    rows.truncate(limit as usize);
    Ok(rows)
}

pub fn list_slow_builds(
    db_path: &DbPath<BuildsDomain>,
    threshold_ms: u64,
    limit: u32,
) -> Result<Vec<BuildRecord>, RegistryError> {
    list_slow_builds_in(&open_builds(db_path)?, threshold_ms, limit)
}

/// [`list_slow_builds`] on a caller-owned handle (soldr#5149).
pub fn list_slow_builds_in(
    db: &StateDbHandle<BuildsDomain>,
    threshold_ms: u64,
    limit: u32,
) -> Result<Vec<BuildRecord>, RegistryError> {
    let mut rows: Vec<BuildRecord> = Vec::new();
    for (_, bytes) in raw_build_rows(db)? {
        let record = decode_build_row(&bytes)?;
        if record.total_wall_ms.unwrap_or(0) >= threshold_ms {
            rows.push(record);
        }
    }
    rows.sort_by(|a, b| {
        b.total_wall_ms
            .unwrap_or(0)
            .cmp(&a.total_wall_ms.unwrap_or(0))
    });
    rows.truncate(limit as usize);
    Ok(rows)
}

pub fn list_events_for_session(
    db_path: &DbPath<EventsDomain>,
    session_id: u64,
) -> Result<Vec<Event>, RegistryError> {
    let db = open_events(db_path)?;
    list_events_for_session_in(&db, session_id)
}

/// [`list_events_for_session`] against a caller-owned handle (soldr#2224).
pub fn list_events_for_session_in(
    db: &StateDbHandle<EventsDomain>,
    session_id: u64,
) -> Result<Vec<Event>, RegistryError> {
    let mut rows: Vec<Event> = Vec::new();
    for (_, bytes) in session_event_rows(db, session_id)? {
        let event = decode_event_row(&bytes)?;
        if event.session_id == Some(session_id) {
            rows.push(event);
        }
    }
    rows.sort_by_key(|row| row.ts_ms);
    Ok(rows)
}

/// Walk events for `session_id`, returning `(crate_count, slowest_us, slowest_name)`.
pub fn aggregate_session(
    db_path: &DbPath<EventsDomain>,
    session_id: u64,
) -> Result<(u32, Option<u64>, Option<String>), RegistryError> {
    let db = open_events(db_path)?;
    aggregate_session_in(&db, session_id)
}

/// [`aggregate_session`] against a caller-owned handle (soldr#2224).
pub fn aggregate_session_in(
    db: &StateDbHandle<EventsDomain>,
    session_id: u64,
) -> Result<(u32, Option<u64>, Option<String>), RegistryError> {
    let mut start_count: u32 = 0;
    let mut end_count: u32 = 0;
    let mut slowest_us: Option<u64> = None;
    let mut slowest_name: Option<String> = None;
    for (_, bytes) in session_event_rows(db, session_id)? {
        let event = decode_event_row(&bytes)?;
        if event.session_id != Some(session_id) {
            continue;
        }
        match event.kind {
            EventKind::CompileStart => start_count += 1,
            EventKind::CompileEnd => end_count += 1,
            EventKind::SessionStart | EventKind::SessionEnd => {}
        }
        if let Some(d) = event.duration_us {
            if d > slowest_us.unwrap_or(0) {
                slowest_us = Some(d);
                slowest_name = event.crate_name.clone();
            }
        }
    }
    let count = if end_count > 0 {
        end_count
    } else {
        start_count
    };
    Ok((count, slowest_us, slowest_name))
}

/// Delete one bounded idle chunk of `daemon_events` rows older than
/// `cutoff_ms` or exceeding [`crate::cache_lib::gc_policy::DAEMON_EVENTS_MAX_ROWS`]
/// using O(log N) binary search over monotonic keys (soldr#4703).
/// Returns the number of rows removed in this tick (≤5,000).
pub fn prune_events_older_than(
    db_path: &DbPath<EventsDomain>,
    cutoff_ms: i64,
) -> Result<u64, RegistryError> {
    let report = crate::daemon::db_prune::prune_events_chunk(
        db_path,
        cutoff_ms,
        Some(crate::cache_lib::gc_policy::DAEMON_EVENTS_MAX_ROWS),
        &crate::daemon::db_prune::PruneBudget::events_default(),
        &|| false,
    )?;
    Ok(report.removed)
}

/// Convenience wrapper used by integration tests and the CLI: derive
/// the builds db path from `SoldrPaths` once.
pub fn db_path(paths: &crate::core::SoldrPaths) -> DbPath<BuildsDomain> {
    crate::cache_lib::builds_db(paths)
}

#[cfg(test)]
#[path = "db_session_index_tests.rs"]
mod session_index_tests;
