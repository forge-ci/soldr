// Age-based eviction of idle workspace `target/` directories and registered
// private `SOLDR_CACHE_DIR` roots (soldr#4031, soldr#4489 §2 & §4).
//
// Spec §2 invariants:
// - Default idle threshold is 3 days (`auto_gc.stale_target_days`, 0 = off).
// - Idle age is measured from soldr's own last-build record (`last_build_unix`
//   in `target_inventory` / `target_registry`), NOT directory mtime!
// - Full `target/` directory is removed once idle >= threshold; source is
//   never touched.
// - Per-target non-blocking locking (`cargo_lock::probe` + `.soldr-gc-pin`):
//   NEVER blocked by host-wide `build_active` / `MaintenanceLease`.
// - Ranked by verified merge evidence first, then linked worktree, oldest,
//   and largest.
// - Idle registered private `SOLDR_CACHE_DIR` roots are also reclaimed after
//   the same idle threshold (never the active root, never `~/.soldr`, never a
//   root with a live daemon or active build lease).

/// How often the stale-target pass may run (once a day).
const STALE_TARGET_THROTTLE_SECONDS: u64 = 24 * 60 * 60;

fn stale_target_marker_path(paths: &SoldrPaths) -> std::path::PathBuf {
    paths.root.join(".auto_gc_stale_targets_marker")
}

/// Single-flight lock for cross-root target discovery/purge/dedupe passes
/// (soldr#4209). Deliberately lives directly under `paths.root` rather than
/// `build-leases/` because `build_active::any_active` treats any locked file
/// under `build-leases/` as an active build.
fn target_pass_lock_path(paths: &SoldrPaths) -> std::path::PathBuf {
    paths.root.join("gc-target-pass.lock")
}

fn try_target_pass_lock(
    paths: &SoldrPaths,
    log_path: &std::path::Path,
) -> Option<kernal_api::platform::fs::OwnedFileLock> {
    let path = target_pass_lock_path(paths);
    if let Some(parent) = path.parent() {
        let _ = std::fs::create_dir_all(parent);
    }
    let file = match std::fs::OpenOptions::new()
        .create(true)
        .truncate(false)
        .read(true)
        .write(true)
        .open(&path)
    {
        Ok(file) => file,
        Err(error) => {
            kernal_api::log::tracing::warn!(%error, "auto-GC target pass lock open failed");
            return None;
        }
    };
    match kernal_api::platform::fs::try_lock_exclusive_owned(file) {
        Ok(lock) => Some(lock),
        Err(error) if crate::cache_lib::cargo_lock::lock_is_held(&error) => {
            let _ = append_auto_gc_log_line(
                log_path,
                "auto-gc status=deferred reason=target_pass_in_flight",
            );
            None
        }
        Err(error) => {
            kernal_api::log::tracing::warn!(%error, "auto-GC target pass lock failed");
            None
        }
    }
}

/// Eviction age in seconds for `stale_target_days`, or `None` when the
/// pass is disabled. Never below the configured `min_age_secs` floor.
fn stale_target_age_secs(config: &crate::core::AutoGcConfig) -> Option<u64> {
    if config.stale_target_days == 0 {
        return None;
    }
    Some(
        config
            .stale_target_days
            .saturating_mul(24 * 60 * 60)
            .max(config.min_age_secs),
    )
}

#[derive(Debug, Default)]
struct StaleTargetsReport {
    reclaimed_bytes: u64,
    removed_targets: Vec<std::path::PathBuf>,
    skipped_targets: Vec<(std::path::PathBuf, String)>,
    removed_private_roots: Vec<std::path::PathBuf>,
    skipped_private_roots: Vec<(std::path::PathBuf, String)>,
}

