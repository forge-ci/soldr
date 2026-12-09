// Age-based eviction of idle workspace `target/` directories (soldr#4031).
//
// Disk-pressure tier 2 only reclaims targets once a volume is already short
// on space, so a box with plenty of headroom kept every idle agent
// worktree's `target/` forever (one was 86G). `auto_gc.stale_target_days`
// (default 14, `0` = off) runs an unconditional pass: any registered or
// discovered target unused for that many days is deleted through the same
// guarded purge path tier 2 uses (allowlist roots — `~/dev` and
// `~/.clud/worktrees` by default — active-build guards, min age, 256M
// floor, bounded budget). The surviving targets then get the soldr#4033
// content-addressed dedupe pass (`auto_gc.dedupe_targets`, default on).
// The filesystem discovery walk is costly, so the pass runs at most once
// per `STALE_TARGET_THROTTLE_SECONDS`.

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

/// Daily pass: stale-target eviction, then cross-worktree dedupe of the
/// targets that survive it.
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

    let (targets, discovered) = collect_workspace_targets(paths);
    if targets.is_empty() {
        let _ = append_auto_gc_log_line(
            log_path,
            "auto-gc stale-targets skipped=true reason=no_workspace_targets",
        );
    }
    if let Some(age_secs) = age_secs.filter(|_| !targets.is_empty()) {
        let outcome = run_soldr_target_purge_background(
            paths,
            &targets,
            discovered,
            age_secs,
            Some(log_path),
        );
        let _ = append_auto_gc_log_line(
            log_path,
            &format!(
                "auto-gc stale-targets days={} reclaimed_bytes={} candidates={} skipped={}",
                config.stale_target_days, outcome.reclaimed, outcome.candidates, outcome.skipped,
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
    let roots = resolve_gc_dev_roots(paths).unwrap_or_default();
    let discovered = super::discovery::discovered_target_rows(
        &roots,
        super::discovery::AUTO_GC_DISCOVERY_MAX_DEPTH,
        &known,
    );
    let mut targets = registered;
    targets.extend(discovered.iter().map(|row| row.path.clone()));
    (targets, discovered)
}
