//! Build-safe, throttled toolchain dedupe backfill and unreferenced-object GC
//! (soldr#4518).
//!
//! Because [`soldr_cache::toolchain_store`] replaces files via sibling temp
//! hardlink + atomic `rename`, and `rustup` never edits installed toolchain
//! files in place, backfill + `gc_unreferenced_objects` is safe even while
//! builds hold the root lease.

use std::path::{Path, PathBuf};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use crate::core::SoldrPaths;

use super::{atomic_write, unix_millis, ComponentOutcome, FULL_INTERVAL};

/// Minimum cadence between automatic daemon toolchain backfill passes.
pub(super) const TOOLCHAIN_BACKFILL_INTERVAL: Duration = FULL_INTERVAL;
const TOOLCHAIN_DEDUPE_MARKER: &str = "last-toolchain-dedupe-v1";

pub(super) fn marker_path(paths: &SoldrPaths) -> PathBuf {
    paths
        .cache
        .join("soldr-daemon")
        .join(TOOLCHAIN_DEDUPE_MARKER)
}

pub(super) fn read_last_backfill(paths: &SoldrPaths) -> Option<SystemTime> {
    let value = std::fs::read_to_string(marker_path(paths)).ok()?;
    let millis = value.trim().parse::<u64>().ok()?;
    Some(UNIX_EPOCH + Duration::from_millis(millis))
}

pub(super) fn record_last_backfill(paths: &SoldrPaths, now: SystemTime) -> std::io::Result<()> {
    let path = marker_path(paths);
    if let Some(dir) = path.parent() {
        std::fs::create_dir_all(dir)?;
    }
    atomic_write(&path, format!("{}\n", unix_millis(now)).as_bytes())
}

pub(super) fn is_due(paths: &SoldrPaths, now: SystemTime) -> bool {
    read_last_backfill(paths).is_none_or(|last| {
        now.duration_since(last)
            .unwrap_or(TOOLCHAIN_BACKFILL_INTERVAL)
            >= TOOLCHAIN_BACKFILL_INTERVAL
    })
}

/// Path equality with a best-effort canonicalization so symlinks or alternate
/// spellings do not walk the same physical home twice or misclassify the host
/// root.
fn same_path(a: &Path, b: &Path) -> bool {
    a == b
        || match (a.canonicalize(), b.canonicalize()) {
            (Ok(a), Ok(b)) => a == b,
            _ => false,
        }
}

/// Whether the caller's host `$RUSTUP_HOME` should be included in backfill.
///
/// Scoped roots (`SOLDR_SCOPE`, soldr#4308) and synthetic roots constructed
/// via `SoldrPaths::with_root(...)` (used by unit tests and explicit
/// orphaned-root maintenance) collapse `toolchain_store` into
/// `<root>/toolchain-store` under a non-home root; they must never scan or
/// hardlink the developer's real `~/.rustup`.
///
/// Production unscoped roots created via `SoldrPaths::new()` either anchor
/// `toolchain_store` outside `<root>/toolchain-store` (when `SOLDR_CACHE_DIR`
/// or `SOLDR_TOOLCHAIN_STORE` is set) or have `root == ~/.soldr`.
pub(super) fn should_include_caller_home(paths: &SoldrPaths) -> bool {
    if same_path(&paths.toolchain_store, &paths.root.join("toolchain-store"))
        || same_path(
            &paths.toolchain_store,
            &paths.unscoped_root().join("toolchain-store"),
        )
    {
        return crate::core::user_home_dir()
            .map(|home| home.join(".soldr"))
            .is_ok_and(|default_root| same_path(&paths.root, &default_root));
    }
    true
}