/// Daily pass: inventory reconciliation, stale-target eviction (Spec §2),
/// idle private `SOLDR_CACHE_DIR` root eviction (Spec §4), then cross-worktree
/// dedupe of surviving targets.
fn run_stale_target_pass(
    paths: &SoldrPaths,
    config: &crate::core::AutoGcConfig,
    log_path: &std::path::Path,
) {
    let age_secs = stale_target_age_secs(config);
    if age_secs.is_none() && !config.dedupe_targets {
        return;
    }
    let marker = stale_target_marker_path(paths);
    if !auto_gc_throttle_expired(&marker, STALE_TARGET_THROTTLE_SECONDS) {
        return;
    }
    let Some(_target_pass_lock) = try_target_pass_lock(paths, log_path) else {
        return;
    };
    let _ = touch_auto_gc_marker(&marker);

    let now_unix = super::inventory_sync::now_unix_or_zero();
    let _sync = super::inventory_sync::reconcile_inventory_offline(paths, now_unix);

    let (targets, _discovered) = collect_workspace_targets(paths);
    if targets.is_empty() {
        let _ = append_auto_gc_log_line(
            log_path,
            "auto-gc stale-targets skipped=true reason=no_workspace_targets",
        );
    }

    if let Some(age_secs) = age_secs {
        let report = reclaim_stale_targets_and_private_roots(paths, age_secs, now_unix, log_path);
        let _ = append_auto_gc_log_line(
            log_path,
            &format!(
                "auto-gc stale-targets days={} reclaimed_bytes={} candidates={} skipped={} private_roots_removed={}",
                config.stale_target_days,
                report.reclaimed_bytes,
                report.removed_targets.len(),
                report.skipped_targets.len(),
                report.removed_private_roots.len(),
            ),
        );
    }

    if config.dedupe_targets {
        // An empty target inventory can still leave unreferenced blobs in
        // the store after worktrees were removed. The dedupe pass also
        // prunes that store, so it must run even with no surviving targets.
        let survivors: Vec<_> = targets.into_iter().filter(|t| t.is_dir()).collect();
        let opts = super::target_dedupe::DedupeOptions::for_paths(paths, config.min_age_secs);
        let report = super::target_dedupe::dedupe_targets(&survivors, &opts);
        let _ = append_auto_gc_log_line(
            log_path,
            &format!(
                "auto-gc dedupe-targets targets={} active_skipped={} saved_bytes={} hardlinked={} reflinked={} stored={} pruned={} errors={}",
                report.targets_scanned,
                report.targets_skipped_active,
                report.bytes_saved,
                report.files_hardlinked,
                report.files_reflinked,
                report.files_added_to_store,
                report.blobs_pruned,
                report.errors,
            ),
        );
    }
}

/// Reclaim stale targets (measured from soldr's `last_build_unix`, NOT
/// directory mtime) and idle registered private `SOLDR_CACHE_DIR` roots.
/// Uses per-target non-blocking locking — never gated on host-wide
/// `build_active` / `MaintenanceLease`.
fn reclaim_stale_targets_and_private_roots(
    paths: &SoldrPaths,
    stale_age_secs: u64,
    now_unix: i64,
    log_path: &std::path::Path,
) -> StaleTargetsReport {
    let dev_roots = match resolve_gc_dev_roots(paths) {
        Ok(roots) => roots,
        Err(error) => {
            tracing::error!(%error, "refusing stale target cleanup with invalid soldr config");
            return StaleTargetsReport::default();
        }
    };

    // Offline: reclaim from a copy, so the deletions run without the root lock.
    if let Some(offline) = super::offline_inventory::Snapshot::take(paths) {
        let report = reclaim_stale_from_inventory(
            paths,
            &offline.inventory,
            &dev_roots,
            stale_age_secs,
            now_unix,
            log_path,
        );
        offline.commit(paths);
        return report;
    }

    // Daemon owns state.sqlite3: query daemon IPC registry rows + discovered
    // targets and apply the exact same last-build-record age rule.
    let Ok(inventory) = crate::cache_lib::target_inventory::TargetInventory::open_in_memory()
    else {
        return StaleTargetsReport::default();
    };
    // Without the registry only directory times are left, and those say
    // nothing about the last build: delete nothing.
    let live_rows = match super::daemon_registry_rows(paths) {
        Ok(rows) => rows,
        Err(error) => {
            tracing::warn!(%error, "skipping stale target cleanup: registry unreadable");
            return StaleTargetsReport::default();
        }
    };
    let known: Vec<_> = live_rows.clone();
    for row in live_rows {
        let _ = inventory.record_build(
            &row.path,
            &crate::cache_lib::target_inventory::volume_key_or_empty(&row.path),
            row.last_used,
            0,
            crate::cache_lib::gc::in_linked_git_worktree(&row.path),
        );
    }
    let discovered = super::discovery::discovered_target_rows(
        &dev_roots,
        super::discovery::AUTO_GC_DISCOVERY_MAX_DEPTH,
        &known,
    );
    for row in discovered {
        let _ = inventory.upsert_discovered(
            &crate::cache_lib::target_inventory::TargetBuildRecord {
                volume_key: crate::cache_lib::target_inventory::volume_key_or_empty(&row.path),
                last_build_unix: row.last_used,
                allocated_bytes: 0,
                is_linked_worktree: crate::cache_lib::gc::in_linked_git_worktree(&row.path),
                path: row.path,
            },
            now_unix,
        );
    }
    let report = reclaim_stale_from_inventory(
        paths,
        &inventory,
        &dev_roots,
        stale_age_secs,
        now_unix,
        log_path,
    );
    if !report.removed_targets.is_empty() {
        let _ = super::daemon_remove_registry_rows(paths, report.removed_targets.clone());
    }
    report
}

