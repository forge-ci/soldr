//! Disk-pressure override target reclamation from precomputed SQLite shortlist
//! (soldr#4227, soldr#4489 §3).
//!
//! Design invariants:
//! - **Zero filesystem walks** and **zero network access** on the pressure path:
//!   candidates come exclusively from [`TargetInventory::query_pressure_shortlist`].
//! - **Per-target non-blocking locking**: NEVER gated on host-wide `build_active`
//!   or `MaintenanceLease`. A target with a live `.cargo-lock` (or pin) is
//!   skipped immediately and NEVER touched even under <5% emergency pressure.
//! - **Hysteresis**: triggers below 10% free (or `trigger_free_gb`), stops as
//!   soon as ACTUAL probed free space reaches 15% free (or `target_free_gb`).
//! - **<5% critical warning**: emits both `tracing::warn!` and an `auto-gc.log`
//!   `level=CRITICAL free_percent=<pct>` entry so low-disk emergencies are
//!   never silent (#3815).
//! - **Per-volume in-flight lock + no-progress cooldown**: repeat pressure
//!   triggers serialize per volume and back off after low-yield / zero-reclaim
//!   passes.

use super::purge::GcAllowlist;
use crate::cache_lib::artifact_lease::TreeRemoval;
use crate::cache_lib::auto_gc::{
    clamp_age_to_floor, effective_headroom_bytes, free_space_thresholds, DiskFreeProbe,
    VolumeProbe, GIB,
};
use crate::cache_lib::cargo_lock::{self, CargoLockProbe};
use crate::cache_lib::path_safety::is_link_or_reparse;
use crate::cache_lib::target_inventory::{
    is_pinned_target, volume_key_or_empty, TargetBuildRecord, TargetInventory, TargetInventoryEntry,
};
use crate::cache_lib::target_registry::{is_under_any_root, looks_like_cargo_target};
use crate::core::{AutoGcConfig, SoldrPaths};
use kernal_api::log::tracing;
use kernal_api::platform::fs::{try_lock_exclusive_owned, OwnedFileLock};
use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant};

/// Below this percentage of volume capacity, emit a loud critical low-disk
/// warning (`tracing::warn!` + `auto-gc.log` `level=CRITICAL`) (#3815, #4489 §3).
pub(super) const CRITICAL_FREE_PERCENT: f64 = 5.0;

/// Default cooldown after a zero-reclaim or low-yield pressure pass on a volume.
pub(super) const DEFAULT_NO_PROGRESS_COOLDOWN_SECS: u64 = 15 * 60;

/// Configuration for one per-volume pressure reclamation pass.
#[derive(Debug, Clone)]
pub(super) struct PressureOptions {
    pub(super) min_age_secs: u64,
    pub(super) allowlist: GcAllowlist,
    pub(super) now_unix: i64,
    pub(super) cooldown_secs: u64,
    pub(super) budget: Duration,
    pub(super) exclude_tree: Option<PathBuf>,
}

/// Structured outcome of one per-volume pressure reclamation pass.
#[derive(Debug, Clone, Default)]
#[expect(clippy::struct_excessive_bools, reason = "baseline, soldr#5136")]
pub(super) struct PressureVolumeReport {
    #[expect(
        clippy::allow_attributes,
        reason = "read in Debug diagnostics and cfg(test) assertions"
    )]
    #[allow(dead_code, reason = "identifies volume in Debug logs and unit tests")]
    pub(super) volume_key: String,
    pub(super) free_bytes_before: u64,
    pub(super) free_bytes_after: u64,
    pub(super) capacity_bytes: Option<u64>,
    pub(super) trigger_bytes: u64,
    pub(super) target_bytes: u64,
    pub(super) reclaimed_bytes: u64,
    pub(super) pruned_targets: Vec<PathBuf>,
    pub(super) removed_targets: Vec<PathBuf>,
    pub(super) skipped_targets: Vec<(PathBuf, String)>,
    pub(super) skip_totals: BTreeMap<String, SkipTotal>,
    pub(super) critical_warning_emitted: bool,
    pub(super) skipped_cooldown: bool,
    pub(super) skipped_in_flight: bool,
    pub(super) target_reached: bool,
}

