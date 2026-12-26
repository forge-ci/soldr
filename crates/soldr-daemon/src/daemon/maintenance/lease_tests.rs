//! Artifact and target leases as daemon maintenance meets them (soldr#5326,
//! soldr#5327).

use super::*;

#[test]
fn maintenance_reaps_a_dead_deleters_renamed_tree() {
    let temp = kernal_api::fs::TemporaryDirectory::new().unwrap();
    let books = temp.path().join("books");
    let _env = soldr_core::test_util::ScopedEnv::set(
        soldr_core::core::EnvKey::SoldrArtifactLeaseDir,
        &books,
    );
    let paths = SoldrPaths::with_root(temp.path().join("owned"));
    let leftover = temp.path().join("checkout").join(".soldr-deleting-1-0-0");
    std::fs::create_dir_all(leftover.join("debug")).unwrap();
    // What a deleter records before it renames.
    let pending = books.join("v1").join("pending");
    std::fs::create_dir_all(&pending).unwrap();
    std::fs::write(
        pending.join(".soldr-deleting-1-0-0"),
        leftover.to_str().unwrap(),
    )
    .unwrap();
    let targets_db = crate::cache_lib::targets_db_path(&paths);
    let telemetry_db = crate::cache_lib::builds_db(&paths);
    TargetRegistry::open(&targets_db).unwrap();
    db::ensure_initialized(&telemetry_db).unwrap();

    let outcomes = run_local_components(
        &paths,
        &telemetry_db,
        MaintenanceKind::Full,
        SystemTime::now(),
        true,
        false,
        false,
        &ShutdownSignal::default(),
        None,
    );

    assert!(!leftover.exists());
    assert_eq!(outcomes.trash.items_removed, 1);
}

#[test]
fn a_full_sweep_keeps_a_target_that_a_living_build_has_leased() {
    let fixture = kernal_api::fs::TemporaryDirectory::new().expect("tempdir");
    let paths = SoldrPaths::with_root(fixture.path().join("soldr-root"));
    let workspace = fixture.path().join("repo");
    let target = workspace.join("target");
    std::fs::create_dir_all(&target).expect("target dir");
    std::fs::write(target.join("CACHEDIR.TAG"), b"Signature: 8a477f597d28d172").expect("tag");
    std::fs::create_dir_all(&paths.root).expect("soldr root");
    let allowlist = workspace.display().to_string().replace('\\', "\\\\");
    std::fs::write(
        &paths.config_file,
        format!("[auto_gc]\nenabled = true\n[gc]\nallowlist_roots = [\"{allowlist}\"]\n"),
    )
    .expect("fixture config");
    let stale = SystemTime::now() - Duration::from_secs(90 * 24 * 60 * 60);
    kernal_api::fs::set_file_mtime(&target, kernal_api::fs::FileTime::from_system_time(stale))
        .expect("age the target dir");
    TargetRegistry::open(&crate::cache_lib::targets_db_path(&paths))
        .expect("registry")
        .upsert_with_time(&target, unix_millis(stale) / 1_000)
        .expect("seed row");
    let config = paths.load_config().expect("fixture config");
    let maintenance = crate::cache_lib::build_active::MaintenanceLease::try_acquire(&paths)
        .expect("probe")
        .expect("idle root");
    // A build of another soldr root: only the host-wide lease shows it here.
    let other = SoldrPaths::with_root(fixture.path().join("other-root"));
    let build = crate::cache_lib::target_lease::TargetBuildLease::acquire(&other, &target)
        .expect("target lease");
    let sweep = || {
        sweep_workspace_targets(
            &paths,
            &config,
            MaintenanceKind::Full,
            Some(&maintenance),
            &|| false,
        )
    };

    let kept = sweep();
    assert_eq!(kept.items_removed, 0, "{kept:?}");
    assert!(target.exists());

    drop(build);
    let swept = sweep();
    assert_eq!(swept.items_removed, 1, "{swept:?}");
    assert!(!target.exists());
}

/// soldr#3251: the lease-gated pass deferred the whole pass, store included,
/// whenever any build held the root lease, so on a busy host the store was
/// never maintained. With a real embedded service and a build holding the
/// lease, the store pass and the retired-store sweep must now still run, while
/// soldr's own collectors stay deferred.
#[test]
fn a_build_holding_the_root_lease_no_longer_starves_the_store_pass() {
    let runtime = kernal_api::rt::tokio::runtime::Builder::new_multi_thread()
        .worker_threads(2)
        .enable_all()
        .build()
        .expect("runtime");
    runtime.block_on(async {
        let temp = kernal_api::fs::TemporaryDirectory::new().expect("tempdir");
        let paths = SoldrPaths::with_root(temp.path().join("owned"));
        std::fs::create_dir_all(&paths.root).expect("root");
        let service = Arc::new(
            SoldrZccacheService::start_with_max_cache_bytes(&paths, FORCED_PRESSURE_BUDGET_BYTES)
                .await
                .expect("start embedded zccache service"),
        );
        let retired = crate::zccache_embedded::embedded_cache_root(&paths).join("v0.0.1");
        std::fs::create_dir_all(&retired).expect("retired store");
        std::fs::write(retired.join("artifact"), b"payload").expect("retired artifact");
        age_tree(
            &retired,
            30 * 24 * 60 * 60 * Duration::from_secs(1) + Duration::from_secs(60),
        );
        let context = MaintenanceContext {
            paths: paths.clone(),
            db_path: crate::cache_lib::builds_db(&paths),
            compile_service: Arc::clone(&service),
            shutdown: Arc::new(ShutdownSignal::default()),
            activity: MaintenanceActivity::default(),
        };
        let build = crate::cache_lib::build_active::BuildActivityLease::acquire(&paths, 7)
            .expect("build lease");

        let status = run_once(&context, MaintenanceKind::Pressure, SystemTime::now()).await;

        assert_eq!(status.deferred_reason.as_deref(), Some("build_active"));
        assert_eq!(
            status.successful_at_ms, None,
            "local collectors stay deferred"
        );
        assert!(
            status.zccache.is_some() && status.zccache_measured_at_ms.is_some(),
            "the store pass must run while a build holds the lease: {status:?}"
        );
        assert!(
            retired_store_reclaimed(&status, temp.path()),
            "the retired store must be reclaimed while a build holds the lease: {status:?}"
        );
        assert!(!retired.exists());

        // The live service holds the writer lock under the name the retired-store
        // sweep checks, so an upstream rename cannot silently disarm that check.
        let lock = std::fs::OpenOptions::new()
            .read(true)
            .write(true)
            .open(
                crate::zccache_embedded::embedded_version_root(&paths)
                    .join(crate::zccache_embedded::ZCCACHE_WRITER_LOCK_FILE),
            )
            .expect("live service writer lock");
        assert!(
            kernal_api::platform::fs::try_lock_exclusive(&lock).is_err(),
            "a running service must hold its writer lock"
        );

        drop(lock);
        drop(build);
        drop(context);
        if let Ok(service) = Arc::try_unwrap(service) {
            service
                .shutdown(zccache::embedded::ShutdownMode::Graceful)
                .await
                .expect("shutdown");
        }
    });
}
