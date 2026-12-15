//! SQLite-backed registry of observed Cargo `target/` directories.
//!
//! Implements the data plane for issue #234: every `RUSTC_WRAPPER`
//! invocation upserts the resolved workspace `target/` path with the
//! current unix timestamp. The `soldr gc` command later scans the
//! registry to find stale candidates for reclamation.
//!
//! The store lives in `~/.soldr/state.sqlite3` alongside other soldr state.

use crate::cache_lib::state_store::{
    open_targets_db, open_targets_db_best_effort, open_targets_db_in_memory, StateDbHandle,
};
use rusqlite::{params, OptionalExtension};
use std::{
    path::{Path, PathBuf},
    time::{SystemTime, UNIX_EPOCH},
};
use thiserror::Error;

/// Default file name for the target-tracking database under `~/.soldr/`.
pub const DATA_DB_FILE: &str = super::TARGETS_DB_FILE;

/// Default staleness threshold (10 days) for `soldr gc` and the startup warning.
pub const DEFAULT_STALE_AGE_SECONDS: u64 = 10 * 24 * 60 * 60;

/// Default size threshold (256 MiB) for `soldr gc` and the startup warning.
pub const DEFAULT_STALE_SIZE_BYTES: u64 = 256 * 1024 * 1024;

#[derive(Debug, Error)]
pub enum RegistryError {
    /// Rendered with the SQLite extended code (soldr#3290), so a
    /// `database is locked` says whether it was an instant WAL snapshot
    /// conflict (517) or a genuine timed-out wait (5).
    #[error("sqlite error: {}", crate::cache_lib::state_store::describe_sqlite_error(.0))]
    Sqlite(#[from] rusqlite::Error),
    #[error("IO error: {0}")]
    Io(#[from] std::io::Error),
    #[error("system clock before unix epoch: {0}")]
    Clock(String),
}

impl RegistryError {
    /// True when the error came from SQLite write contention (`SQLITE_BUSY`
    /// or `SQLITE_LOCKED`), whether wrapped directly as `Sqlite` or via an
    /// `Io` error from `open_state_db`.
    pub fn is_busy(&self) -> bool {
        match self {
            Self::Sqlite(err) => crate::cache_lib::state_store::is_busy(err),
            Self::Io(err) => {
                let text = err.to_string();
                text.contains("SQLITE_BUSY")
                    || text.contains("database is locked")
                    || text.contains("database table is locked")
            }
            Self::Clock(_) => false,
        }
    }
}

/// One row from the `targets` table augmented with the current
/// observation time so callers can compute the age cheaply.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TargetRow {
    pub path: PathBuf,
    pub last_used: i64,
}

/// SQLite registry backed by `~/.soldr/state.sqlite3` (or a caller path).
pub struct TargetRegistry {
    db: StateDbHandle,
}

impl TargetRegistry {
    /// Open or create the database at the given path. Parent dirs are
    /// created automatically. WAL mode means this handle coexists with
    /// concurrent readers and one writer across processes — the redb-era
    /// in-process open mutex and exclusive-file-lock choreography (#608)
    /// are gone.
    pub fn open(path: &Path) -> Result<Self, RegistryError> {
        Ok(Self {
            db: open_targets_db(path)?,
        })
    }

    /// Open for a latency-critical, losable write (issue #1814).
    ///
    /// Same as [`TargetRegistry::open`] but a contended write waits tens of
    /// milliseconds instead of the full busy budget. The wrapper's per-rustc
    /// `target/` touch uses it because the row is GC bookkeeping that the
    /// next invocation re-touches — stalling a compile to write it is
    /// strictly worse than skipping it.
    pub fn open_best_effort(path: &Path) -> Result<Self, RegistryError> {
        Ok(Self {
            db: open_targets_db_best_effort(path)?,
        })
    }

    /// Open an in-memory database (tests, or callers that avoid disk).
    pub fn open_in_memory() -> Result<Self, RegistryError> {
        Ok(Self {
            db: open_targets_db_in_memory()?,
        })
    }

    /// True when backed by a leased daemon-exclusive connection (soldr#4704).
    pub fn is_daemon_exclusive(&self) -> bool {
        self.db.is_daemon_exclusive()
    }