/// What one pass declined for one reason.
#[derive(Debug, Clone, Copy, Default)]
pub(super) struct SkipTotal {
    pub(super) count: u64,
    /// Sum of the sizes the inventory knows.
    pub(super) bytes: u64,
    /// Skips whose size the inventory does not know.
    pub(super) unsized_count: u64,
}

/// Percentage of volume capacity currently free, or `None` if capacity is
/// unknown or zero.
pub(super) fn free_percent(free_bytes: u64, capacity_bytes: Option<u64>) -> Option<f64> {
    let cap = capacity_bytes.filter(|&c| c > 0)?;
    Some((free_bytes as f64 / cap as f64) * 100.0)
}

fn sanitize_volume_key(volume_key: &str) -> String {
    let sanitized: String = volume_key
        .chars()
        .map(|c| {
            if c.is_ascii_alphanumeric() || c == '-' || c == '_' {
                c
            } else {
                '_'
            }
        })
        .collect();
    if sanitized.is_empty() {
        "default".to_string()
    } else {
        sanitized
    }
}

fn volume_pressure_lock_path(paths: &SoldrPaths, volume_key: &str) -> PathBuf {
    paths.root.join(format!(
        "gc-pressure-{}.lock",
        sanitize_volume_key(volume_key)
    ))
}

fn volume_cooldown_path(paths: &SoldrPaths, volume_key: &str) -> PathBuf {
    paths.root.join(format!(
        ".auto_gc_pressure_cooldown_{}",
        sanitize_volume_key(volume_key)
    ))
}

/// Non-blocking per-volume lock living directly under `paths.root` (never
/// inside `build-leases/`, so builds never confuse it with build activity).
pub(super) fn try_volume_pressure_lock(
    paths: &SoldrPaths,
    volume_key: &str,
) -> Option<OwnedFileLock> {
    let path = volume_pressure_lock_path(paths, volume_key);
    if let Some(parent) = path.parent() {
        let _ = std::fs::create_dir_all(parent);
    }
    let file = std::fs::OpenOptions::new()
        .create(true)
        .truncate(false)
        .read(true)
        .write(true)
        .open(&path)
        .ok()?;
    try_lock_exclusive_owned(file).ok()
}

fn in_no_progress_cooldown(
    paths: &SoldrPaths,
    volume_key: &str,
    now_unix: i64,
    cooldown_secs: u64,
) -> bool {
    if cooldown_secs == 0 {
        return false;
    }
    let path = volume_cooldown_path(paths, volume_key);
    let Ok(text) = std::fs::read_to_string(&path) else {
        return false;
    };
    let Ok(last_unix) = text.trim().parse::<i64>() else {
        return false;
    };
    now_unix.saturating_sub(last_unix) < cooldown_secs as i64
}

fn record_no_progress_cooldown(paths: &SoldrPaths, volume_key: &str, now_unix: i64) {
    let path = volume_cooldown_path(paths, volume_key);
    if let Some(parent) = path.parent() {
        let _ = std::fs::create_dir_all(parent);
    }
    let _ = std::fs::write(&path, format!("{now_unix}\n"));
}

fn clear_no_progress_cooldown(paths: &SoldrPaths, volume_key: &str) {
    let _ = std::fs::remove_file(volume_cooldown_path(paths, volume_key));
}

fn log_line(log_path: Option<&Path>, line: &str) {
    if let Some(path) = log_path {
        let _ = super::auto::append_auto_gc_log_line(path, line);
    }
}

