//! Unit and daemon-pass tests for [`super`] (soldr#3809, soldr#4489 Spec §0 & §1).

use super::*;
use crate::daemon::maintenance::{
    run_once, MaintenanceActivity, MaintenanceContext, MaintenanceKind, MaintenanceStatus,
    ShutdownSignal,
};
use crate::zccache_embedded::SoldrZccacheService;
use std::sync::Arc;

fn test_daemon_identity() -> running_process::broker::backend_handle::DaemonProcess {
    let endpoint = running_process::broker::protocol::Endpoint {
        namespace_id: "shared".into(),
        path: "soldr-maintenance-eager-prune".into(),
    };
    running_process::broker::backend_handle::DaemonProcess::current_process(endpoint, Some(30))
        .expect("current-process identity")
}

fn seed_prunable_target(
    target: &Path,
    crate_name: &str,
    old_unix: u64,
    new_unix: u64,
) -> (PathBuf, PathBuf, PathBuf, PathBuf) {
    let old_rlib = target
        .join("debug")
        .join("deps")
        .join(format!("lib{crate_name}-1111111111111111.rlib"));
    let new_rlib = target
        .join("debug")
        .join("deps")
        .join(format!("lib{crate_name}-2222222222222222.rlib"));
    let old_fp = target
        .join("debug")
        .join(".fingerprint")
        .join(format!("{crate_name}-1111111111111111"))
        .join("invoked.timestamp");
    let new_fp = target
        .join("debug")
        .join(".fingerprint")
        .join(format!("{crate_name}-2222222222222222"))
        .join("invoked.timestamp");
    let old_inc = target
        .join("debug")
        .join("incremental")
        .join(format!("{crate_name}-1oldbase36zzz"))
        .join("s-100-working")
        .join("dep-graph.bin");
    let new_inc = target
        .join("debug")
        .join("incremental")
        .join(format!("{crate_name}-2newbase36zzz"))
        .join("s-200-working")
        .join("dep-graph.bin");

    for (path, payload, ts) in [
        (&old_rlib, vec![0xAAu8; 4096], old_unix),
        (&new_rlib, vec![0xBBu8; 4096], new_unix),
        (&old_fp, vec![0u8; 8], old_unix),
        (&new_fp, vec![0u8; 8], new_unix),
        (&old_inc, vec![0xCCu8; 2048], old_unix),
        (&new_inc, vec![0xDDu8; 2048], new_unix),
    ] {
        std::fs::create_dir_all(path.parent().expect("parent")).expect("create dir");
        std::fs::write(path, payload).expect("write fixture file");
        let when = UNIX_EPOCH + Duration::from_secs(ts);
        kernal_api::fs::set_file_mtime(path, kernal_api::fs::FileTime::from_system_time(when))
            .expect("set file mtime");
    }
    (old_rlib, new_rlib, old_inc, new_inc)
}

/// soldr#3809: legacy maintenance-status-v1.json files written before the
/// `eager_prune` field existed still deserialize cleanly.
#[test]
fn old_status_json_without_eager_prune_deserializes() {
    let status = MaintenanceStatus {
        schema_version: 2,
        owning_root: "/tmp/owned".to_string(),
        daemon_identity: "soldr-daemon:test".to_string(),
        embedded_cache_root: "/tmp/owned/cache".to_string(),
        disk_policy: crate::zccache_embedded::EmbeddedDiskPolicy {
            source: "default".to_string(),
            max_cache_bytes: Some(1 << 30),
            max_cache_percent: None,
        },
        attempted_at_ms: 100,
        successful_at_ms: Some(100),
        last_full_at_ms: None,
        kind: MaintenanceKind::Pressure,
        deferred_reason: None,
        filesystem_capacity_bytes: None,
        filesystem_free_bytes: None,
        filesystem_free_percent: None,
        zccache: None,
        zccache_error: None,
        zccache_measured_at_ms: None,
        cook: ComponentOutcome::default(),
        history: ComponentOutcome::default(),
        pep517_targets: ComponentOutcome::default(),
        pep517_wheels: ComponentOutcome::default(),
        trash: ComponentOutcome::default(),
        workspace_targets: ComponentOutcome::default(),
        daemon_events: ComponentOutcome::default(),
        verdicts: ComponentOutcome::default(),
        legacy_zccache: ComponentOutcome::default(),
        toolchain_store: ComponentOutcome::default(),
        dylint_libraries: ComponentOutcome::default(),
        cargo_targets: ComponentOutcome::default(),
        retired_versions: ComponentOutcome::default(),
        eager_prune: ComponentOutcome::default(),
        retired_store_bytes: None,
        retired_store_count: None,
        consecutive_full_deferrals: 0,
    };
    let mut legacy = serde_json::to_value(status).expect("encode");
    let object = legacy.as_object_mut().expect("status object");
    assert!(
        object.remove("eager_prune").is_some(),
        "eager_prune must be serialized"
    );
    let decoded: MaintenanceStatus = serde_json::from_value(legacy).expect("old status decodes");
    assert_eq!(decoded.eager_prune, ComponentOutcome::default());
}