/// Deliberately not the CLI's `gc::rustup_homes_for_store`: that one serves an
/// explicit `soldr toolchain dedupe` and always includes the caller's home,
/// while this unattended pass must leave the real `~/.rustup` alone for scoped
/// and synthetic roots (`include_caller_home`).
///
/// Enumerate eligible rustup homes for backfill: the host caller's
/// `$RUSTUP_HOME` (when `include_caller_home` is true) and the managed
/// `<root>/rustup` home, keeping only directories with a `toolchains/` subdir
/// and deduplicating by canonical path.
pub(super) fn rustup_homes_for_backfill(
    paths: &SoldrPaths,
    include_caller_home: bool,
) -> Vec<PathBuf> {
    let mut homes = Vec::new();
    if include_caller_home {
        if let Some(caller) = crate::core::resolve_rustup_home() {
            if caller.join("toolchains").is_dir() {
                homes.push(caller);
            }
        }
    }
    let managed = paths.managed_rustup_home();
    if managed.join("toolchains").is_dir()
        && !homes.iter().any(|existing| same_path(existing, &managed))
    {
        homes.push(managed);
    }
    homes
}

/// Link every toolchain in `homes` into `store`, then drop unreferenced
/// (`nlink == 1`) store objects.
#[cfg(test)]
pub(super) fn run_for_homes(store: &Path, homes: &[PathBuf]) -> ComponentOutcome {
    run_for_homes_until(store, homes, &|| false).0
}

fn run_for_homes_until(
    store: &Path,
    homes: &[PathBuf],
    should_stop: &dyn Fn() -> bool,
) -> (ComponentOutcome, bool) {
    let mut stats = soldr_cache::toolchain_store::LinkStats::default();
    for home in homes {
        let (home_stats, completed) =
            soldr_cache::toolchain_store::link_rustup_home_until(store, home, should_stop);
        stats.add(&home_stats);
        if !completed {
            return (
                ComponentOutcome {
                    items_removed: stats.deduplicated_files,
                    bytes_reclaimed: stats.deduplicated_bytes,
                    error: None,
                },
                false,
            );
        }
    }
    if should_stop() {
        return (
            ComponentOutcome {
                items_removed: stats.deduplicated_files,
                bytes_reclaimed: stats.deduplicated_bytes,
                error: None,
            },
            false,
        );
    }
    let (removed_objects, removed_bytes) =
        soldr_cache::toolchain_store::gc_unreferenced_objects(store);
    (
        ComponentOutcome {
            items_removed: stats.deduplicated_files.saturating_add(removed_objects),
            bytes_reclaimed: stats.deduplicated_bytes.saturating_add(removed_bytes),
            error: None,
        },
        // soldr#4839: a toolchain skipped because its home was mid-mutation
        // leaves the pass incomplete, so no throttle marker is written and
        // the next maintenance pass retries it.
        stats.busy_toolchains == 0,
    )
}

/// Run toolchain dedupe backfill + unreferenced-object GC when overdue or
/// forced, persisting the throttle timestamp marker on completion. Stops
/// cooperatively without writing the marker if `should_stop` triggers (e.g.
/// daemon shutdown) so `daemon stop` / `cache shutdown` never hang on a
/// large rustup scan.
pub(super) fn run_if_due(
    paths: &SoldrPaths,
    now: SystemTime,
    force: bool,
    should_stop: &dyn Fn() -> bool,
) -> ComponentOutcome {
    if should_stop() || (!force && !is_due(paths, now)) {
        return ComponentOutcome::default();
    }
    let homes = rustup_homes_for_backfill(paths, should_include_caller_home(paths));
    let (mut outcome, completed) = run_for_homes_until(&paths.toolchain_store, &homes, should_stop);
    if !completed {
        return outcome;
    }
    if let Err(error) = record_last_backfill(paths, now) {
        kernal_api::log::tracing::warn!(%error, "could not record toolchain dedupe backfill timestamp");
        outcome.error = Some(format!("record_toolchain_dedupe_marker: {error}"));
    }
    outcome
}

#[cfg(test)]
#[path = "toolchain_backfill_tests.rs"]
mod tests;