fn emit_critical_warning(
    volume_key: &str,
    free_bytes: u64,
    capacity_bytes: Option<u64>,
    pct: f64,
    log_path: Option<&Path>,
) {
    tracing::warn!(
        volume = %volume_key,
        free_percent = pct,
        free_bytes,
        ?capacity_bytes,
        "CRITICAL low disk space (<5% free); urgent target GC pressure active"
    );
    log_line(
        log_path,
        &format!(
            "auto-gc level=CRITICAL volume={volume_key} free_percent={pct:.2} free_gib={:.2} \
             status=low_disk_emergency message=\"volume below 5% free threshold\"",
            free_bytes as f64 / GIB as f64
        ),
    );
}

fn is_excluded_tree(candidate: &Path, excluded: &Path) -> bool {
    candidate == excluded || candidate.starts_with(excluded) || excluded.starts_with(candidate)
}

fn probe_effective_headroom<D: DiskFreeProbe>(disk: &D, probe_path: &Path) -> Option<u64> {
    let free = disk.free_bytes(probe_path)?;
    Some(effective_headroom_bytes(
        free,
        disk.quota_headroom_bytes(probe_path),
    ))
}

/// Reclaim idle targets on one pressured volume purely from the precomputed
/// SQLite shortlist (`TargetInventory::query_pressure_shortlist`), with zero
/// filesystem discovery walks and zero network access.
///
/// Revalidates path identity, allowlist, pin marker, freshness, and live
/// `.cargo-lock` right before deleting each candidate, and stops as soon as
/// actual probed free space reaches the 15% hysteresis target.
#[expect(
    clippy::too_many_arguments,
    reason = "injectable probes/hooks for deterministic tests"
)]
pub(super) fn reclaim_volume_from_shortlist<D: DiskFreeProbe>(
    paths: &SoldrPaths,
    inventory: &TargetInventory,
    volume_key: &str,
    probe_path: &Path,
    config: &AutoGcConfig,
    disk: &D,
    options: &PressureOptions,
    log_path: Option<&Path>,
    mut before_reclaim: impl FnMut(&Path),
) -> PressureVolumeReport {
    let mut report = PressureVolumeReport {
        volume_key: volume_key.to_string(),
        ..PressureVolumeReport::default()
    };

    let Some(free_before) = probe_effective_headroom(disk, probe_path) else {
        return report;
    };
    let capacity = disk.capacity_bytes(probe_path);
    let (trigger_bytes, target_bytes) = free_space_thresholds(config, capacity);
    report.free_bytes_before = free_before;
    report.free_bytes_after = free_before;
    report.capacity_bytes = capacity;
    report.trigger_bytes = trigger_bytes;
    report.target_bytes = target_bytes;

    // Never stay silent below 5% free (#3815, #4489 §3).
    if let Some(pct) = free_percent(free_before, capacity) {
        if pct < CRITICAL_FREE_PERCENT {
            emit_critical_warning(volume_key, free_before, capacity, pct, log_path);
            report.critical_warning_emitted = true;
        }
    }

    if free_before >= trigger_bytes {
        report.target_reached = free_before >= target_bytes;
        return report;
    }

    let Some(_vol_lock) = try_volume_pressure_lock(paths, volume_key) else {
        report.skipped_in_flight = true;
        log_line(
            log_path,
            &format!("auto-gc pressure volume={volume_key} status=skipped reason=volume_in_flight"),
        );
        return report;
    };

    if in_no_progress_cooldown(paths, volume_key, options.now_unix, options.cooldown_secs) {
        report.skipped_cooldown = true;
        log_line(
            log_path,
            &format!(
                "auto-gc pressure volume={volume_key} status=skipped reason=no_progress_cooldown"
            ),
        );
        return report;
    }

    let shortlist = match inventory.query_pressure_shortlist(
        volume_key,
        options.now_unix,
        options.min_age_secs,
    ) {
        Ok(rows) => rows,
        Err(error) => {
            log_line(
                log_path,
                &format!("auto-gc pressure volume={volume_key} status=error query_error={error}"),
            );
            return report;
        }
    };

    let deadline = Instant::now() + options.budget;
    let mut current_free = free_before;

    for entry in shortlist {
        current_free = probe_effective_headroom(disk, probe_path).unwrap_or(current_free);
        report.free_bytes_after = current_free;
        if current_free >= target_bytes {
            report.target_reached = true;
            break;
        }
        if Instant::now() >= deadline {
            break;
        }

        // Test seam: allows simulating a build becoming active between
        // planning and reclaim.
        before_reclaim(&entry.path);
        reclaim_one_pressure_entry(
            paths,
            inventory,
            &entry,
            options,
            deadline,
            log_path,
            &mut report,
        );

        // Decide whether to stop based on ACTUAL probed free space / quota
        // headroom, not estimated reclaimed bytes (#4227, #4579).
        current_free = probe_effective_headroom(disk, probe_path).unwrap_or(current_free);
        report.free_bytes_after = current_free;
        if current_free >= target_bytes {
            report.target_reached = true;
            break;
        }
    }

    current_free = probe_effective_headroom(disk, probe_path).unwrap_or(current_free);
    finalize_pressure_report(
        paths,
        volume_key,
        current_free,
        capacity,
        target_bytes,
        options.now_unix,
        log_path,
        &mut report,
    );
    report
}

