use super::*;

fn sample_key(tree: &str) -> SnapshotKey {
    SnapshotKey {
        repo: "forge-ci/soldr".into(),
        tree_hash: tree.into(),
        toolchain_hash: "rustc-1.98.1-abc123".into(),
        target_triple: soldr_core::core::TargetTriple::X86_64_UNKNOWN_LINUX_GNU.into(),
        feature_set: BTreeSet::from(["default".into()]),
        lockfile_hash: "lock-sha-001".into(),
        dylint_driver_abi: Some("nightly-2026-08-01-dylint-4.1.0".into()),
        codegen_env: BTreeMap::from([("CARGO_INCREMENTAL".into(), "0".into())]),
    }
}

fn populate_target_dir(dir: &Path) {
    fs::create_dir_all(dir.join("debug/deps")).unwrap();
    fs::write(dir.join("debug/deps/libserde.rmeta"), vec![b'S'; 4096]).unwrap();
    fs::write(dir.join("debug/deps/libtokio.rmeta"), vec![b'T'; 8192]).unwrap();
    fs::write(dir.join("debug/deps/libsoldr_core.rmeta"), vec![b'C'; 2048]).unwrap();
}

#[test]
fn content_keys_isolate_toolchain_dylint_abi_features_lockfile_and_codegen_env() {
    let base = sample_key("aaaa");
    let base_compat = base.compat_key().unwrap();

    // Same compat dimensions with different tree_hash share compat_key (ancestor sharing),
    // but have distinct full key_id.
    let child = sample_key("bbbb");
    assert_eq!(base.compat_key().unwrap(), child.compat_key().unwrap());
    assert_ne!(base.key_id().unwrap(), child.key_id().unwrap());

    // Any correctness-relevant input change invalidates compat_key!
    let mut diff_toolchain = base.clone();
    diff_toolchain.toolchain_hash = "rustc-1.99.0".into();
    assert_ne!(diff_toolchain.compat_key().unwrap(), base_compat);

    let mut diff_dylint = base.clone();
    diff_dylint.dylint_driver_abi = Some("nightly-2026-09-01".into());
    assert_ne!(diff_dylint.compat_key().unwrap(), base_compat);

    let mut diff_features = base.clone();
    diff_features.feature_set.insert("tokio-console".into());
    assert_ne!(diff_features.compat_key().unwrap(), base_compat);

    let mut diff_lock = base.clone();
    diff_lock.lockfile_hash = "lock-sha-002".into();
    assert_ne!(diff_lock.compat_key().unwrap(), base_compat);

    let mut diff_env = base.clone();
    diff_env
        .codegen_env
        .insert("CARGO_INCREMENTAL".into(), "1".into());
    assert_ne!(diff_env.compat_key().unwrap(), base_compat);
}

