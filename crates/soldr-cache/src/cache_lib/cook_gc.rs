//! `[cook]` auto-GC eviction pass (issue #589).
//!
//! Owns the policy + I/O for trimming `~/.soldr/cache/cook/` against
//! the `CookConfig` knobs in `~/.soldr/config.toml`. The cargo
//! front-door auto-GC orchestrator (`gc::maybe_kick_auto_gc`) drives
//! this on a throttled cadence so cook artifacts and quarantine files
//! never accumulate without bound.
//!
//! Algorithm (in order):
//!
//! 1. Collect every `(CookKey, CookEntry)` from `cook_index_v2`.
//! 2. Group by `origin_url_normalized` (None entries form one group).
//!    Inside each group, sort by `last_used_unix_ms` desc and mark
//!    the top `cfg.keep_per_origin` as PROTECTED — they are immune
//!    to both the time bound and the size cap.
//! 3. Time bound: evict every unprotected entry where
//!    `now - last_used_unix_ms > cfg.max_age_days`.
//! 4. Quarantine cleanup at the same time bound: delete any
//!    `*.tar.zst.quarantine` file whose mtime is older than
//!    `cfg.max_age_days`. Quarantine files are already a corruption
//!    signal so they get no protection.
//! 5. Size cap: if remaining `sum(size_bytes) > cfg.max_total_gb`,
//!    evict the unprotected entry with the smallest
//!    `last_used_unix_ms` until under cap.
//!
//! Every file / SQLite error is logged via `kernal_api::log::tracing::warn!` but does
//! not bubble up — the pass is best-effort.

use crate::cache_lib::cook_archive::{artifact_path_for_sha, cook_cache_dir, unpacked_dir_for_sha};
use crate::cache_lib::{cook_db_path, cook_index};
use crate::core::{CookConfig, SoldrPaths};
use kernal_api::log::tracing;
use std::collections::HashMap;
use std::time::Duration;

/// One cook-index connection, opened once per eviction pass (soldr#5148).
type CookDb =
    crate::cache_lib::state_store::StateDbHandle<crate::cache_lib::state_store::CookDomain>;

/// One GiB in bytes.
const GIB: u64 = 1024 * 1024 * 1024;

/// One day in milliseconds.
const MS_PER_DAY: u64 = 24 * 60 * 60 * 1000;

/// One day in seconds — used for quarantine mtime comparisons.
const SECS_PER_DAY: u64 = 24 * 60 * 60;

/// Diagnostic counters returned by [`cook_evict_pass`]. Useful for
/// the auto-GC log line and unit tests.
#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub struct CookEvictReport {
    /// Total entries marked PROTECTED by `keep_per_origin`.
    pub protected: u32,
    /// Entries evicted because they exceeded the time bound.
    pub time_evicted: u32,
    /// Entries evicted because the size cap was breached.
    pub size_evicted: u32,
    /// Quarantine files deleted by the mtime sweep.
    pub quarantine_evicted: u32,
    /// Sum of `size_bytes` reclaimed across `time_evicted` +
    /// `size_evicted` (quarantine sizes are not tracked).
    pub bytes_freed: u64,
    /// Best-effort error counter — I/O failures, SQLite failures,
    /// missing-on-disk artifacts, etc.
    pub errors: u32,
}

/// Run the `[cook]` auto-GC eviction pass against `paths`.
///
/// Returns a [`CookEvictReport`] for diagnostics. All disk + SQLite
/// errors are absorbed (`kernal_api::log::tracing::warn!`) — the pass never panics or
/// bubbles a failure.
pub fn cook_evict_pass(paths: &SoldrPaths, cfg: &CookConfig) -> CookEvictReport {
    cook_evict_pass_with_absolute_age(paths, cfg, None)
}

