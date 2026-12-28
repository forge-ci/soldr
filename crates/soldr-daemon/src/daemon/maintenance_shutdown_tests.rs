//! Cooperative shutdown and waiting-daemon drain tests for
//! [`crate::daemon::maintenance`] (soldr#5310, soldr#5398).

use super::super::*;

/// soldr#5310: manual maintenance stops between components, and inside the long
/// ones, once a daemon is waiting for the root.
#[test]
fn local_components_give_way() {
    let _env_lock = soldr_core::test_util::TEST_PROCESS_ENV_LOCK
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    let temp = kernal_api::fs::TemporaryDirectory::new().unwrap();
    let _lease_env = soldr_core::test_util::ScopedEnv::set(
        soldr_core::core::EnvKey::SoldrArtifactLeaseDir,
        temp.path().join("books"),
    );
    let paths = SoldrPaths::with_root(temp.path().join("owned"));
    let trash = paths.root.join("trash-C/item");
    std::fs::create_dir_all(&trash).unwrap();
    let archive = history_gc::history_root(&paths).join("1");
    std::fs::create_dir_all(&archive).unwrap();
    std::fs::write(archive.join("payload"), b"x").unwrap();
    history_gc::mark_history_complete(&archive).unwrap();
    let telemetry_db = crate::cache_lib::builds_db(&paths);
    db::ensure_initialized(&telemetry_db).unwrap();

    let shutdown = ShutdownSignal::default();
    shutdown.stop_when(|| true);
    run_local_components(
        &paths,
        &telemetry_db,
        MaintenanceKind::Full,
        SystemTime::now() + Duration::from_secs(400 * 86_400),
        true,
        false,
        false,
        &shutdown,
    );
    assert!(archive.is_dir(), "history swept while a daemon waited");
    assert!(trash.is_dir(), "trash swept while a daemon waited");
}

/// soldr#5310: the store pass is not started once a daemon is waiting.
#[kernal_api::rt::tokio::test(crate = "kernal_api::rt::tokio")]
async fn the_store_pass_is_not_started_for_a_waiting_daemon() {
    let temp = kernal_api::fs::TemporaryDirectory::new().unwrap();
    let paths = SoldrPaths::with_root(temp.path().join("owned"));
    std::fs::create_dir_all(&paths.cache).unwrap();
    let service = Arc::new(
        crate::zccache_embedded::SoldrZccacheService::start(&paths)
            .await
            .unwrap(),
    );
    let shutdown = Arc::new(ShutdownSignal::default());
    shutdown.stop_when(|| true);
    let context = MaintenanceContext {
        paths: paths.clone(),
        db_path: crate::cache_lib::builds_db(&paths),
        compile_service: Arc::clone(&service),
        shutdown,
        activity: MaintenanceActivity::default(),
    };
    let mut status = MaintenanceStatus::new(&context, MaintenanceKind::Full, SystemTime::now());
    measure_store(&context, true, SystemTime::now(), &mut status).await;
    assert!(status.zccache.is_none(), "measured for {status:?}");
}

/// soldr#5310: a daemon that arrives just before the store is opened gets the
/// root without waiting for that.
#[kernal_api::rt::tokio::test(crate = "kernal_api::rt::tokio")]
async fn manual_maintenance_opens_no_store_for_a_waiting_daemon() {
    let temp = kernal_api::fs::TemporaryDirectory::new().unwrap();
    let root = temp.path().join("owned");
    std::fs::create_dir_all(&root).unwrap();
    let paths = SoldrPaths::with_root(std::fs::canonicalize(&root).unwrap());
    let mut waiting = None;
    let arriving = paths.clone();
    let _armed = crate::daemon::test_point::arm(move |point| {
        if point == "manual_before_service" {
            waiting = crate::daemon::lifecycle::root_offline::announce_waiting(&arriving);
        }
        let _ = &waiting;
    });
    let outcome = run_manual_root(paths.root.clone()).await;
    assert!(
        outcome
            .as_ref()
            .is_err_and(|error| error.contains("daemon is waiting")),
        "{outcome:?}"
    );
}

