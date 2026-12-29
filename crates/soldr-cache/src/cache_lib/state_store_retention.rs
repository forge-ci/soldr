//! Central retention registry and SQLite page reclamation for Soldr's SQLite
//! state stores (soldr#4703).
//!
//! Every table created by `state_store`'s `DbDomain::ensure_schema` MUST
//! appear in its domain retention spec (e.g. [`TABLE_RETENTION_SPECS`]). The
//! unit test guard (`all_production_tables_have_retention_specs`) inspects
//! `sqlite_master` and fails CI if any table is added without declaring how
//! its growth is bounded.

use std::collections::BTreeSet;

use rusqlite::Connection;

use crate::cache_lib::gc_policy::{
    DAEMON_BUILDS_FULL_AGE, DAEMON_BUILDS_MAX_ROWS, DAEMON_EVENTS_FULL_AGE, DAEMON_EVENTS_MAX_ROWS,
    DAEMON_EVENTS_SIZE_CAP,
};
use crate::cache_lib::sqlite_open::{WalBoundedConn, WalReadWriteConn};
use crate::cache_lib::state_store::{open_db, DbDomain, DbPath};

/// Number of freelist pages reclaimed per idle tick via
/// `PRAGMA incremental_vacuum(N)`. At SQLite's default 4 KiB page size,
/// 256 pages = 1 MiB per idle tick (~1–5 ms).
pub const INCREMENTAL_VACUUM_PAGES: u32 = 256;

/// Freelist size above which a legacy `auto_vacuum = 0` (`NONE`) database
/// performs a one-time `PRAGMA auto_vacuum = INCREMENTAL; VACUUM;` during idle
/// maintenance (soldr#4703).
pub const LEGACY_VACUUM_THRESHOLD_BYTES: u64 = 32 * 1024 * 1024;

/// How a SQLite state table is bounded against unbounded growth.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TableRetentionKind {
    /// Table cardinality is capped to at most `max_rows` entries.
    BoundedByKeyCount { max_rows: u64 },
    /// Table rows expire by age and/or byte/row caps.
    BoundedByAgeAndBytes {
        max_age_secs: u64,
        max_bytes: Option<u64>,
        max_rows: Option<u64>,
    },
    /// Fixed small key-value metadata table (explicitly allowlisted).
    SingletonMeta { justification: &'static str },
}

/// Retention contract for one SQLite state table.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct TableRetentionSpec {
    pub table: &'static str,
    pub kind: TableRetentionKind,
    pub enforcer: &'static str,
}

const DAY_SECS: u64 = 24 * 60 * 60;
const GIB: u64 = 1024 * 1024 * 1024;

/// Retention specs for `builds.sqlite3` (`daemon_builds`).
pub const BUILDS_RETENTION_SPECS: &[TableRetentionSpec] = &[TableRetentionSpec {
    table: "daemon_builds",
    kind: TableRetentionKind::BoundedByAgeAndBytes {
        max_age_secs: DAEMON_BUILDS_FULL_AGE.as_secs(),
        max_bytes: None,
        max_rows: Some(DAEMON_BUILDS_MAX_ROWS),
    },
    enforcer: "daemon::db_prune::prune_builds_chunk_in",
}];

/// Retention specs for `events.sqlite3` (`daemon_events`, `daemon_meta`).
pub const EVENTS_RETENTION_SPECS: &[TableRetentionSpec] = &[
    TableRetentionSpec {
        table: "daemon_events",
        kind: TableRetentionKind::BoundedByAgeAndBytes {
            max_age_secs: DAEMON_EVENTS_FULL_AGE.as_secs(),
            max_bytes: Some(DAEMON_EVENTS_SIZE_CAP),
            max_rows: Some(DAEMON_EVENTS_MAX_ROWS),
        },
        enforcer: "daemon::db_prune::prune_events_chunk_in",
    },
    TableRetentionSpec {
        table: "daemon_meta",
        kind: TableRetentionKind::SingletonMeta {
            justification: "fixed set of daemon monotonic counters (e.g. next_event_id)",
        },
        enforcer: "singleton key allowlist",
    },
];