/// Run cook GC while enforcing an optional absolute age that overrides
/// `keep_per_origin`. Daemon full maintenance supplies this bound so even the
/// newest entries in an otherwise abandoned origin eventually expire.
pub fn cook_evict_pass_with_absolute_age(
    paths: &SoldrPaths,
    cfg: &CookConfig,
    absolute_max_age: Option<Duration>,
) -> CookEvictReport {
    cook_evict_pass_yielding(paths, cfg, absolute_max_age, &|| false)
}

/// The same pass, stopping between artifacts once `give_way` holds. What it
/// leaves behind is picked up by the next pass (soldr#5310).
pub fn cook_evict_pass_yielding(
    paths: &SoldrPaths,
    cfg: &CookConfig,
    absolute_max_age: Option<Duration>,
    give_way: &dyn Fn() -> bool,
) -> CookEvictReport {
    let mut report = CookEvictReport::default();
    let now_unix_ms = current_unix_ms();
    let db_path = cook_db_path(paths);
    let cook_dir = cook_cache_dir(paths);
    if !cook_directory_is_safe(&paths.root, &cook_dir) {
        report.errors = report.errors.saturating_add(1);
        return report;
    }

    // One connection serves the whole pass: the read, every eviction, and
    // the closing checkpoint (soldr#5148).
    let (db, entries) = open_and_read_index(&db_path);

    // Group by origin (None lumps under a single empty key).
    let mut by_origin: HashMap<String, Vec<usize>> = HashMap::new();
    for (idx, (_, entry)) in entries.iter().enumerate() {
        let key = entry.origin_url_normalized.clone().unwrap_or_default();
        by_origin.entry(key).or_default().push(idx);
    }

    // Within each group, sort indices by last_used desc and mark the
    // top `keep_per_origin` as protected.
    let mut protected = vec![false; entries.len()];
    for indices in by_origin.values_mut() {
        indices.sort_by(|&a, &b| {
            entries[b]
                .1
                .last_used_unix_ms
                .cmp(&entries[a].1.last_used_unix_ms)
        });
        let keep = cfg.keep_per_origin as usize;
        for &idx in indices.iter().take(keep) {
            let absolute_expired = absolute_max_age.is_some_and(|max_age| {
                now_unix_ms.saturating_sub(entries[idx].1.last_used_unix_ms)
                    > max_age.as_millis() as u64
            });
            if absolute_expired {
                continue;
            }
            protected[idx] = true;
            report.protected = report.protected.saturating_add(1);
        }
    }

    // Time-bound eviction.
    let configured_max_age_ms = cfg.max_age_days.saturating_mul(MS_PER_DAY);
    let absolute_max_age_ms = absolute_max_age.map(|age| age.as_millis() as u64);
    let mut evicted_indices: Vec<usize> = Vec::new();
    if configured_max_age_ms > 0 || absolute_max_age_ms.is_some() {
        for (idx, (_, entry)) in entries.iter().enumerate() {
            if give_way() {
                break;
            }
            let age_ms = now_unix_ms.saturating_sub(entry.last_used_unix_ms);
            let configured_expired = configured_max_age_ms > 0 && age_ms > configured_max_age_ms;
            let absolute_expired = absolute_max_age_ms.is_some_and(|max| age_ms > max);
            if (!protected[idx] && configured_expired || absolute_expired)
                && db
                    .as_ref()
                    .is_some_and(|db| apply_eviction(db, &cook_dir, entry.sha256, &mut report))
            {
                report.time_evicted = report.time_evicted.saturating_add(1);
                report.bytes_freed = report.bytes_freed.saturating_add(entry.size_bytes);
                evicted_indices.push(idx);
            }
        }
    }

    // Quarantine sweep — same time bound, no protection.
    let configured_max_age_secs = cfg.max_age_days.saturating_mul(SECS_PER_DAY);
    let max_age_secs = absolute_max_age
        .map(|age| age.as_secs())
        .filter(|_| configured_max_age_secs == 0)
        .unwrap_or_else(|| {
            absolute_max_age
                .map(|age| age.as_secs().min(configured_max_age_secs))
                .unwrap_or(configured_max_age_secs)
        });
    if max_age_secs > 0 && !give_way() {
        report.quarantine_evicted = report.quarantine_evicted.saturating_add(sweep_quarantine(
            &cook_dir,
            max_age_secs,
            &mut report,
        ));
    }

    if let Some(db) = db.as_ref() {
        apply_size_cap(
            db,
            &cook_dir,
            &entries,
            &protected,
            evicted_indices,
            cfg.max_total_gb.saturating_mul(GIB),
            give_way,
            &mut report,
        );
        // soldr#5081: passively checkpoint `cook.sqlite3` WAL during
        // CLI/daemonless cook GC passes so its `-wal` stays bounded even when
        // no daemon is active.
        let _ = crate::cache_lib::state_store::idle_wal_checkpoint_passive_in(db, give_way);
    }
    report
}