    /// Insert or update the row for `path` with the supplied unix timestamp.
    pub fn upsert_with_time(&self, path: &Path, unix_seconds: i64) -> Result<(), RegistryError> {
        let path_str = path_to_string(path);
        crate::cache_lib::sqlite_open::retry_write_txn(&self.db, self.db.busy_budget(), |tx| {
            tx.execute(
                "INSERT INTO target_registry_targets(key, value) VALUES(?1, ?2)
                 ON CONFLICT(key) DO UPDATE SET value = excluded.value",
                params![&path_str, unix_seconds],
            )?;
            super::target_inventory::upsert_build_in_conn(tx, path, unix_seconds)?;
            Ok(())
        })?;
        Ok(())
    }

    /// Convenience wrapper that stamps the row with the current time.
    pub fn upsert(&self, path: &Path) -> Result<(), RegistryError> {
        self.upsert_with_time(path, current_unix_seconds()?)
    }

    /// Insert or update multiple `(path, unix_seconds)` rows in a single
    /// `BEGIN IMMEDIATE` transaction (soldr#4534, soldr#5083).
    pub fn upsert_many(&self, entries: &[(PathBuf, i64)]) -> Result<usize, RegistryError> {
        if entries.is_empty() {
            return Ok(0);
        }
        let written = crate::cache_lib::sqlite_open::retry_write_txn(
            &self.db,
            self.db.busy_budget(),
            |tx| {
                let mut stmt = tx.prepare_cached(
                    "INSERT INTO target_registry_targets(key, value) VALUES(?1, ?2)
                     ON CONFLICT(key) DO UPDATE SET value = excluded.value",
                )?;
                let mut written = 0usize;
                for (path, unix_seconds) in entries {
                    written += stmt.execute(params![path_to_string(path), unix_seconds])?;
                    super::target_inventory::upsert_build_in_conn(tx, path, *unix_seconds)?;
                }
                Ok(written)
            },
        )?;
        Ok(written)
    }

    /// Return all tracked rows, ordered by `last_used` ascending.
    pub fn list(&self) -> Result<Vec<TargetRow>, RegistryError> {
        let mut statement = self.db.prepare(
            "SELECT key, value FROM target_registry_targets ORDER BY value ASC, key ASC",
        )?;
        let rows = statement
            .query_map([], |row| {
                Ok(TargetRow {
                    path: PathBuf::from(row.get::<_, String>(0)?),
                    last_used: row.get(1)?,
                })
            })?
            .collect::<Result<Vec<_>, _>>()?;
        Ok(rows)
    }

    /// Look up a single tracked row by path, if present.
    pub fn get(&self, path: &Path) -> Result<Option<TargetRow>, RegistryError> {
        let path_str = path_to_string(path);
        let last_used: Option<i64> = self
            .db
            .query_row(
                "SELECT value FROM target_registry_targets WHERE key = ?1",
                params![path_str],
                |row| row.get(0),
            )
            .optional()?;
        Ok(last_used.map(|last_used| TargetRow {
            path: PathBuf::from(path_str),
            last_used,
        }))
    }

    /// Remove the row for `path`. No-op if it doesn't exist.
    pub fn remove(&self, path: &Path) -> Result<bool, RegistryError> {
        let path_str = path_to_string(path);
        let removed = crate::cache_lib::sqlite_open::retry_write_txn(
            &self.db,
            self.db.busy_budget(),
            |tx| {
                let removed = tx.execute(
                    "DELETE FROM target_registry_targets WHERE key = ?1",
                    params![&path_str],
                )?;
                super::target_inventory::remove_in_conn(tx, path)?;
                Ok(removed)
            },
        )?;
        Ok(removed > 0)
    }

    /// Remove rows for every path in `paths` in a single transaction,
    /// skipping missing rows. Returns the number actually removed.
    pub fn remove_many(&self, paths: &[PathBuf]) -> Result<usize, RegistryError> {
        if paths.is_empty() {
            return Ok(0);
        }
        let removed = crate::cache_lib::sqlite_open::retry_write_txn(
            &self.db,
            self.db.busy_budget(),
            |tx| {
                let mut removed = 0usize;
                for path in paths {
                    let key = path_to_string(path);
                    removed += tx.execute(
                        "DELETE FROM target_registry_targets WHERE key = ?1",
                        params![key],
                    )?;
                    super::target_inventory::remove_in_conn(tx, path)?;
                }
                Ok(removed)
            },
        )?;
        Ok(removed)
    }

    /// Total number of tracked rows.
    pub fn len(&self) -> Result<usize, RegistryError> {
        let count: i64 =
            self.db
                .query_row("SELECT COUNT(*) FROM target_registry_targets", [], |row| {
                    row.get(0)
                })?;
        Ok(count as usize)
    }

