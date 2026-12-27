//! Unit and daemon-pass tests for [`super`] (soldr#4518).

use super::*;
use crate::daemon::maintenance::tests::completed_pass;
use crate::daemon::maintenance::{
    run_once, MaintenanceActivity, MaintenanceContext, MaintenanceKind, MaintenanceStatus,
    ShutdownSignal,
};
use crate::zccache_embedded::SoldrZccacheService;
use std::sync::Arc;

fn count_store_objects(store: &Path) -> usize {
    let Ok(shards) = std::fs::read_dir(store.join("objects")) else {
        return 0;
    };
    shards
        .flatten()
        .filter_map(|shard| std::fs::read_dir(shard.path()).ok())
        .map(|entries| entries.flatten().count())
        .sum()
}

fn same_inode(a: &Path, b: &Path) -> bool {
    let ma = std::fs::metadata(a).expect("metadata a");
    let mb = std::fs::metadata(b).expect("metadata b");
    match (
        crate::platform::fs::identity::hardlink_identity(&ma),
        crate::platform::fs::identity::hardlink_identity(&mb),
    ) {
        (Some(a), Some(b)) => a.dev == b.dev && a.index == b.index,
        _ => false,
    }
}

fn write_toolchain_file(home: &Path, toolchain: &str, rel: &str, bytes: &[u8]) -> PathBuf {
    let path = home.join("toolchains").join(toolchain).join(rel);
    if let Some(parent) = path.parent() {
        std::fs::create_dir_all(parent).expect("toolchain parent dir");
    }
    std::fs::write(&path, bytes).expect("write toolchain file");
    path
}

/// soldr#4518: legacy maintenance-status-v1.json files written before the
/// `toolchain_store` field existed still deserialize cleanly.
#[test]
fn old_status_json_without_toolchain_store_deserializes() {
    let mut legacy = serde_json::to_value(completed_pass(100, 1 << 30)).expect("encode");
    let object = legacy.as_object_mut().expect("status object");
    assert!(
        object.remove("toolchain_store").is_some(),
        "toolchain_store must be serialized"
    );
    let decoded: MaintenanceStatus = serde_json::from_value(legacy).expect("old status decodes");
    assert_eq!(decoded.toolchain_store, ComponentOutcome::default());
}

/// soldr#4518: backfill links duplicate toolchain files into
/// `paths.toolchain_store`, throttles subsequent runs within 24h unless forced,
/// and drops unreferenced `nlink == 1` objects after a toolchain is deleted.
#[test]
fn toolchain_backfill_links_duplicates_throttles_and_gcs_unreferenced_objects() {
    // soldr#5208: assert linking, not the host's workspace mount type.
    soldr_cache::toolchain_store::test_support::assume_writable_sources();
    let temp = kernal_api::fs::TemporaryDirectory::new().expect("tempdir");
    let paths = SoldrPaths::with_root(temp.path().join("owned"));
    let managed = paths.root.join("rustup");
    let shared_payload = vec![0xABu8; 4096];
    let unique_payload = vec![0xCDu8; 2048];

    let tc_a_shared = write_toolchain_file(&managed, "tc-a", "bin/rustc", &shared_payload);
    let _tc_a_unique = write_toolchain_file(&managed, "tc-a", "lib/unique.rlib", &unique_payload);
    let tc_b_shared = write_toolchain_file(&managed, "tc-b", "bin/rustc", &shared_payload);

    let t0 = UNIX_EPOCH + Duration::from_secs(10 * 24 * 60 * 60);
    assert!(is_due(&paths, t0));

    // Pass 1: initial backfill links duplicates and writes the throttle marker.
    let first = run_if_due(&paths, t0, false, &|| false);
    assert_eq!(first.error, None);
    assert_eq!(first.items_removed, 1);
    assert_eq!(first.bytes_reclaimed, shared_payload.len() as u64);
    assert!(same_inode(&tc_a_shared, &tc_b_shared));
    assert_eq!(count_store_objects(&paths.toolchain_store), 2);
    assert_eq!(read_last_backfill(&paths), Some(t0));
    assert!(marker_path(&paths).is_file());

    // Pass 2: within 24h throttle window -> skipped with zero work.
    let t1 = t0 + Duration::from_secs(60 * 60);
    let tc_c_shared = write_toolchain_file(&managed, "tc-c", "bin/rustc", &shared_payload);
    assert!(!is_due(&paths, t1));
    let throttled = run_if_due(&paths, t1, false, &|| false);
    assert_eq!(throttled, ComponentOutcome::default());
    assert!(!same_inode(&tc_b_shared, &tc_c_shared));
    assert_eq!(read_last_backfill(&paths), Some(t0));

    // Pass 3: forced run (manual maintenance) bypasses the throttle window.
    let forced = run_if_due(&paths, t1, true, &|| false);
    assert_eq!(forced.error, None);
    assert_eq!(forced.items_removed, 1);
    assert_eq!(forced.bytes_reclaimed, shared_payload.len() as u64);
    assert!(same_inode(&tc_b_shared, &tc_c_shared));
    assert_eq!(read_last_backfill(&paths), Some(t1));

    // Pass 4: deleting tc-a leaves `unique.rlib` unreferenced (nlink == 1);
    // once overdue (24h later), GC removes it and keeps the shared object.
    std::fs::remove_dir_all(managed.join("toolchains/tc-a")).expect("delete tc-a");
    let t2 = t1 + TOOLCHAIN_BACKFILL_INTERVAL;
    assert!(is_due(&paths, t2));
    let gc = run_if_due(&paths, t2, false, &|| false);
    assert_eq!(gc.error, None);
    assert_eq!(gc.items_removed, 1);
    assert_eq!(gc.bytes_reclaimed, unique_payload.len() as u64);
    assert_eq!(count_store_objects(&paths.toolchain_store), 1);
    assert!(same_inode(&tc_b_shared, &tc_c_shared));
    assert_eq!(read_last_backfill(&paths), Some(t2));
}