#[expect(
    clippy::too_many_arguments,
    reason = "post-pass cooldown and critical-warning finalizer"
)]
fn finalize_pressure_report(
    paths: &SoldrPaths,
    volume_key: &str,
    current_free: u64,
    capacity: Option<u64>,
    target_bytes: u64,
    now_unix: i64,
    log_path: Option<&Path>,
    report: &mut PressureVolumeReport,
) {
    report.free_bytes_after = current_free;
    if current_free >= target_bytes {
        report.target_reached = true;
    }
    log_skip_summary(volume_key, log_path, report);

    if !report.target_reached
        && (report.reclaimed_bytes == 0 || report.free_bytes_after <= report.free_bytes_before)
    {
        record_no_progress_cooldown(paths, volume_key, now_unix);
    } else if report.reclaimed_bytes > 0 {
        clear_no_progress_cooldown(paths, volume_key);
    }

    if !report.critical_warning_emitted {
        if let Some(pct) = free_percent(report.free_bytes_after, capacity) {
            if pct < CRITICAL_FREE_PERCENT {
                emit_critical_warning(volume_key, report.free_bytes_after, capacity, pct, log_path);
                report.critical_warning_emitted = true;
            }
        }
    }
}

fn reclaim_one_pressure_entry(
    paths: &SoldrPaths,
    inventory: &TargetInventory,
    entry: &TargetInventoryEntry,
    options: &PressureOptions,
    deadline: Instant,
    log_path: Option<&Path>,
    report: &mut PressureVolumeReport,
) {
    if let Some(excluded) = options.exclude_tree.as_deref() {
        if is_excluded_tree(&entry.path, excluded) {
            record_skip(report, entry, "active_build_tree", log_path);
            return;
        }
    }

    let meta = match std::fs::symlink_metadata(&entry.path) {
        Ok(m) => m,
        Err(_) => {
            let _ = inventory.remove_entry(&entry.path);
            // Nothing is there, so no bytes were declined.
            report
                .skipped_targets
                .push((entry.path.clone(), "missing".to_string()));
            log_skip(log_path, "missing", &entry.path);
            return;
        }
    };
    if !meta.is_dir() || is_link_or_reparse(&meta) {
        record_skip(report, entry, "not_real_directory", log_path);
        return;
    }
    if !pressure_permits(paths, &options.allowlist, &entry.path) {
        record_skip(report, entry, "outside_allowlist", log_path);
        return;
    }
    if !looks_like_cargo_target(&entry.path) {
        record_skip(report, entry, "no_cargo_markers", log_path);
        return;
    }
    if is_pinned_target(&entry.path) {
        record_skip(report, entry, "pinned", log_path);
        return;
    }

    let lock_guard = match cargo_lock::probe(&entry.path) {
        Ok(CargoLockProbe::Idle(guard)) => guard,
        Ok(CargoLockProbe::Active(_)) => {
            record_skip(report, entry, "active_cargo_lock", log_path);
            return;
        }
        Err(_) => {
            record_skip(report, entry, "lock_probe_failed", log_path);
            return;
        }
    };

    // Read after the lock: probing walks the tree, and a build that ran during
    // the walk has recorded itself by now.
    if let Ok(Some(latest)) = inventory.get(&entry.path) {
        let idle = options.now_unix.saturating_sub(latest.last_build_unix);
        if idle < options.min_age_secs as i64 {
            record_skip(report, entry, "became_fresh", log_path);
            return;
        }
    }

    if try_keep_latest_prune_under_lock(&entry.path, &lock_guard, deadline, log_path, report) {
        drop(lock_guard);
        return;
    }

    let remove_result =
        super::reclaim_remove::remove_reclaimed_target(&entry.path, entry.allocated_bytes);
    drop(lock_guard);

    match remove_result {
        Ok(TreeRemoval::Removed) => {
            let _ = inventory.remove_entry(&entry.path);
            let idle_secs = options.now_unix.saturating_sub(entry.last_build_unix);
            report.reclaimed_bytes = report.reclaimed_bytes.saturating_add(entry.allocated_bytes);
            report.removed_targets.push(entry.path.clone());
            log_line(
                log_path,
                &format!(
                    "auto-gc target-gc tier=pressure action=removed path={} bytes={} idle_secs={idle_secs}",
                    entry.path.display(),
                    entry.allocated_bytes,
                ),
            );
        }
        // The row stays: the directory is still there.
        Ok(TreeRemoval::Partial {
            blocked,
            error,
            freed_bytes,
        }) => {
            report.reclaimed_bytes = report.reclaimed_bytes.saturating_add(freed_bytes);
            log_line(
                log_path,
                &format!(
                    "auto-gc target-gc tier=pressure action=removed_partial path={} bytes={freed_bytes} blocked={} error={error}",
                    entry.path.display(),
                    blocked.as_path().display(),
                ),
            );
        }
        Err(error) => {
            record_skip(report, entry, &format!("remove_failed:{error}"), log_path);
        }
    }
}