fn reclaim_stale_from_inventory(
    paths: &SoldrPaths,
    inventory: &crate::cache_lib::target_inventory::TargetInventory,
    dev_roots: &[std::path::PathBuf],
    stale_age_secs: u64,
    now_unix: i64,
    log_path: &std::path::Path,
) -> StaleTargetsReport {
    let mut report = StaleTargetsReport::default();
    let candidates = inventory
        .query_stale_candidates(now_unix, stale_age_secs)
        .unwrap_or_default();

    for entry in candidates {
        reclaim_one_stale_target(
            inventory,
            &entry,
            dev_roots,
            stale_age_secs,
            now_unix,
            log_path,
            &mut report,
        );
    }

    reclaim_idle_private_roots(paths, inventory, stale_age_secs, now_unix, log_path, &mut report);
    report
}

fn reclaim_one_stale_target(
    inventory: &crate::cache_lib::target_inventory::TargetInventory,
    entry: &crate::cache_lib::target_inventory::TargetInventoryEntry,
    dev_roots: &[std::path::PathBuf],
    stale_age_secs: u64,
    now_unix: i64,
    log_path: &std::path::Path,
    report: &mut StaleTargetsReport,
) {
    use crate::cache_lib::cargo_lock::{self, CargoLockProbe};
    use crate::cache_lib::path_safety::is_link_or_reparse;
    use crate::cache_lib::target_inventory::is_pinned_target;
    use crate::cache_lib::target_registry::{
        directory_size, is_under_any_root, looks_like_cargo_target,
    };

    let idle_secs = now_unix.saturating_sub(entry.last_build_unix);
    let meta = match std::fs::symlink_metadata(&entry.path) {
        Ok(m) => m,
        Err(_) => {
            let _ = inventory.remove_entry(&entry.path);
            return;
        }
    };
    if !meta.is_dir() || is_link_or_reparse(&meta) {
        report
            .skipped_targets
            .push((entry.path.clone(), "not_real_directory".to_string()));
        return;
    }
    if !dev_roots.is_empty() && !is_under_any_root(&entry.path, dev_roots) {
        record_stale_skip(report, &entry.path, "outside_allowlist", idle_secs, log_path);
        return;
    }
    if !looks_like_cargo_target(&entry.path) {
        report
            .skipped_targets
            .push((entry.path.clone(), "no_cargo_markers".to_string()));
        return;
    }
    if is_pinned_target(&entry.path) {
        record_stale_skip(report, &entry.path, "pinned", idle_secs, log_path);
        return;
    }
    let lock_guard = match cargo_lock::probe(&entry.path) {
        Ok(CargoLockProbe::Idle(guard)) => guard,
        Ok(CargoLockProbe::Active(_)) => {
            record_stale_skip(report, &entry.path, "active_cargo_lock", idle_secs, log_path);
            return;
        }
        Err(_) => {
            report
                .skipped_targets
                .push((entry.path.clone(), "lock_probe_failed".to_string()));
            return;
        }
    };

    // Read after the lock: probing walks the tree, and a build that ran during
    // the walk has recorded itself by now.
    if let Ok(Some(latest)) = inventory.get(&entry.path) {
        if now_unix.saturating_sub(latest.last_build_unix) < stale_age_secs as i64 {
            report
                .skipped_targets
                .push((entry.path.clone(), "became_fresh".to_string()));
            return;
        }
    }
    let bytes = if entry.allocated_bytes > 0 {
        entry.allocated_bytes
    } else {
        directory_size(&entry.path)
    };
    let removed = super::reclaim_remove::remove_reclaimed_dir(&entry.path);
    drop(lock_guard);

    match removed {
        Ok(()) => {
            let _ = inventory.remove_entry(&entry.path);
            report.reclaimed_bytes = report.reclaimed_bytes.saturating_add(bytes);
            report.removed_targets.push(entry.path.clone());
            let _ = append_auto_gc_log_line(
                log_path,
                &format!(
                    "auto-gc target-gc tier=stale action=removed path={} bytes={bytes} idle_secs={idle_secs}",
                    entry.path.display()
                ),
            );
        }
        Err(error) => {
            report
                .skipped_targets
                .push((entry.path.clone(), format!("remove_failed:{error}")));
        }
    }
}