/// soldr#3809: idle threshold respected (10m untouched, 2h pruned), newest
/// incremental session preserved, 15m throttle enforced, and structured lines
/// written to `auto-gc.log`.
#[test]
fn eager_prune_respects_idle_threshold_and_15m_throttle() {
    let temp = kernal_api::fs::TemporaryDirectory::new().expect("tempdir");
    let paths = SoldrPaths::with_root(temp.path().join("owned"));
    let db_path = crate::cache_lib::targets_db_path(&paths);
    let now_secs: u64 = 1_750_000_000;
    let now = UNIX_EPOCH + Duration::from_secs(now_secs);

    let recent_target = temp.path().join("recent-repo").join("target");
    let (recent_old, recent_new, _, _) = seed_prunable_target(
        &recent_target,
        "recent",
        now_secs - 1_200,
        now_secs - 600, // 10 min ago
    );

    let idle_target = temp.path().join("idle-repo").join("target");
    let (idle_old, idle_new, idle_old_inc, idle_new_inc) = seed_prunable_target(
        &idle_target,
        "idle",
        now_secs - 10_800,
        now_secs - 7_200, // 2 hours ago
    );

    {
        let registry = TargetRegistry::open(&db_path).expect("open registry");
        registry
            .upsert_with_time(&recent_target, (now_secs - 600) as i64)
            .expect("seed recent");
        registry
            .upsert_with_time(&idle_target, (now_secs - 7_200) as i64)
            .expect("seed idle");
    }

    let first = run_if_due(
        &paths,
        &crate::cache_lib::state_store::DbPath::new(db_path.clone()),
        now,
        false,
        &|| false,
    );
    assert_eq!(first.error, None);
    assert!(
        first.items_removed >= 3,
        "stale rlib + fp + inc pruned: {first:?}"
    );
    assert!(first.bytes_reclaimed >= 4096 + 2048);

    // Recent repo (10 min old) untouched.
    assert!(recent_old.exists(), "10m-old target must remain untouched");
    assert!(recent_new.exists());

    // Idle repo (2 h old) kept newest rlib + newest incremental session, dropped stale ones.
    assert!(!idle_old.exists(), "stale rlib must be pruned");
    assert!(idle_new.exists(), "newest rlib must survive");
    assert!(
        !idle_old_inc.exists(),
        "stale incremental session must be pruned"
    );
    assert!(
        idle_new_inc.exists(),
        "newest incremental session must survive"
    );

    // Structured auto-gc.log records both pruned and skipped targets.
    let log_text = std::fs::read_to_string(crate::cache_lib::auto_gc_log_path(&paths))
        .expect("read auto-gc.log");
    assert!(log_text.contains("action=pruned"), "{log_text}");
    assert!(
        log_text.contains("action=skipped:idle_below_threshold"),
        "{log_text}"
    );

    // Within 15 min throttle window -> no-op even when another target becomes idle.
    let t_within = now + Duration::from_secs(5 * 60);
    assert!(!is_due(&paths, t_within));
    let throttled = run_if_due(
        &paths,
        &crate::cache_lib::state_store::DbPath::new(db_path.clone()),
        t_within,
        false,
        &|| false,
    );
    assert_eq!(throttled, ComponentOutcome::default());

    // After 15 min -> due again.
    let t_after = now + EAGER_PRUNE_INTERVAL;
    assert!(is_due(&paths, t_after));
}