    /// Whether the registry has any rows.
    pub fn is_empty(&self) -> Result<bool, RegistryError> {
        Ok(self.len()? == 0)
    }
}

/// Human-readable byte size, kibibyte-based (e.g. `12.3 GB`).
pub fn human_size(bytes: u64) -> String {
    const UNITS: &[&str] = &["B", "KB", "MB", "GB", "TB", "PB"];
    if bytes == 0 {
        return "0 B".to_string();
    }
    let mut size = bytes as f64;
    let mut unit = 0;
    while size >= 1024.0 && unit < UNITS.len() - 1 {
        size /= 1024.0;
        unit += 1;
    }
    if unit == 0 {
        format!("{} {}", bytes, UNITS[unit])
    } else {
        format!("{:.1} {}", size, UNITS[unit])
    }
}

/// Human-readable age in days/hours from a delta of seconds.
pub fn human_age(seconds: i64) -> String {
    if seconds < 0 {
        return "future".to_string();
    }
    let secs = seconds as u64;
    let days = secs / 86_400;
    let hours = (secs % 86_400) / 3_600;
    if days > 0 {
        format!("{days}d{hours}h")
    } else {
        let minutes = (secs % 3_600) / 60;
        format!("{hours}h{minutes}m")
    }
}

/// Bytes that deleting `path` would free, never crossing symlinks. A hardlinked
/// file counts once, and only when all its names are inside `path`
/// (soldr#3439); reflink sharing and Windows hardlinks are not detected, so
/// there the figure is an upper bound. Errors on individual entries are
/// swallowed -- partial sizes are still useful for the GC heuristic.
pub fn directory_size(path: &Path) -> u64 {
    crate::cache_lib::dir_footprint::measure(path).0
}

/// [`directory_size`] plus the walk's file count, as `(total_bytes, file_count)`.
pub fn directory_size_and_files(path: &Path) -> (u64, u64) {
    crate::cache_lib::dir_footprint::measure(path)
}

/// Resolve the workspace `target/` dir from an arbitrary path that
/// sits *inside* a `target/` tree. Walks up until it finds a path
/// component named `target`. Returns `None` if no such ancestor is
/// found cheaply — we never walk the whole filesystem.
pub fn resolve_target_dir_from_descendant(start: &Path) -> Option<PathBuf> {
    // Return the FIRST match, i.e. the nearest enclosing `target/`.
    //
    // This walk runs inner -> outer, and previously kept overwriting the
    // result on every match, so the value it returned was the OUTERMOST
    // `target/` ancestor. For a nested layout like
    // `.../target/repo/target/debug/deps/foo` that resolved to the outer
    // `.../target`, and GC would then register — and be willing to delete —
    // an enclosing repository tree instead of the workspace target
    // directory it was asked about (#1671).
    let mut current = start;
    while let Some(parent) = current.parent() {
        if parent.file_name().map(|n| n == "target").unwrap_or(false) {
            return Some(parent.to_path_buf());
        }
        current = parent;
    }
    None
}

/// Top-level markers cargo lays down inside a `target/` directory. Any one
/// is enough — which ones exist depends on what has been run.
///
/// Mirrors `soldr-cli`'s `gc::target_walker::CARGO_TARGET_MARKERS`. Maven
/// and other JVM tooling also use a `target/` directory, but ship
/// `target/classes/` or `target/maven-archiver/` rather than these, so the
/// check stays Rust-specific.
const CARGO_TARGET_MARKERS: &[&str] = &[
    "debug",
    "release",
    "doc",
    ".rustc_info.json",
    "CACHEDIR.TAG",
];

/// Whether `dir` looks like a cargo-produced `target/` tree.
///
/// Name-based resolution alone is not enough to hand a path to destructive
/// registry work: any directory called `target` on the way up matches, and
/// #1671 showed the walk could select an enclosing repository. Requiring a
/// cargo marker means a directory merely *named* `target` is not treated as
/// one. Returns `false` when the directory does not exist or cannot be
/// inspected — callers skip rather than guess.
pub fn looks_like_cargo_target(dir: &Path) -> bool {
    CARGO_TARGET_MARKERS.iter().any(|m| dir.join(m).exists())
}

/// Resolve the canonical workspace target directory from a
/// rustc-wrapper argv slice. Returns `None` if the path can't be
/// derived cheaply -- callers MUST silently skip in that case rather
/// than fail the build.
///
/// Strategy (see [`resolve_workspace_target_dir_with`]):
/// 1. Honor `CARGO_TARGET_DIR` if set; a relative value is resolved
///    against the current directory (soldr#3645).
/// 2. Otherwise walk up from rustc's `--out-dir`: nearest ancestor named
///    `target`, else the nearest ancestor carrying cargo's root-only
///    markers (`CACHEDIR.TAG` / `.rustc_info.json`), else the nearest
///    ancestor that merely looks like a cargo target.
pub fn resolve_workspace_target_dir(rustc_args: &[String]) -> Option<PathBuf> {
    let cwd = std::env::current_dir().ok();
    resolve_workspace_target_dir_with(
        rustc_args,
        soldr_core::core::EnvKey::CargoTargetDir.get_os().as_deref(),
        cwd.as_deref(),
    )
}

/// Env-free core of [`resolve_workspace_target_dir`].
pub fn resolve_workspace_target_dir_with(
    rustc_args: &[String],
    env_target_dir: Option<&std::ffi::OsStr>,
    cwd: Option<&Path>,
) -> Option<PathBuf> {
    if let Some(env_dir) = env_target_dir.filter(|d| !d.is_empty()) {
        let path = PathBuf::from(env_dir);
        if path.is_absolute() {
            return Some(canonicalize_or_self(&path));
        }
        if let Some(cwd) = cwd {
            return Some(canonicalize_or_self(&cwd.join(path)));
        }
    }

    let out_dir = extract_flag_value(rustc_args, "--out-dir")?;
    let mut out_path = PathBuf::from(out_dir);
    if out_path.is_relative() {
        if let Some(cwd) = cwd {
            out_path = cwd.join(out_path);
        }
    }
    if let Some(target) = resolve_target_dir_from_descendant(&out_path) {
        return Some(canonicalize_or_self(&target));
    }
    let root_marked = out_path
        .ancestors()
        .skip(1)
        .find(|a| a.join("CACHEDIR.TAG").exists() || a.join(".rustc_info.json").exists());
    if let Some(a) = root_marked {
        return Some(canonicalize_or_self(a));
    }
    let a = out_path
        .ancestors()
        .skip(1)
        .find(|a| looks_like_cargo_target(a))?;
    Some(canonicalize_or_self(a))
}

fn extract_flag_value(args: &[String], flag: &str) -> Option<String> {
    let mut iter = args.iter();
    let prefix = format!("{flag}=");
    while let Some(arg) = iter.next() {
        if arg == flag {
            return iter.next().cloned();
        }
        if let Some(rest) = arg.strip_prefix(&prefix) {
            return Some(rest.to_string());
        }
    }
    None
}

fn canonicalize_or_self(path: &Path) -> PathBuf {
    match std::fs::canonicalize(path) {
        Ok(canonical) => canonical,
        Err(_) => path.to_path_buf(),
    }
}

/// Registry key for `path`.
///
/// soldr#2700: normalize away the Windows verbatim prefix (`\\?\`) before
/// the key is formed. `std::fs::canonicalize` returns verbatim paths on
/// Windows while the cargo front door records the plain form, so the same
/// `target/` dir landed in the registry twice — once as `C:\...`, once as
/// `\\?\C:\...`. Two rows for one directory double-count its size in the
/// GC report and let a delete target a path form the other row still
/// claims is live.
///
/// Stripping is purely lexical and only applies to the drive-letter form
/// (`\\?\C:\...`). UNC verbatim paths (`\\?\UNC\server\share`) are left
/// alone: `\\?\UNC\` does not round-trip to `\\server\share` by prefix
/// removal alone, so rewriting them would produce a path that does not
/// resolve.
fn path_to_string(path: &Path) -> String {
    let raw = path.to_string_lossy().to_string();
    strip_verbatim_prefix(&raw).to_string()
}

/// Lexically remove a `\\?\` prefix from a drive-letter path. Returns the
/// input unchanged when the prefix is absent or the remainder is not a
/// `<letter>:` path (notably the `UNC\` form).
///
/// `pub(crate)`: also used by `cache_lib::save`'s mtime-replay path
/// (soldr#3289) to normalize a workspace root before it is joined
/// against manifest-relative POSIX paths.
pub(crate) fn strip_verbatim_prefix(raw: &str) -> &str {
    let Some(rest) = raw.strip_prefix(r"\\?\") else {
        return raw;
    };
    let mut chars = rest.chars();
    let is_drive_path = matches!(
        (chars.next(), chars.next()),
        (Some(letter), Some(':')) if letter.is_ascii_alphabetic()
    );
    if is_drive_path {
        rest
    } else {
        raw
    }
}

/// Current unix timestamp in seconds.
pub fn current_unix_seconds() -> Result<i64, RegistryError> {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_secs() as i64)
        .map_err(|e| RegistryError::Clock(e.to_string()))
}