#[kernal_api::rt::tokio::test(crate = "kernal_api::rt::tokio")]
async fn freeze_checkout_delta_layer_1_measures_warm_hit_rate_and_never_stacks_deltas() {
    let tmp = kernal_api::fs::TemporaryDirectory::new().unwrap();
    let store = SnapshotStore::open(tmp.path().join("store")).unwrap();
    let gate_target = tmp.path().join("gate-target");
    populate_target_dir(&gate_target);

    let key_v1 = sample_key("1111111111111111111111111111111111111111");
    let base = store
        .freeze(
            &gate_target,
            &key_v1,
            "main",
            SnapshotBackend::Copy,
            Some(1000),
        )
        .await
        .unwrap();
    assert_eq!(base.file_count, 3);
    assert_eq!(base.total_bytes, 4096 + 8192 + 2048);

    // CI job checks out delta-layer-1 for exact attested head.
    let job_target = tmp.path().join("ci-job-target");
    let marker = store
        .checkout_delta_layer_1(
            &base.key_id,
            &job_target,
            5000, // 5 KiB rebase threshold
            SnapshotBackend::Copy,
            Some(1100),
        )
        .await
        .unwrap();
    assert_eq!(marker.depth, 1);

    // Immediately after checkout: 100% warm-start reuse, 0 exclusive delta bytes.
    let warm = store.measure_delta(&job_target, None).unwrap();
    assert_eq!(warm.depth, 1);
    assert_eq!(warm.reused_files, 3);
    assert_eq!(warm.reused_bytes, 4096 + 8192 + 2048);
    assert_eq!(warm.delta_files, 0);
    assert_eq!(warm.delta_bytes, 0);
    assert!((warm.warm_start_hit_rate - 1.0).abs() < 1e-9);
    assert!(!warm.needs_rebase);

    // Job rebuilds only one changed crate (libsoldr_core.rmeta): exclusive bytes = 2048 only!
    fs::write(
        job_target.join("debug/deps/libsoldr_core.rmeta"),
        vec![b'X'; 2048],
    )
    .unwrap();
    let after_delta = store.measure_delta(&job_target, None).unwrap();
    assert_eq!(after_delta.reused_files, 2);
    assert_eq!(after_delta.reused_bytes, 4096 + 8192);
    assert_eq!(after_delta.delta_files, 1);
    assert_eq!(after_delta.delta_bytes, 2048);
    assert!(after_delta.warm_start_hit_rate > 0.85);
    assert!(!after_delta.needs_rebase);

    // Growing delta-1 past threshold (5 KiB) flags needs_rebase = true.
    fs::write(
        job_target.join("debug/deps/new_crate.rmeta"),
        vec![b'N'; 4096],
    )
    .unwrap();
    let oversized = store.measure_delta(&job_target, None).unwrap();
    assert_eq!(oversized.delta_bytes, 2048 + 4096);
    assert!(oversized.delta_exceeds_threshold);
    assert!(oversized.needs_rebase);

    // Freezing from a delta-layer-1 target produces a FLAT base (strips marker, never stacks).
    let key_v2 = sample_key("2222222222222222222222222222222222222222");
    let flat_base = store
        .freeze(
            &job_target,
            &key_v2,
            "main",
            SnapshotBackend::Copy,
            Some(2000),
        )
        .await
        .unwrap();
    assert!(!flat_base.path.join(DELTA_LAYER_MARKER).exists());

    // And the earlier delta-1 on `main` now sees it was superseded -> needs_rebase = true.
    let superseded_status = store.measure_delta(&job_target, Some(100_000)).unwrap();
    assert_eq!(
        superseded_status.superseded_by.as_deref(),
        Some(flat_base.key_id.as_str())
    );
    assert!(superseded_status.needs_rebase);
}

#[kernal_api::rt::tokio::test(crate = "kernal_api::rt::tokio")]
async fn descendant_resolves_nearest_attested_ancestor_and_gc_evicts_superseded_then_lru() {
    let tmp = kernal_api::fs::TemporaryDirectory::new().unwrap();
    let store = SnapshotStore::open(tmp.path().join("store")).unwrap();
    let target = tmp.path().join("target");
    populate_target_dir(&target);

    let t1 = "1".repeat(40);
    let t2 = "2".repeat(40);
    let t3 = "3".repeat(40);
    let t_unattested = "4".repeat(40);

    // Attest t1 on branch main (t=100), then t2 on branch feature-a (t=200),
    // then t3 on branch main (t=300, which supersedes t1!).
    let s1 = store
        .freeze(
            &target,
            &sample_key(&t1),
            "main",
            SnapshotBackend::Copy,
            Some(100),
        )
        .await
        .unwrap();
    let s2 = store
        .freeze(
            &target,
            &sample_key(&t2),
            "feature-a",
            SnapshotBackend::Copy,
            Some(200),
        )
        .await
        .unwrap();
    let s3 = store
        .freeze(
            &target,
            &sample_key(&t3),
            "main",
            SnapshotBackend::Copy,
            Some(300),
        )
        .await
        .unwrap();

    // Descendant commit (t_unattested -> t3 -> t1) resolves nearest attested ancestor (t3, distance 1).
    let resolved = store
        .resolve_base(
            &sample_key(&t_unattested),
            &[t_unattested.clone(), t3.clone(), t1.clone()],
            Some(400),
        )
        .unwrap()
        .expect("should match ancestor t3");
    assert_eq!(resolved.record.key_id, s3.key_id);
    assert_eq!(
        resolved.match_kind,
        MatchKind::NearestAncestor { distance: 1 }
    );

    // Exact head match returns MatchKind::ExactHead.
    let exact = store
        .resolve_base(&sample_key(&t3), std::slice::from_ref(&t3), Some(450))
        .unwrap()
        .expect("should match exact head");
    assert_eq!(exact.match_kind, MatchKind::ExactHead);

    // GC with max_snapshots=1:
    // - Pass 1 evicts superseded s1 (superseded by s3 on `main`).
    // - Pass 2 evicts LRU s2 (last_used=200 < s3's last_used=450).
    // - Keeps s3!
    let report = store.gc(1, u64::MAX).await.unwrap();
    assert_eq!(report.evicted_superseded, vec![s1.key_id.clone()]);
    assert_eq!(report.evicted_lru, vec![s2.key_id.clone()]);
    assert_eq!(report.remaining_snapshots, 1);
    assert!(!s1.path.exists());
    assert!(!s2.path.exists());
    assert!(s3.path.exists());
}