/// Open the cook index once for a whole eviction pass and read its rows.
/// A failure is logged and yields no rows, so the quarantine sweep still runs.
fn open_and_read_index(
    db_path: &std::path::Path,
) -> (
    Option<CookDb>,
    Vec<(cook_index::CookKey, cook_index::CookEntry)>,
) {
    let db = match cook_index::open_handle(db_path) {
        Ok(db) => db,
        Err(e) => {
            tracing::warn!(error = %e, "cook_evict_pass: failed to open cook_index");
            return (None, Vec::new());
        }
    };
    match cook_index::iter_entries_in(&db) {
        Ok(entries) => (Some(db), entries),
        Err(e) => {
            tracing::warn!(error = %e, "cook_evict_pass: failed to read cook_index");
            (Some(db), Vec::new())
        }
    }
}

fn cook_directory_is_safe(root: &std::path::Path, cook_dir: &std::path::Path) -> bool {
    match std::fs::symlink_metadata(cook_dir) {
        Ok(_) => match crate::cache_lib::path_safety::validate_owned_directory(root, cook_dir) {
            Ok(_) => true,
            Err(error) => {
                tracing::warn!(error = %error, dir = %cook_dir.display(), "cook_evict_pass: unsafe cook root");
                false
            }
        },
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => true,
        Err(error) => {
            tracing::warn!(error = %error, dir = %cook_dir.display(), "cook_evict_pass: cook root probe failed");
            false
        }
    }
}

#[expect(clippy::too_many_arguments, reason = "one pass's state, one caller")]
fn apply_size_cap(
    db: &CookDb,
    cook_dir: &std::path::Path,
    entries: &[(cook_index::CookKey, cook_index::CookEntry)],
    protected: &[bool],
    evicted_indices: Vec<usize>,
    cap_bytes: u64,
    give_way: &dyn Fn() -> bool,
    report: &mut CookEvictReport,
) {
    if cap_bytes == 0 {
        return;
    }

    let mut evicted_set: std::collections::HashSet<_> = evicted_indices.into_iter().collect();
    loop {
        let total = entries
            .iter()
            .enumerate()
            .filter(|(i, _)| !evicted_set.contains(i))
            .fold(0u64, |total, (_, (_, entry))| {
                total.saturating_add(entry.size_bytes)
            });
        if total <= cap_bytes || give_way() {
            break;
        }
        let victim = entries
            .iter()
            .enumerate()
            .filter(|(i, _)| !evicted_set.contains(i) && !protected[*i])
            .min_by_key(|(_, (_, entry))| entry.last_used_unix_ms);
        let Some((idx, (_, entry))) = victim else {
            break;
        };
        if apply_eviction(db, cook_dir, entry.sha256, report) {
            report.size_evicted = report.size_evicted.saturating_add(1);
            report.bytes_freed = report.bytes_freed.saturating_add(entry.size_bytes);
        }
        // Skip failed evictions for this pass so an I/O failure cannot loop.
        evicted_set.insert(idx);
    }
}