// ---------------------------------------------------------------------------
// Safety guards (from docs/TARGET_GC_PROPOSAL.md)
// ---------------------------------------------------------------------------

/// Decision returned by [`evaluate_safety_guards`] for a single
/// candidate `target/` directory.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum GuardOutcome {
    /// Safe to consider for GC.
    Eligible,
    /// Skipped because of an active build lock or recent activity.
    Skipped(String),
}

/// Marker file protecting a `target/` directory from GC reclamation
/// (soldr#3978). Placing `.soldr-gc-pin` in either the `target/` directory or
/// its owning workspace root skips the target with reason `pinned`.
pub const GC_PIN_MARKER: &str = ".soldr-gc-pin";

/// Whether `target_dir` or its owning `workspace_root` carries a
/// [`GC_PIN_MARKER`] file.
pub fn is_target_pinned(target_dir: &Path, workspace_root: &Path) -> bool {
    target_dir.join(GC_PIN_MARKER).exists() || workspace_root.join(GC_PIN_MARKER).exists()
}

/// Apply the proposal's safety guards to a candidate `target/` directory and
/// return a typed [`super::gc_skip::GcSkipReason`] plus detail message on skip.
pub fn evaluate_safety_guards_typed(
    target_dir: &Path,
    workspace_root: &Path,
    dev_roots: &[PathBuf],
    stale_age_seconds: u64,
    now_unix_seconds: i64,
) -> Result<(), (super::gc_skip::GcSkipReason, String)> {
    super::gc::evaluate_target_metadata_guards_typed(
        target_dir,
        workspace_root,
        dev_roots,
        stale_age_seconds,
        now_unix_seconds,
    )?;

    // A registry row can outlive a target directory and be replaced by a
    // non-directory entry. Let the purge phase report that malformed row as a
    // deletion failure instead of silently hiding it behind a lock-probe I/O
    // error.
    if !target_dir.is_dir() {
        return Ok(());
    }

    match super::cargo_lock::probe(target_dir) {
        Ok(super::cargo_lock::CargoLockProbe::Idle(_guard)) => {}
        Ok(super::cargo_lock::CargoLockProbe::Active(lock)) => {
            return Err((
                super::gc_skip::GcSkipReason::ActiveLease,
                format!("active cargo build lock present at {}", lock.display()),
            ));
        }
        Err(error) => {
            return Err((
                super::gc_skip::GcSkipReason::ActiveLease,
                format!("cargo build lock probe failed closed: {error}"),
            ));
        }
    }

    Ok(())
}