/// Retention specs for `targets.sqlite3` (`target_registry_targets`, `target_inventory`, `private_soldr_roots`).
pub const TARGETS_RETENTION_SPECS: &[TableRetentionSpec] = &[
    TableRetentionSpec {
        table: "target_registry_targets",
        kind: TableRetentionKind::BoundedByAgeAndBytes {
            max_age_secs: 30 * DAY_SECS,
            max_bytes: None,
            max_rows: None,
        },
        enforcer: "gc::apply_purge_outcomes / maintenance::sweep_workspace_targets",
    },
    TableRetentionSpec {
        table: "target_inventory",
        kind: TableRetentionKind::BoundedByAgeAndBytes {
            max_age_secs: 30 * DAY_SECS,
            max_bytes: None,
            max_rows: None,
        },
        enforcer: "gc::stale_targets / gc::pressure / target_inventory::remove_entry",
    },
    TableRetentionSpec {
        table: "private_soldr_roots",
        kind: TableRetentionKind::BoundedByAgeAndBytes {
            max_age_secs: 30 * DAY_SECS,
            max_bytes: None,
            max_rows: None,
        },
        enforcer:
            "gc::stale_targets::reclaim_idle_private_roots / target_inventory::remove_private_root",
    },
];

/// Retention specs for `cook.sqlite3` (`cook_index_v2`).
pub const COOK_RETENTION_SPECS: &[TableRetentionSpec] = &[TableRetentionSpec {
    table: "cook_index_v2",
    kind: TableRetentionKind::BoundedByAgeAndBytes {
        max_age_secs: 30 * DAY_SECS,
        max_bytes: Some(10 * GIB),
        max_rows: None,
    },
    enforcer: "cache_lib::cook_gc::cook_evict_pass_with_absolute_age",
}];

/// Retention specs for `state.sqlite3` (`cargo_debug_default_warning_repos`, `meta`).
pub const CLI_STATE_RETENTION_SPECS: &[TableRetentionSpec] = &[
    TableRetentionSpec {
        table: "cargo_debug_default_warning_repos",
        kind: TableRetentionKind::BoundedByKeyCount { max_rows: 4_096 },
        enforcer: "distinct local repository paths warned once per host",
    },
    TableRetentionSpec {
        table: "meta",
        kind: TableRetentionKind::SingletonMeta {
            justification: "fixed set of state-store schema and migration bookkeeping keys",
        },
        enforcer: "singleton key allowlist",
    },
];

/// Authoritative retention specification for `state.sqlite3` (CLI state store).
pub const TABLE_RETENTION_SPECS: &[TableRetentionSpec] = CLI_STATE_RETENTION_SPECS;

/// Inspect `sqlite_master` on `conn` and verify that every non-internal SQLite
/// table has a unique declared [`TableRetentionSpec`] and no spec is orphaned.
pub fn validate_table_retention(conn: &Connection) -> Result<(), Vec<String>> {
    validate_table_retention_against(conn, "state.sqlite3", TABLE_RETENTION_SPECS)
}

/// Generic retention validator reusable by standalone SQLite ledgers such as
/// `snapshots.sqlite3` (soldr#4707).
pub fn validate_table_retention_against(
    conn: &Connection,
    db_label: &str,
    specs: &[TableRetentionSpec],
) -> Result<(), Vec<String>> {
    let mut stmt = conn
        .prepare(
            "SELECT name FROM sqlite_master \
             WHERE type = 'table' AND name NOT LIKE 'sqlite_%' \
             ORDER BY name",
        )
        .map_err(|error| vec![format!("query sqlite_master failed: {error}")])?;
    let actual_tables: BTreeSet<String> = stmt
        .query_map([], |row| row.get::<_, String>(0))
        .map_err(|error| vec![format!("iterate sqlite_master failed: {error}")])?
        .collect::<Result<BTreeSet<_>, _>>()
        .map_err(|error| vec![format!("read sqlite_master row failed: {error}")])?;

    let mut errors = Vec::new();
    let mut declared = BTreeSet::new();
    for spec in specs {
        if !declared.insert(spec.table) {
            errors.push(format!(
                "duplicate TableRetentionSpec entry for table `{}`",
                spec.table
            ));
        }
        if !actual_tables.contains(spec.table) {
            errors.push(format!(
                "TableRetentionSpec declares `{}` but sqlite_master has no such table in {db_label}",
                spec.table
            ));
        }
    }

    for table in &actual_tables {
        if !declared.contains(table.as_str()) {
            errors.push(format!(
                "table `{table}` in {db_label} has no TableRetentionSpec (soldr#4703)"
            ));
        }
    }

    if errors.is_empty() {
        Ok(())
    } else {
        Err(errors)
    }
}