#[kernal_api::rt::tokio::test(crate = "kernal_api::rt::tokio")]
async fn concurrent_slots_share_immutable_base_with_isolated_delta_layer_1_and_cli_roundtrip() {
    let tmp = kernal_api::fs::TemporaryDirectory::new().unwrap();
    let store_path = tmp.path().join("store");
    let gate_target = tmp.path().join("gate-target");
    populate_target_dir(&gate_target);

    let tree = "a".repeat(40);
    // Freeze via CLI.
    let code = run_cli(SnapshotArgs {
        command: SnapshotCommand::Freeze {
            store: store_path.clone(),
            target_dir: gate_target,
            repo: "forge-ci/soldr".into(),
            tree: tree.clone(),
            branch: "main".into(),
            toolchain_hash: "rustc-1.98.1".into(),
            target: "x86_64-unknown-linux-gnu".into(),
            lockfile_hash: "lock-1".into(),
            features: vec!["default".into()],
            dylint_abi: Some("abi-1".into()),
            codegen_env: vec!["CARGO_INCREMENTAL=0".into()],
            backend: SnapshotBackend::Copy,
            json: true,
        },
    })
    .await
    .unwrap();
    assert_eq!(code, 0);

    // Resolve via CLI.
    let resolve_code = run_cli(SnapshotArgs {
        command: SnapshotCommand::Resolve {
            store: store_path.clone(),
            repo: "forge-ci/soldr".into(),
            ancestors: vec!["b".repeat(40), tree.clone()],
            toolchain_hash: "rustc-1.98.1".into(),
            target: "x86_64-unknown-linux-gnu".into(),
            lockfile_hash: "lock-1".into(),
            features: vec!["default".into()],
            dylint_abi: Some("abi-1".into()),
            codegen_env: vec!["CARGO_INCREMENTAL=0".into()],
            json: true,
        },
    })
    .await
    .unwrap();
    assert_eq!(resolve_code, 0);

    // Two slots check out independent delta-layer-1 copies from the same base.
    let store = SnapshotStore::open(&store_path).unwrap();
    let list = store.list(Some("forge-ci/soldr")).unwrap();
    assert_eq!(list.len(), 1);
    let key_id = list[0].key_id.clone();

    let slot_a = tmp.path().join("slot-a");
    let slot_b = tmp.path().join("slot-b");
    store
        .checkout_delta_layer_1(
            &key_id,
            &slot_a,
            DEFAULT_MAX_DELTA_BYTES,
            SnapshotBackend::Copy,
            None,
        )
        .await
        .unwrap();
    store
        .checkout_delta_layer_1(
            &key_id,
            &slot_b,
            DEFAULT_MAX_DELTA_BYTES,
            SnapshotBackend::Copy,
            None,
        )
        .await
        .unwrap();

    // Writing into slot_a never mutates slot_b or the immutable base.
    fs::write(
        slot_a.join("debug/deps/libsoldr_core.rmeta"),
        vec![b'A'; 2048],
    )
    .unwrap();
    assert_eq!(
        fs::read(slot_b.join("debug/deps/libsoldr_core.rmeta")).unwrap(),
        vec![b'C'; 2048]
    );
    assert_eq!(
        fs::read(list[0].path.join("debug/deps/libsoldr_core.rmeta")).unwrap(),
        vec![b'C'; 2048]
    );
}