/// Apply the proposal's three safety guards to a candidate `target/`
/// directory:
///
/// (a) `Cargo.lock` mtime within the staleness window — workspace was
///     built recently so the dir is likely live.
/// (b) `target/.cargo-lock` exists — cargo is currently holding the
///     build lock.
/// (c) `dev_root` allowlist — the `target/` path must sit under one
///     of the configured roots (defaults to `~/dev`).
pub fn evaluate_safety_guards(
    target_dir: &Path,
    workspace_root: &Path,
    dev_roots: &[PathBuf],
    stale_age_seconds: u64,
    now_unix_seconds: i64,
) -> GuardOutcome {
    match evaluate_safety_guards_typed(
        target_dir,
        workspace_root,
        dev_roots,
        stale_age_seconds,
        now_unix_seconds,
    ) {
        Ok(()) => GuardOutcome::Eligible,
        Err((_reason, detail)) => GuardOutcome::Skipped(detail),
    }
}

/// Whether `path` lies under any of the supplied `dev_roots` after
/// canonicalization. An empty `dev_roots` slice rejects everything.
pub fn is_under_any_root(path: &Path, dev_roots: &[PathBuf]) -> bool {
    if dev_roots.is_empty() {
        return false;
    }
    let canonical = canonicalize_or_self(path);
    for root in dev_roots {
        let root_canonical = canonicalize_or_self(root);
        if canonical.starts_with(&root_canonical) {
            return true;
        }
    }
    false
}

/// Walk up from a `target/` dir to its workspace root. The workspace
/// root is the parent directory of `target/` (the one containing
/// `Cargo.toml`).
pub fn workspace_root_for_target(target_dir: &Path) -> PathBuf {
    target_dir
        .parent()
        .map(|p| p.to_path_buf())
        .unwrap_or_else(|| target_dir.to_path_buf())
}

#[cfg(test)]
#[path = "target_registry_tests.rs"]
mod tests;