/// Unlink `<sha256>.tar.zst` and its unpacked sealed base `unpacked/<sha256>/`,
/// then drop its `cook_index_v2` row. Keeping the row when unlink fails lets a
/// later pass retry instead of permanently orphaning an unindexed artifact.
fn apply_eviction(
    db: &CookDb,
    cook_dir: &std::path::Path,
    sha256: [u8; 32],
    report: &mut CookEvictReport,
) -> bool {
    let path = artifact_path_for_sha(cook_dir, &sha256);
    match std::fs::remove_file(&path) {
        Ok(()) => {}
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
        Err(e) => {
            tracing::warn!(error = %e, path = %path.display(), "cook_evict_pass: unlink failed");
            report.errors = report.errors.saturating_add(1);
            return false;
        }
    }
    remove_unpacked_base(cook_dir, &sha256, report);
    match cook_index::evict_in(db, &sha256) {
        Ok(removed) => removed,
        Err(e) => {
            tracing::warn!(error = %e, "cook_evict_pass: SQLite evict failed");
            report.errors = report.errors.saturating_add(1);
            false
        }
    }
}

fn remove_unpacked_base(
    cook_dir: &std::path::Path,
    sha256: &[u8; 32],
    report: &mut CookEvictReport,
) {
    let unpacked = unpacked_dir_for_sha(cook_dir, sha256);
    match crate::cache_lib::artifact_lease::remove_dir_all_exclusive(&unpacked) {
        Ok(()) => {}
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
        Err(e) => {
            tracing::warn!(
                error = %e,
                path = %unpacked.display(),
                "cook_evict_pass: unpacked base removal failed"
            );
            report.errors = report.errors.saturating_add(1);
        }
    }
}

/// Delete any `*.tar.zst.quarantine` file in `cook_dir` whose mtime
/// is older than `max_age_secs`. Returns the count of files removed.
fn sweep_quarantine(
    cook_dir: &std::path::Path,
    max_age_secs: u64,
    report: &mut CookEvictReport,
) -> u32 {
    let entries = match std::fs::read_dir(cook_dir) {
        Ok(it) => it,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return 0,
        Err(e) => {
            tracing::warn!(error = %e, dir = %cook_dir.display(), "cook_evict_pass: read_dir cook failed");
            report.errors = report.errors.saturating_add(1);
            return 0;
        }
    };
    let now = std::time::SystemTime::now();
    let mut count: u32 = 0;
    for entry in entries.flatten() {
        let path = entry.path();
        let Some(name) = path.file_name().and_then(|n| n.to_str()) else {
            continue;
        };
        if !name.ends_with(".tar.zst.quarantine") {
            continue;
        }
        let Ok(meta) = entry.metadata() else {
            continue;
        };
        let Ok(modified) = meta.modified() else {
            continue;
        };
        let age = match now.duration_since(modified) {
            Ok(d) => d,
            Err(_) => continue,
        };
        if age.as_secs() <= max_age_secs {
            continue;
        }
        match std::fs::remove_file(&path) {
            Ok(()) => count = count.saturating_add(1),
            Err(e) => {
                tracing::warn!(error = %e, path = %path.display(), "cook_evict_pass: quarantine unlink failed");
                report.errors = report.errors.saturating_add(1);
            }
        }
    }
    count
}

fn current_unix_ms() -> u64 {
    std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_millis() as u64)
        .unwrap_or(0)
}

#[cfg(test)]
mod tests {
    use super::*;
    use kernal_api::fs::TemporaryDirectory as TempDir;

    #[test]
    fn report_starts_empty_on_unseeded_state() {
        let dir = TempDir::new().expect("tempdir");
        let paths = SoldrPaths::with_root(dir.path().to_path_buf());
        paths.ensure_dirs().expect("ensure");
        let report = cook_evict_pass(&paths, &CookConfig::default());
        assert_eq!(report, CookEvictReport::default());
    }
}