/// Prune older hash families in-place while holding Cargo's `.cargo-lock`
/// before resorting to wholesale target removal (soldr#4579 / #4489).
fn try_keep_latest_prune_under_lock(
    target_dir: &Path,
    lock_guard: &cargo_lock::CargoLockGuard,
    deadline: Instant,
    log_path: Option<&Path>,
    report: &mut PressureVolumeReport,
) -> bool {
    let prune_opts = crate::cache_lib::prune_target::PruneTargetOptions {
        target_dir: target_dir.to_path_buf(),
        dry_run: false,
        keep_latest: true,
    };
    let Ok(pruned) = crate::cache_lib::prune_target::prune_target_with_cargo_lock(
        &prune_opts,
        lock_guard,
        &|| Instant::now() >= deadline,
    ) else {
        return false;
    };
    if pruned.reclaimed_bytes == 0 {
        return false;
    }
    report.reclaimed_bytes = report
        .reclaimed_bytes
        .saturating_add(pruned.reclaimed_bytes);
    report.pruned_targets.push(target_dir.to_path_buf());
    log_line(
        log_path,
        &format!(
            "auto-gc target-gc tier=pressure action=pruned_keep_latest path={} bytes={}",
            target_dir.display(),
            pruned.reclaimed_bytes,
        ),
    );
    true
}

/// Whether the allowlist lets this tier delete `target`. Soldr's own root is
/// always its to clean. Outside it, configured roots are authoritative; with
/// none configured, a registered directory cargo itself made also qualifies.
fn pressure_permits(paths: &SoldrPaths, allowlist: &GcAllowlist, target: &Path) -> bool {
    if target != paths.root && is_under_any_root(target, std::slice::from_ref(&paths.root)) {
        return true;
    }
    match allowlist {
        GcAllowlist::Configured(roots) => is_under_any_root(target, roots),
        GcAllowlist::Default(roots) => {
            is_under_any_root(target, roots) || was_made_by_cargo(target)
        }
    }
}