#[test]
fn snapshot_store_opens_sqlite_in_wal_with_synchronous_off() {
    let dir = kernal_api::fs::TemporaryDirectory::new().expect("tempdir");
    let store = SnapshotStore::open(dir.path()).expect("open store");
    let conn = store.db().expect("open db");
    let journal_mode: String = conn
        .query_row("PRAGMA journal_mode", [], |row| row.get(0))
        .expect("journal_mode");
    let synchronous: i64 = conn
        .query_row("PRAGMA synchronous", [], |row| row.get(0))
        .expect("synchronous");
    assert_eq!(
        journal_mode.to_ascii_lowercase(),
        "wal",
        "snapshots.sqlite3 must run in WAL mode (soldr#4704)"
    );
    assert_eq!(
        synchronous, 0,
        "snapshots.sqlite3 must run with synchronous=OFF (0) (soldr#4704)"
    );
}

#[kernal_api::rt::tokio::test(
    crate = "kernal_api::rt::tokio",
    flavor = "multi_thread",
    worker_threads = 4
)]
async fn concurrent_four_thread_freeze_preserves_ns_mtimes_and_writable_checkout() {
    use std::sync::Arc;
    use std::time::{Duration, UNIX_EPOCH};

    let root = kernal_api::fs::TemporaryDirectory::new().expect("tempdir");
    let store_root = root.path().join("store");
    let src_target = root.path().join("src-target");
    let bin_file = src_target.join("debug/build/demo/build-script-build");
    fs::create_dir_all(bin_file.parent().expect("parent")).expect("mkdir");
    fs::write(&bin_file, b"#!/bin/sh\necho ok\n").expect("write");
    crate::platform::fs::permissions::restore_mode(&bin_file, Some(0o755)).expect("chmod");
    let exact_ts = UNIX_EPOCH + Duration::new(1_700_123_456, 789_012_000);
    let exact_ft = zccache::core::mtime::FileTime::from_system_time(exact_ts);
    zccache::core::mtime::stamp_mtime(&bin_file, exact_ft).expect("stamp mtime");

    let key = sample_key(&"deadbeef".repeat(5));

    let barrier = Arc::new(kernal_api::rt::tokio::sync::Barrier::new(4));
    let mut handles = Vec::new();
    for _ in 0..4 {
        let store_root = store_root.clone();
        let src_target = src_target.clone();
        let key = key.clone();
        let barrier = Arc::clone(&barrier);
        handles.push(kernal_api::rt::tokio::spawn(async move {
            let store = SnapshotStore::open(&store_root).expect("open store");
            barrier.wait().await;
            store
                .freeze(&src_target, &key, "main", SnapshotBackend::Auto, Some(1000))
                .await
        }));
    }

    let mut frozen = Vec::new();
    for h in handles {
        frozen.push(
            h.await
                .expect("join")
                .expect("concurrent freeze must succeed"),
        );
    }
    assert_eq!(frozen.len(), 4);
    let key_id = frozen[0].key_id.clone();

    // Zero leftover `.staging-*` directories under bases/.
    let leftover: Vec<_> = fs::read_dir(store_root.join("bases"))
        .expect("read bases")
        .filter_map(Result::ok)
        .filter(|e| e.file_name().to_string_lossy().starts_with('.'))
        .collect();
    assert!(leftover.is_empty(), "zero leftover staging dirs allowed");

    // Checkout writable delta and verify exact ns mtime + writable +x permissions.
    let store = SnapshotStore::open(&store_root).expect("open store");
    let checkout_dir = root.path().join("checkout-target");
    store
        .checkout_delta_layer_1(
            &key_id,
            &checkout_dir,
            1024 * 1024,
            SnapshotBackend::Auto,
            Some(2000),
        )
        .await
        .expect("checkout writable");

    let out_bin = checkout_dir.join("debug/build/demo/build-script-build");
    let out_mtime = fs::metadata(&out_bin)
        .expect("meta")
        .modified()
        .expect("mtime")
        .duration_since(UNIX_EPOCH)
        .expect("epoch");
    assert_eq!(out_mtime.as_secs(), 1_700_123_456);
    assert_eq!(out_mtime.subsec_nanos(), 789_012_000);
    if let Some(mode) = crate::platform::fs::permissions::mode(&out_bin) {
        assert_ne!(mode & 0o200, 0, "checked-out file must be writable");
        assert_ne!(mode & 0o111, 0, "checked-out executable must keep +x");
    }
}