#[test]
fn toolchain_backfill_stops_cooperatively_on_shutdown_without_recording_marker() {
    let temp = kernal_api::fs::TemporaryDirectory::new().expect("tempdir");
    let paths = SoldrPaths::with_root(temp.path().join("owned"));
    let managed = paths.root.join("rustup");
    write_toolchain_file(&managed, "tc-a", "bin/rustc", b"rustc-payload");
    let t0 = UNIX_EPOCH + Duration::from_secs(10 * 24 * 60 * 60);

    let outcome = run_if_due(&paths, t0, false, &|| true);
    assert_eq!(outcome, ComponentOutcome::default());
    assert_eq!(count_store_objects(&paths.toolchain_store), 0);
    assert_eq!(read_last_backfill(&paths), None);
}

/// soldr#4518: cross-home backfill deduplicates identical files shared between
/// two rustup homes (e.g. host caller home and managed `<root>/rustup`) and GCs
/// objects once all referencing toolchains are gone.
#[test]
fn toolchain_backfill_dedupes_across_multiple_homes() {
    // soldr#5208: assert linking, not the host's workspace mount type.
    soldr_cache::toolchain_store::test_support::assume_writable_sources();
    let temp = kernal_api::fs::TemporaryDirectory::new().expect("tempdir");
    let store = temp.path().join("toolchain-store");
    let caller_home = temp.path().join("caller-rustup");
    let managed_home = temp.path().join("managed-rustup");
    let payload = vec![0x5Au8; 8192];

    let caller_file = write_toolchain_file(&caller_home, "nightly", "bin/rustc", &payload);
    let managed_file = write_toolchain_file(&managed_home, "nightly", "bin/rustc", &payload);

    let homes = vec![caller_home.clone(), managed_home.clone()];
    let outcome = run_for_homes(&store, &homes);
    assert_eq!(outcome.error, None);
    assert_eq!(outcome.items_removed, 1);
    assert_eq!(outcome.bytes_reclaimed, payload.len() as u64);
    assert!(same_inode(&caller_file, &managed_file));
    assert_eq!(count_store_objects(&store), 1);

    // Deleting one home still leaves the other linked (nlink == 2).
    std::fs::remove_dir_all(&caller_home).expect("remove caller home");
    let after_one = run_for_homes(&store, &homes);
    assert_eq!(after_one, ComponentOutcome::default());
    assert_eq!(count_store_objects(&store), 1);

    // Deleting the remaining home drops the unreferenced object (nlink == 1).
    std::fs::remove_dir_all(&managed_home).expect("remove managed home");
    let after_both = run_for_homes(&store, &homes);
    assert_eq!(after_both.error, None);
    assert_eq!(after_both.items_removed, 1);
    assert_eq!(after_both.bytes_reclaimed, payload.len() as u64);
    assert_eq!(count_store_objects(&store), 0);
}