/// Stronger evidence than [`looks_like_cargo_target`], whose `debug`,
/// `release` and `doc` markers also occur in ordinary directories. A source
/// tree never qualifies, even when `CARGO_TARGET_DIR` pointed at it.
fn was_made_by_cargo(dir: &Path) -> bool {
    if dir.join("Cargo.toml").exists() || dir.join(".git").exists() {
        return false;
    }
    dir.join(".rustc_info.json").is_file()
        || std::fs::read_to_string(dir.join("CACHEDIR.TAG"))
            .is_ok_and(|tag| tag.contains("created by cargo"))
}

fn record_skip(
    report: &mut PressureVolumeReport,
    entry: &TargetInventoryEntry,
    reason: &str,
    log_path: Option<&Path>,
) {
    let kind = reason.split(':').next().unwrap_or(reason);
    let total = report.skip_totals.entry(kind.to_string()).or_default();
    total.count += 1;
    total.bytes = total.bytes.saturating_add(entry.allocated_bytes);
    total.unsized_count += u64::from(entry.allocated_bytes == 0);
    report
        .skipped_targets
        .push((entry.path.clone(), reason.to_string()));
    log_skip(log_path, reason, &entry.path);
}

fn log_skip(log_path: Option<&Path>, reason: &str, path: &Path) {
    log_line(
        log_path,
        &format!(
            "auto-gc target-gc tier=pressure action=skipped:{reason} path={}",
            path.display()
        ),
    );
}

/// One line per pass saying how much was declined, and why.
fn log_skip_summary(volume_key: &str, log_path: Option<&Path>, report: &PressureVolumeReport) {
    if report.skip_totals.is_empty() {
        return;
    }
    let reasons = report
        .skip_totals
        .iter()
        .map(|(reason, total)| {
            format!(
                "{reason}:count={},bytes={},unsized={}",
                total.count, total.bytes, total.unsized_count
            )
        })
        .collect::<Vec<_>>()
        .join(";");
    log_line(
        log_path,
        &format!(
            "auto-gc target-gc tier=pressure action=skip_summary volume={volume_key} reasons={reasons}"
        ),
    );
}

/// Target volume parameters for [`run_pressure_reclaim_for_volumes`].
pub(super) struct VolumePressureRequest<'a> {
    pub(super) volume_key: &'a str,
    pub(super) probe_path: &'a Path,
    pub(super) log_path: Option<&'a Path>,
    pub(super) exclude_tree: Option<PathBuf>,
}

/// Production entry point for one pressured volume (the blocked-build path).
pub(super) fn run_pressure_reclaim_for_volume<D: DiskFreeProbe, V: VolumeProbe>(
    paths: &SoldrPaths,
    request: VolumePressureRequest<'_>,
    config: &AutoGcConfig,
    disk: &D,
    volumes: &V,
) -> PressureVolumeReport {
    let volume_key = request.volume_key.to_string();
    run_pressure_reclaim_for_volumes(paths, vec![request], config, disk, volumes)
        .pop()
        .unwrap_or_else(|| PressureVolumeReport {
            volume_key,
            ..PressureVolumeReport::default()
        })
}