/// soldr#3809: `[prune] enabled = false` disables eager pruning completely.
#[test]
fn eager_prune_honors_disabled_config() {
    let temp = kernal_api::fs::TemporaryDirectory::new().expect("tempdir");
    let paths = SoldrPaths::with_root(temp.path().join("owned"));
    std::fs::create_dir_all(&paths.root).expect("root");
    std::fs::write(&paths.config_file, "[prune]\nenabled = false\n").expect("config");

    let db_path = crate::cache_lib::targets_db_path(&paths);
    let now_secs: u64 = 1_750_000_000;
    let now = UNIX_EPOCH + Duration::from_secs(now_secs);

    let idle_target = temp.path().join("idle-repo").join("target");
    let (idle_old, idle_new, _, _) =
        seed_prunable_target(&idle_target, "idle", now_secs - 10_800, now_secs - 7_200);
    {
        let registry = TargetRegistry::open(&db_path).expect("open registry");
        registry
            .upsert_with_time(&idle_target, (now_secs - 7_200) as i64)
            .expect("seed idle");
    }

    let outcome = run_if_due(
        &paths,
        &crate::cache_lib::state_store::DbPath::new(db_path.clone()),
        now,
        true,
        &|| false,
    );
    assert_eq!(outcome, ComponentOutcome::default());
    assert!(
        idle_old.exists(),
        "disabled config must leave stale artifacts alone"
    );
    assert!(idle_new.exists());
}

/// soldr#4489 Acceptance Criterion #1: an active build in checkout A
/// (holding both host-wide `BuildActivityLease` and per-target `TargetBuildLease`)
/// does NOT stop the daemon timer pass from pruning idle checkout B.
#[test]
fn run_once_eager_prunes_idle_checkout_b_while_checkout_a_builds() {
    let runtime = kernal_api::rt::tokio::runtime::Builder::new_multi_thread()
        .worker_threads(2)
        .enable_all()
        .build()
        .expect("runtime");
    runtime.block_on(async {
        let temp = kernal_api::fs::TemporaryDirectory::new().expect("tempdir");
        let paths = SoldrPaths::with_root(temp.path().join("owned"));
        std::fs::create_dir_all(&paths.root).expect("root");
        let db_path = crate::cache_lib::targets_db_path(&paths);
        let now_secs: u64 = 1_750_000_000;
        let now = UNIX_EPOCH + Duration::from_secs(now_secs);

        // Checkout A: actively building (holds host BuildActivityLease + per-target lease).
        let target_a = temp.path().join("checkout-a").join("target");
        let (a_old, a_new, _, _) =
            seed_prunable_target(&target_a, "alpha", now_secs - 10_800, now_secs - 7_200);

        // Checkout B: idle for 2 hours, ready for eager keep-latest prune.
        let target_b = temp.path().join("checkout-b").join("target");
        let (b_old, b_new, b_old_inc, b_new_inc) =
            seed_prunable_target(&target_b, "beta", now_secs - 10_800, now_secs - 7_200);

        {
            let registry = TargetRegistry::open(&db_path).expect("open registry");
            registry
                .upsert_with_time(&target_a, (now_secs - 7_200) as i64)
                .expect("seed a");
            registry
                .upsert_with_time(&target_b, (now_secs - 7_200) as i64)
                .expect("seed b");
        }

        let service = Arc::new(
            SoldrZccacheService::start(&paths)
                .await
                .expect("start embedded zccache service"),
        );
        let context = MaintenanceContext {
            paths: paths.clone(),
            db_path: crate::cache_lib::builds_db(&paths),
            compile_service: Arc::clone(&service),
            shutdown: Arc::new(ShutdownSignal::default()),
            activity: MaintenanceActivity::default(),
        };

        let build_root_lease =
            crate::cache_lib::build_active::BuildActivityLease::acquire(&paths, 99)
                .expect("build activity lease");
        let build_a_target_lease =
            crate::cache_lib::target_lease::TargetBuildLease::acquire(&paths, &target_a)
                .expect("per-target lease for checkout A");

        let status = run_once(&context, MaintenanceKind::Pressure, now).await;
        assert_eq!(status.deferred_reason.as_deref(), Some("build_active"));
        assert_eq!(status.eager_prune.error, None);
        assert!(
            status.eager_prune.items_removed >= 3,
            "idle checkout B must be pruned even while checkout A holds build_active: {:?}",
            status.eager_prune
        );
        assert!(status.eager_prune.bytes_reclaimed >= 4096 + 2048);

        // Checkout A (active build) was skipped untouched.
        assert!(a_old.exists(), "active checkout A must not be pruned");
        assert!(a_new.exists());

        // Checkout B (idle) was pruned while preserving newest artifacts + newest incremental session.
        assert!(!b_old.exists(), "idle checkout B stale rlib must be pruned");
        assert!(b_new.exists(), "idle checkout B newest rlib must survive");
        assert!(
            !b_old_inc.exists(),
            "idle checkout B stale incremental pruned"
        );
        assert!(
            b_new_inc.exists(),
            "idle checkout B newest incremental kept"
        );

        let log_text = std::fs::read_to_string(crate::cache_lib::auto_gc_log_path(&paths))
            .expect("auto-gc.log");
        assert!(
            log_text.contains("action=skipped:target_lease_held"),
            "checkout A must log skipped:target_lease_held: {log_text}"
        );
        assert!(
            log_text.contains("action=pruned"),
            "checkout B must log action=pruned: {log_text}"
        );

        drop(build_a_target_lease);
        drop(build_root_lease);
        drop(context);
        if let Ok(service) = Arc::try_unwrap(service) {
            service
                .shutdown(zccache::embedded::ShutdownMode::Graceful)
                .await
                .expect("shutdown");
        }
    });
}