#[test]
fn concurrent_cold_opens_on_fresh_snapshot_store_never_fail_with_sqlite_busy() {
    use std::sync::Arc;

    const ROUNDS: usize = 6;
    const THREADS: usize = 10;

    for round in 0..ROUNDS {
        let dir = kernal_api::fs::TemporaryDirectory::new().unwrap();
        let root = dir.path().join("snapshots");
        let barrier = Arc::new(crate::platform::wait::Barrier::new(THREADS));
        let mut handles = Vec::with_capacity(THREADS);
        for thread_idx in 0..THREADS {
            let root = root.clone();
            let barrier = Arc::clone(&barrier);
            handles.push(std::thread::spawn(move || {
                barrier
                    .wait_for(crate::platform::wait::HELPER_JOIN)
                    .expect("barrier wait");
                SnapshotStore::open(root).map_err(|error| (round, thread_idx, error))
            }));
        }
        for handle in handles {
            if let Err((round, thread_idx, error)) =
                crate::platform::wait::join_for(handle, crate::platform::wait::HELPER_JOIN)
                    .expect("snapshot store opener must join within budget")
            {
                panic!(
                    "concurrent SnapshotStore::open failed \
                     (round {round}, thread {thread_idx}): {error}"
                );
            }
        }
    }
}

#[kernal_api::rt::tokio::test(crate = "kernal_api::rt::tokio")]
async fn attest_snapshot_gc_passively_checkpoints_wal_without_blocking_readers() {
    let dir = kernal_api::fs::TemporaryDirectory::new().expect("tempdir");
    let store = SnapshotStore::open(dir.path().join("store")).expect("open store");
    let target = dir.path().join("target");
    fs::create_dir_all(target.join("debug")).expect("mkdir");
    fs::write(target.join("debug/demo.rlib"), b"attest-gc-payload").expect("write");

    store
        .freeze(
            &target,
            &sample_key("tree-1"),
            "main",
            SnapshotBackend::Copy,
            Some(10),
        )
        .await
        .expect("freeze 1");
    store
        .freeze(
            &target,
            &sample_key("tree-2"),
            "main",
            SnapshotBackend::Copy,
            Some(20),
        )
        .await
        .expect("freeze 2");
    store
        .freeze(
            &target,
            &sample_key("tree-3"),
            "feat",
            SnapshotBackend::Copy,
            Some(30),
        )
        .await
        .expect("freeze 3");

    let report = store.gc(10, u64::MAX).await.expect("gc superseded");
    assert_eq!(report.evicted_superseded.len(), 1);

    let conn = store.db().expect("open db");
    let (busy, log, checkpointed): (i32, i32, i32) = conn
        .query_row("PRAGMA wal_checkpoint(PASSIVE)", [], |r| {
            Ok((r.get(0)?, r.get(1)?, r.get(2)?))
        })
        .expect("check wal checkpoint");
    assert_eq!(
        (busy, log),
        (0, checkpointed),
        "attest_snapshot GC must passively checkpoint WAL frames (soldr#5098)"
    );
    drop(conn);

    // Hold an active DEFERRED read transaction while LRU GC runs; GC must
    // finish promptly without blocking.
    let db_path = dir.path().join("store/snapshots.sqlite3");
    let (ready_tx, ready_rx) = kernal_api::rt::tokio::sync::oneshot::channel::<()>();
    let (release_tx, release_rx) = std::sync::mpsc::channel::<()>();
    let reader_thread = std::thread::spawn(move || {
        let reader = crate::cache_lib::sqlite_open::open_read_only(
            &db_path,
            std::time::Duration::from_secs(5),
        )
        .expect("open ro reader");
        reader
            .with_read_snapshot(|reader| {
                let _: i64 =
                    reader.query_row("SELECT COUNT(*) FROM snapshots", [], |r| r.get(0))?;
                let _ = ready_tx.send(());
                let _ = crate::platform::wait::recv_for(
                    &release_rx,
                    crate::platform::wait::HELPER_JOIN,
                );
                Ok(())
            })
            .unwrap();
    });
    ready_rx.await.expect("reader snapshot acquired");

    let started = std::time::Instant::now();
    let report2 = store
        .gc(1, u64::MAX)
        .await
        .expect("gc lru under active reader");
    assert_eq!(report2.evicted_lru.len(), 1);
    assert!(
        started.elapsed() < std::time::Duration::from_secs(2),
        "attest_snapshot GC must not stall behind an active WAL reader"
    );

    let _ = release_tx.send(());
    crate::platform::wait::join_for(reader_thread, crate::platform::wait::HELPER_JOIN)
        .expect("reader thread must join cleanly");
}