/// soldr#5398: when shutdown is already requested, `run_once_with_lease_state`
/// must bail out immediately before acquiring the maintenance lease or
/// touching any collectors (including `legacy_zccache`), instead of running a
/// full maintenance pass during daemon teardown.
#[kernal_api::rt::tokio::test(crate = "kernal_api::rt::tokio")]
async fn run_once_skips_pass_and_lease_when_shutdown_is_requested() {
    let temp = kernal_api::fs::TemporaryDirectory::new().unwrap();
    let paths = SoldrPaths::with_root(temp.path().join("owned"));
    std::fs::create_dir_all(&paths.cache).unwrap();
    let legacy = paths
        .cache
        .join("zccache/daemon-state/embedded-v1-legacy/v0.0.1");
    std::fs::create_dir_all(&legacy).unwrap();
    std::fs::write(legacy.join("artifact.o"), b"stale").unwrap();
    let old = SystemTime::now() - Duration::from_secs(90 * 24 * 60 * 60);
    kernal_api::fs::set_file_mtime(
        &legacy.join("artifact.o"),
        kernal_api::fs::FileTime::from_system_time(old),
    )
    .unwrap();
    kernal_api::fs::set_file_mtime(&legacy, kernal_api::fs::FileTime::from_system_time(old))
        .unwrap();

    let service = Arc::new(
        crate::zccache_embedded::SoldrZccacheService::start(&paths)
            .await
            .unwrap(),
    );
    let shutdown = Arc::new(ShutdownSignal::default());
    shutdown.request();
    let context = MaintenanceContext {
        paths: paths.clone(),
        db_path: crate::cache_lib::builds_db(&paths),
        compile_service: Arc::clone(&service),
        shutdown,
        activity: MaintenanceActivity::default(),
    };

    let outcome = run_once_with_lease_state(
        &context,
        MaintenanceKind::Full,
        SystemTime::now(),
        true,
        false,
    )
    .await;
    assert!(
        !outcome.lease_acquired,
        "shutdown-requested pass must not acquire maintenance lease"
    );
    assert_eq!(
        outcome.status.deferred_reason.as_deref(),
        Some("stopped_before_completion")
    );
    assert!(
        legacy.join("artifact.o").is_file(),
        "shutdown-requested pass must not sweep legacy zccache stores"
    );

    drop(context);
    service
        .as_ref()
        .clone()
        .shutdown(zccache::embedded::ShutdownMode::Graceful)
        .await
        .unwrap();
}

/// soldr#5398: triggering graceful shutdown while a maintenance store pass is
/// in flight must return promptly (well under 2 s) rather than blocking for
/// the full store walk, while keeping `activity.is_active()` true until the
/// underlying store task finishes.
#[kernal_api::rt::tokio::test(crate = "kernal_api::rt::tokio")]
async fn active_store_pass_yields_promptly_on_shutdown_while_tracking_activity() {
    let activity = MaintenanceActivity::default();
    let shutdown = Arc::new(ShutdownSignal::default());
    let (started_tx, started_rx) = kernal_api::rt::tokio::sync::oneshot::channel();
    let (release_tx, release_rx) = kernal_api::rt::tokio::sync::oneshot::channel();
    let (done_tx, done_rx) = kernal_api::rt::tokio::sync::oneshot::channel();

    let wait_activity = activity.clone();
    let wait_shutdown = Arc::clone(&shutdown);
    let waiter = kernal_api::rt::tokio::spawn(async move {
        wait_activity
            .await_store_or_shutdown(&wait_shutdown, async move {
                let _ = started_tx.send(());
                let _ = release_rx.await;
                let _ = done_tx.send(());
            })
            .await
    });

    started_rx.await.unwrap();
    shutdown.request();
    // `release_tx` is not sent until below, so `waiter` returning here
    // deterministically proves shutdown preempted the in-flight store pass
    // without relying on a tight wall-clock threshold (soldr#5668).
    let outcome = kernal_api::rt::tokio::time::timeout(Duration::from_secs(10), waiter)
        .await
        .expect("shutdown wait must return without waiting for the store pass")
        .unwrap();
    assert!(
        outcome.is_none(),
        "store pass waiter must yield immediately on shutdown"
    );
    assert!(
        activity.is_active(),
        "detached store task must keep activity busy until it finishes"
    );

    let _ = release_tx.send(());
    done_rx.await.unwrap();
    kernal_api::rt::tokio::time::timeout(Duration::from_secs(5), async {
        while activity.is_active() {
            kernal_api::rt::tokio::task::yield_now().await;
        }
    })
    .await
    .unwrap();
}