/// Summary of one idle SQLite page-reclamation pass.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct PageReclaimReport {
    pub auto_vacuum_mode: i64,
    pub freelist_before_pages: u64,
    pub freelist_after_pages: u64,
    pub pages_reclaimed: u64,
    pub bytes_reclaimed: u64,
    pub full_vacuum_ran: bool,
    pub yielded: bool,
}

/// Reclaim freed SQLite pages during idle maintenance using the default
/// [`INCREMENTAL_VACUUM_PAGES`] and [`LEGACY_VACUUM_THRESHOLD_BYTES`].
pub fn reclaim_state_db_pages_in(
    conn: &WalReadWriteConn,
    should_yield: &dyn Fn() -> bool,
) -> rusqlite::Result<PageReclaimReport> {
    reclaim_state_db_pages_with_limits(
        conn,
        INCREMENTAL_VACUUM_PAGES,
        LEGACY_VACUUM_THRESHOLD_BYTES,
        should_yield,
    )
}

/// Reclaim freed SQLite pages on a [`WalBoundedConn`] during idle maintenance
/// using the default [`INCREMENTAL_VACUUM_PAGES`] and
/// [`LEGACY_VACUUM_THRESHOLD_BYTES`] (soldr#5833).
pub fn reclaim_bounded_db_pages_in(
    conn: &WalBoundedConn,
    should_yield: &dyn Fn() -> bool,
) -> rusqlite::Result<PageReclaimReport> {
    reclaim_pages_conn(
        conn.as_connection(),
        INCREMENTAL_VACUUM_PAGES,
        LEGACY_VACUUM_THRESHOLD_BYTES,
        should_yield,
    )
}

/// Reclaim freed SQLite pages with explicit page and legacy-vacuum thresholds
/// (separated so unit tests can exercise legacy `VACUUM` migration without
/// writing >32 MiB fixtures).
pub fn reclaim_state_db_pages_with_limits(
    conn: &WalReadWriteConn,
    incremental_pages: u32,
    legacy_vacuum_threshold_bytes: u64,
    should_yield: &dyn Fn() -> bool,
) -> rusqlite::Result<PageReclaimReport> {
    reclaim_pages_conn(
        conn,
        incremental_pages,
        legacy_vacuum_threshold_bytes,
        should_yield,
    )
}