fn record_stale_skip(
    report: &mut StaleTargetsReport,
    path: &std::path::Path,
    reason: &str,
    idle_secs: i64,
    log_path: &std::path::Path,
) {
    report
        .skipped_targets
        .push((path.to_path_buf(), reason.to_string()));
    let _ = append_auto_gc_log_line(
        log_path,
        &format!(
            "auto-gc target-gc tier=stale action=skipped:{reason} path={} idle_secs={idle_secs}",
            path.display()
        ),
    );
}

/// Reclaim idle registered private `SOLDR_CACHE_DIR` roots (Spec §2 & §4).
/// Never touches the active root, default `~/.soldr`, pinned roots, symlinks,
/// or any root with a live daemon or active build lease.
fn reclaim_idle_private_roots(
    active_paths: &SoldrPaths,
    inventory: &crate::cache_lib::target_inventory::TargetInventory,
    stale_age_secs: u64,
    now_unix: i64,
    log_path: &std::path::Path,
    report: &mut StaleTargetsReport,
) {
    use crate::cache_lib::path_safety::is_link_or_reparse;
    use crate::cache_lib::target_inventory::GC_PIN_FILE;
    use crate::cache_lib::target_registry::directory_size;

    let idle_roots = inventory
        .query_idle_private_roots(now_unix, stale_age_secs)
        .unwrap_or_default();
    let default_home_soldr = crate::core::user_home_dir().ok().map(|h| h.join(".soldr"));

    for entry in idle_roots {
        let root = &entry.root_path;
        let meta = match std::fs::symlink_metadata(root) {
            Ok(m) => m,
            Err(_) => {
                let _ = inventory.remove_private_root(root);
                continue;
            }
        };
        if !meta.is_dir() || is_link_or_reparse(&meta) {
            report
                .skipped_private_roots
                .push((root.clone(), "not_real_directory".to_string()));
            continue;
        }
        if paths_overlap(root, &active_paths.root) {
            report
                .skipped_private_roots
                .push((root.clone(), "active_root".to_string()));
            continue;
        }
        if default_home_soldr
            .as_deref()
            .is_some_and(|home_root| paths_overlap(root, home_root))
        {
            report
                .skipped_private_roots
                .push((root.clone(), "default_home_root".to_string()));
            continue;
        }
        if root.join(GC_PIN_FILE).exists() {
            report
                .skipped_private_roots
                .push((root.clone(), "pinned".to_string()));
            continue;
        }
        if !looks_like_soldr_root(root) {
            report
                .skipped_private_roots
                .push((root.clone(), "not_soldr_root".to_string()));
            continue;
        }

        let candidate_paths = SoldrPaths::with_root(root.clone());
        if crate::daemon::lifecycle::claimed_daemon_occupies_route(&candidate_paths).is_some() {
            report
                .skipped_private_roots
                .push((root.clone(), "daemon_live".to_string()));
            continue;
        }
        let owner_guard = match crate::daemon::lifecycle::OfflineRootGuard::try_acquire(&candidate_paths) {
            Ok(Some(guard)) => guard,
            Ok(None) | Err(_) => {
                report
                    .skipped_private_roots
                    .push((root.clone(), "root_owner_busy".to_string()));
                continue;
            }
        };
        if crate::cache_lib::build_active::any_active(&candidate_paths).unwrap_or(true) {
            drop(owner_guard);
            report
                .skipped_private_roots
                .push((root.clone(), "build_lease_active".to_string()));
            continue;
        }

        // A build may have used this root, and finished, since it was listed.
        let fresh = match inventory.private_root_last_used(root) {
            Ok(Some(last_used)) => now_unix.saturating_sub(last_used) < stale_age_secs as i64,
            Ok(None) => false,
            Err(_) => true,
        };
        if fresh {
            report
                .skipped_private_roots
                .push((root.clone(), "became_fresh".to_string()));
            continue;
        }

        let bytes = if entry.allocated_bytes > 0 {
            entry.allocated_bytes
        } else {
            directory_size(root)
        };
        // Release the OS lock file inside `root` before deleting so Windows
        // does not reject directory removal with a sharing violation.
        drop(owner_guard);

        match super::reclaim_remove::remove_reclaimed_dir(root) {
            Ok(()) => {
                let _ = inventory.remove_private_root(root);
                report.reclaimed_bytes = report.reclaimed_bytes.saturating_add(bytes);
                report.removed_private_roots.push(root.clone());
                let idle_secs = now_unix.saturating_sub(entry.last_used_unix);
                let _ = append_auto_gc_log_line(
                    log_path,
                    &format!(
                        "auto-gc private-root action=removed path={} bytes={bytes} idle_secs={idle_secs}",
                        root.display()
                    ),
                );
            }
            Err(error) => {
                report
                    .skipped_private_roots
                    .push((root.clone(), format!("remove_failed:{error}")));
            }
        }
    }
}