/// soldr#4518: synthetic `SoldrPaths::with_root(...)` roots (including scoped
/// ones) never include the host's real `~/.rustup`, while host-anchored stores
/// do.
#[test]
fn toolchain_backfill_isolates_synthetic_roots_from_host_rustup_home() {
    let temp = kernal_api::fs::TemporaryDirectory::new().expect("tempdir");
    let synthetic = SoldrPaths::with_root(temp.path().join("owned"));
    assert!(
        !should_include_caller_home(&synthetic),
        "synthetic test roots must never scan host ~/.rustup"
    );
    let scope = crate::core::ScopeId::sanitize("test-scope").expect("scope id");
    let scoped_synthetic = synthetic.scoped(&scope);
    assert!(
        !should_include_caller_home(&scoped_synthetic),
        "scoped synthetic test roots must never scan host ~/.rustup"
    );

    let mut host_anchored = SoldrPaths::with_root(temp.path().join("alt-cache"));
    host_anchored.toolchain_store = temp.path().join("shared-host-store");
    assert!(
        should_include_caller_home(&host_anchored),
        "roots anchored to an external/host toolchain store include caller home"
    );

    let managed = synthetic.root.join("rustup");
    write_toolchain_file(&managed, "stable", "bin/rustc", b"binary");
    let homes = rustup_homes_for_backfill(&synthetic, false);
    assert_eq!(homes, vec![managed]);
}

/// soldr#4518: backfill + unreferenced object GC runs both while a build holds
/// the root lease (build-safe `run_store_pass`) and in normal unleased passes,
/// strictly isolated to the synthetic root's own `rustup` and `toolchain-store`.
#[test]
fn run_once_performs_build_safe_isolated_toolchain_backfill_and_gc() {
    // soldr#5208: assert linking, not the host's workspace mount type.
    soldr_cache::toolchain_store::test_support::assume_writable_sources();
    let runtime = kernal_api::rt::tokio::runtime::Builder::new_multi_thread()
        .worker_threads(2)
        .enable_all()
        .build()
        .expect("runtime");
    runtime.block_on(async {
        let temp = kernal_api::fs::TemporaryDirectory::new().expect("tempdir");
        let paths = SoldrPaths::with_root(temp.path().join("owned"));
        std::fs::create_dir_all(&paths.root).expect("root");
        let managed = paths.root.join("rustup");
        let payload = vec![0x42u8; 3072];
        let tc1 = write_toolchain_file(&managed, "tc-1", "bin/rustc", &payload);
        let tc2 = write_toolchain_file(&managed, "tc-2", "bin/rustc", &payload);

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

        let t0 = UNIX_EPOCH + Duration::from_secs(20 * 24 * 60 * 60);
        // 1. With an active build holding the root lease, the build-safe store
        //    pass still runs toolchain backfill and stays isolated to `<root>`.
        let build = crate::cache_lib::build_active::BuildActivityLease::acquire(&paths, 11)
            .expect("build lease");
        let deferred = run_once(&context, MaintenanceKind::Pressure, t0).await;
        assert_eq!(deferred.deferred_reason.as_deref(), Some("build_active"));
        assert_eq!(deferred.toolchain_store.error, None);
        assert_eq!(deferred.toolchain_store.items_removed, 1);
        assert_eq!(
            deferred.toolchain_store.bytes_reclaimed,
            payload.len() as u64
        );
        assert!(same_inode(&tc1, &tc2));
        // Only the single object from our temp root exists — host ~/.rustup was
        // never touched.
        assert_eq!(count_store_objects(&paths.toolchain_store), 1);
        drop(build);

        // 2. Normal unleased pass within 24h is throttled.
        std::fs::remove_dir_all(managed.join("toolchains")).expect("remove toolchains");
        let t1 = t0 + Duration::from_secs(60 * 60);
        let throttled = run_once(&context, MaintenanceKind::Pressure, t1).await;
        assert!(throttled.successful_at_ms.is_some(), "{throttled:?}");
        assert_eq!(throttled.toolchain_store, ComponentOutcome::default());
        assert_eq!(count_store_objects(&paths.toolchain_store), 1);

        // 3. Normal unleased pass after 24h runs unreferenced-object GC.
        let t2 = t0 + TOOLCHAIN_BACKFILL_INTERVAL;
        let gc = run_once(&context, MaintenanceKind::Full, t2).await;
        assert!(gc.successful_at_ms.is_some(), "{gc:?}");
        assert_eq!(gc.toolchain_store.error, None);
        assert_eq!(gc.toolchain_store.items_removed, 1);
        assert_eq!(gc.toolchain_store.bytes_reclaimed, payload.len() as u64);
        assert_eq!(count_store_objects(&paths.toolchain_store), 0);

        drop(context);
        if let Ok(service) = Arc::try_unwrap(service) {
            service
                .shutdown(zccache::embedded::ShutdownMode::Graceful)
                .await
                .expect("shutdown");
        }
    });
}