/// soldr#4489 Acceptance Criterion #6: eager prune never acquires or holds
/// `root-maintenance.lock`, so a concurrent build on another checkout acquires
/// `BuildRootLease` and `TargetBuildLease` with zero blocking, and a build on
/// the same target causes `prune_target_with_lease` to abort cleanly.
#[test]
fn eager_prune_never_blocks_builds_on_root_or_target_lease() {
    let temp = kernal_api::fs::TemporaryDirectory::new().expect("tempdir");
    let paths = SoldrPaths::with_root(temp.path().join("owned"));
    let target = temp.path().join("repo").join("target");
    let now_secs: u64 = 1_750_000_000;
    let (_old_rlib, new_rlib, _, _) =
        seed_prunable_target(&target, "gamma", now_secs - 10_800, now_secs - 7_200);

    // Acquire GC lock on target; verify host-wide BuildRootLease is completely unblocked.
    let gc_lease = match try_lock_target_for_gc(&paths, &target).expect("lock target") {
        TargetGcLockOutcome::Acquired(lease) => lease,
        TargetGcLockOutcome::Busy(reason) => {
            panic!("unexpected busy: {reason}");
        }
    };
    let root_lease = crate::cache_lib::build_active::BuildRootLease::acquire(&paths)
        .expect("root build lease must never block on per-target GC");
    drop(root_lease);

    // Start a build on the SAME target; prune_target_with_lease must see the
    // waiter sentinel and abort cleanly so the build finishes promptly.
    let waiter_paths = paths.clone();
    let waiter_target = target.clone();
    let started = Instant::now();
    let build_thread = std::thread::spawn(move || {
        let lease = crate::cache_lib::target_lease::TargetBuildLease::acquire(
            &waiter_paths,
            &waiter_target,
        )
        .expect("build must acquire target lease once GC yields");
        drop(lease);
    });

    let deadline = Instant::now() + Duration::from_secs(5);
    while !gc_lease.build_is_waiting() {
        assert!(
            Instant::now() < deadline,
            "build waiter sentinel never appeared"
        );
        std::thread::sleep(Duration::from_millis(5));
    }

    let report = prune_target_with_lease(
        &PruneTargetOptions {
            target_dir: target.clone(),
            dry_run: false,
            keep_latest: true,
        },
        &gc_lease,
        &|| false,
    )
    .expect("prune with lease");
    assert!(
        report.aborted,
        "GC must abort cleanly when build is waiting"
    );
    drop(gc_lease);

    build_thread.join().expect("build thread finishes");
    assert!(
        started.elapsed() < Duration::from_secs(5),
        "build must not stall behind per-target GC"
    );
    assert!(new_rlib.exists(), "newest artifact always survives");
}