fn reclaim_pages_conn(
    conn: &Connection,
    incremental_pages: u32,
    legacy_vacuum_threshold_bytes: u64,
    should_yield: &dyn Fn() -> bool,
) -> rusqlite::Result<PageReclaimReport> {
    let auto_vacuum_mode: i64 = conn.query_row("PRAGMA auto_vacuum", [], |row| row.get(0))?;
    let page_size: u64 = conn
        .query_row("PRAGMA page_size", [], |row| row.get::<_, i64>(0))?
        .max(0) as u64;
    let freelist_before: u64 = conn
        .query_row("PRAGMA freelist_count", [], |row| row.get::<_, i64>(0))?
        .max(0) as u64;

    if should_yield() {
        return Ok(PageReclaimReport {
            auto_vacuum_mode,
            freelist_before_pages: freelist_before,
            freelist_after_pages: freelist_before,
            pages_reclaimed: 0,
            bytes_reclaimed: 0,
            full_vacuum_ran: false,
            yielded: true,
        });
    }

    let freelist_bytes = freelist_before.saturating_mul(page_size);
    let mut full_vacuum_ran = false;
    let mut mode_after = auto_vacuum_mode;

    if auto_vacuum_mode != 2 && freelist_bytes > legacy_vacuum_threshold_bytes {
        // soldr#5833 (Adv-6.6): full `VACUUM` temporarily doubles DB disk
        // footprint; verify >= 2x DB headroom on file-backed stores (with a
        // conservative Btrfs metadata headroom factor) and retry transient
        // SQLITE_BUSY rather than failing mid-tick with SQLITE_FULL or
        // unretried SQLITE_BUSY.
        let page_count: u64 = conn
            .query_row("PRAGMA page_count", [], |row| row.get::<_, i64>(0))?
            .max(0) as u64;
        let db_bytes = page_count.saturating_mul(page_size);
        let has_headroom = main_db_file_path(conn).is_none_or(|db_path| {
            let parent = db_path.parent().unwrap_or(&db_path);
            let Ok(avail) = kernal_api::platform::resources::available_space(parent) else {
                return true;
            };
            let effective_avail = if soldr_platform::fs::page_cache::is_btrfs_path(parent) {
                avail.saturating_mul(3) / 4
            } else {
                avail
            };
            effective_avail >= db_bytes.saturating_mul(2)
        });
        if has_headroom && !should_yield() {
            // Legacy DB created with auto_vacuum = 0 (NONE): switch to INCREMENTAL
            // and run a one-time VACUUM so future idle ticks reclaim incrementally.
            crate::cache_lib::sqlite_open::retry_on_busy(
                crate::cache_lib::sqlite_open::DEFAULT_BUSY_TIMEOUT,
                || conn.execute_batch("PRAGMA auto_vacuum = INCREMENTAL; VACUUM;"),
            )?;
            let _ = conn.query_row("PRAGMA wal_checkpoint(PASSIVE)", [], |row| {
                row.get::<_, i32>(0)
            });
            full_vacuum_ran = true;
            mode_after = conn.query_row("PRAGMA auto_vacuum", [], |row| row.get(0))?;
        }
    } else if auto_vacuum_mode == 2 && freelist_before > 0 && incremental_pages > 0 {
        // SQLite's `PRAGMA incremental_vacuum(N)` yields one result row per
        // reclaimed page; `execute_batch` only steps once (reclaiming 1 page).
        // Drain every row so all `incremental_pages` are actually freed.
        let mut stmt = conn.prepare(&format!("PRAGMA incremental_vacuum({incremental_pages})"))?;
        let mut rows = stmt.query([])?;
        while rows.next()?.is_some() {}
        drop(rows);
        drop(stmt);
        // Flush truncated pages back into the main file without blocking readers
        // when wal_autocheckpoint=0 is active.
        let _ = conn.query_row("PRAGMA wal_checkpoint(PASSIVE)", [], |row| {
            row.get::<_, i32>(0)
        });
    }

    let freelist_after: u64 = conn
        .query_row("PRAGMA freelist_count", [], |row| row.get::<_, i64>(0))?
        .max(0) as u64;
    let pages_reclaimed = freelist_before.saturating_sub(freelist_after);
    Ok(PageReclaimReport {
        auto_vacuum_mode: mode_after,
        freelist_before_pages: freelist_before,
        freelist_after_pages: freelist_after,
        pages_reclaimed,
        bytes_reclaimed: pages_reclaimed.saturating_mul(page_size),
        full_vacuum_ran,
        yielded: false,
    })
}

fn main_db_file_path(conn: &Connection) -> Option<std::path::PathBuf> {
    let mut stmt = conn.prepare("PRAGMA database_list").ok()?;
    let mut rows = stmt.query([]).ok()?;
    while let Ok(Some(row)) = rows.next() {
        let name: String = row.get(1).ok()?;
        if name == "main" {
            let file: String = row.get(2).ok()?;
            if !file.is_empty() {
                return Some(std::path::PathBuf::from(file));
            }
        }
    }
    None
}

/// Domain-typed convenience wrapper opening `db_path` in its own domain `D`
/// and running [`reclaim_state_db_pages_in`] (soldr#5130).
///
/// Unlike the removed untyped `reclaim_state_db_pages(&Path)` (which
/// unconditionally opened `open_events_db` and injected `EVENTS_SCHEMA_BIT`
/// into any non-events DB), this preserves domain isolation statically.
pub fn reclaim_pages<D: DbDomain>(
    db_path: &DbPath<D>,
    should_yield: &dyn Fn() -> bool,
) -> std::io::Result<PageReclaimReport> {
    let handle = open_db::<D>(db_path)?;
    reclaim_state_db_pages_in(&handle, should_yield).map_err(std::io::Error::other)
}