fn looks_like_soldr_root(root: &std::path::Path) -> bool {
    const MARKERS: &[&str] = &[
        "cache",
        "bin",
        "state.sqlite3",
        "build-leases",
        "logs",
        "config.toml",
    ];
    MARKERS.iter().any(|m| root.join(m).exists())
}

fn paths_overlap(a: &std::path::Path, b: &std::path::Path) -> bool {
    let ca = std::fs::canonicalize(a).unwrap_or_else(|_| a.to_path_buf());
    let cb = std::fs::canonicalize(b).unwrap_or_else(|_| b.to_path_buf());
    ca == cb || ca.starts_with(&cb) || cb.starts_with(&ca)
}

/// Registered workspace targets plus targets discovered under the GC
/// allowlist roots. Returns all paths and the discovered rows separately
/// (the purge path needs the latter to trust unregistered dirs).
pub(super) fn collect_workspace_targets(
    paths: &SoldrPaths,
) -> (
    Vec<std::path::PathBuf>,
    Vec<crate::cache_lib::target_registry::TargetRow>,
) {
    let registered: Vec<std::path::PathBuf> = enumerate_auto_gc_paths(paths)
        .into_iter()
        .filter(|entry| {
            matches!(
                entry.kind,
                crate::cache_lib::auto_gc::AutoGcPathKind::WorkspaceTarget
            )
        })
        .map(|entry| entry.path)
        .collect();
    let known: Vec<_> = registered
        .iter()
        .map(|path| crate::cache_lib::target_registry::TargetRow {
            path: path.clone(),
            last_used: 0,
        })
        .collect();
    let roots = super::discovery::resolve_inventory_discovery_roots(paths).unwrap_or_default();
    let discovered = super::discovery::discovered_target_rows(
        &roots,
        super::discovery::AUTO_GC_DISCOVERY_MAX_DEPTH,
        &known,
    );
    let mut targets = registered;
    targets.extend(discovered.iter().map(|row| row.path.clone()));
    (targets, discovered)
}