/// Production entry point invoked by `gc/auto.rs` for every pressured volume,
/// returning one report per request, in order.
///
/// Uses the SQLite `target_inventory` directly when no daemon holds the root
/// lock, or an in-memory shortlist built strictly from daemon IPC registry rows
/// (zero filesystem walk!) when a daemon owns `state.sqlite3`. Either inventory
/// is opened once and serves every volume (soldr#5150).
pub(super) fn run_pressure_reclaim_for_volumes<D: DiskFreeProbe, V: VolumeProbe>(
    paths: &SoldrPaths,
    requests: Vec<VolumePressureRequest<'_>>,
    config: &AutoGcConfig,
    disk: &D,
    volumes: &V,
) -> Vec<PressureVolumeReport> {
    let now_unix = super::inventory_sync::now_unix_or_zero();
    // An unreadable config allows nothing outside soldr's root.
    let allowlist = super::purge::resolve_gc_allowlist(paths)
        .unwrap_or_else(|_| GcAllowlist::Configured(Vec::new()));
    let reclaim_all = |inventory: &TargetInventory, requests: Vec<VolumePressureRequest<'_>>| {
        requests
            .into_iter()
            .map(|request| {
                let options = PressureOptions {
                    min_age_secs: clamp_age_to_floor(config.min_age_secs, 3600),
                    allowlist: allowlist.clone(),
                    now_unix,
                    cooldown_secs: DEFAULT_NO_PROGRESS_COOLDOWN_SECS,
                    budget: super::auto::BLOCK_TIER_PRUNE_BUDGET,
                    exclude_tree: request.exclude_tree,
                };
                reclaim_volume_from_shortlist(
                    paths,
                    inventory,
                    request.volume_key,
                    request.probe_path,
                    config,
                    disk,
                    &options,
                    request.log_path,
                    |_| {},
                )
            })
            .collect::<Vec<_>>()
    };

    // Offline: reclaim from a copy, so the deletions run without the root lock.
    if let Some(offline) = super::offline_inventory::Snapshot::take(paths) {
        let reports = reclaim_all(&offline.inventory, requests);
        offline.commit(paths);
        return reports;
    }

    // Daemon owns state.sqlite3: query daemon IPC registry rows (zero FS walk)
    // and evaluate through the exact same shortlist reclaimer.
    let wanted: Vec<String> = requests
        .iter()
        .map(|request| request.volume_key.to_string())
        .collect();
    let rows_paths = paths.clone();
    let Some(inventory) = pressure_inventory_from_daemon(&wanted, volumes, now_unix, move || {
        super::daemon_registry_rows(&rows_paths)
    }) else {
        return requests
            .iter()
            .map(|request| PressureVolumeReport {
                volume_key: request.volume_key.to_string(),
                ..PressureVolumeReport::default()
            })
            .collect();
    };
    let reports = reclaim_all(&inventory, requests);
    let removed: Vec<PathBuf> = reports
        .iter()
        .flat_map(|report| report.removed_targets.iter().cloned())
        .collect();
    if !removed.is_empty() {
        let _ = super::daemon_remove_registry_rows(paths, removed);
    }
    reports
}

/// The shortlist while a daemon owns the registry.
fn pressure_inventory_from_daemon<V: VolumeProbe>(
    wanted: &[String],
    volumes: &V,
    now_unix: i64,
    registry: impl Fn() -> Result<Vec<crate::cache_lib::target_registry::TargetRow>, crate::core::SoldrError>
        + Send
        + 'static,
) -> Option<TargetInventory> {
    let mut inventory = TargetInventory::open_in_memory().ok()?;
    if let Ok(rows) = registry() {
        let records: Vec<TargetBuildRecord> = rows
            .into_iter()
            .filter_map(|row| {
                let row_vol = volumes
                    .volume_key(&row.path)
                    .unwrap_or_else(|| volume_key_or_empty(&row.path));
                if !wanted.contains(&row_vol) {
                    return None;
                }
                Some(TargetBuildRecord {
                    is_linked_worktree: crate::cache_lib::gc::in_linked_git_worktree(&row.path),
                    path: row.path,
                    volume_key: row_vol,
                    last_build_unix: row.last_used,
                    allocated_bytes: 0,
                })
            })
            .collect();
        let _ = inventory.record_build_many(&records, now_unix);
    }
    super::offline_inventory::follow_registry(&mut inventory, registry);
    Some(inventory)
}

#[cfg(test)]
#[path = "pressure_tests.rs"]
mod tests;

#[cfg(test)]
#[path = "pressure_allowlist_tests.rs"]
mod allowlist_tests;

#[cfg(test)]
#[path = "pressure_readonly_tests.rs"]
mod readonly_tests;
