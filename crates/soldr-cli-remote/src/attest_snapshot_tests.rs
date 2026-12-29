use std::collections::BTreeSet;

use kernal_api::hash::Sha256Hasher;

use super::*;

fn test_sha256(seed: &str) -> Sha256Hex {
    Sha256Hex::from_bytes(*Sha256Hasher::digest(seed.as_bytes()).as_bytes())
}

fn sample_key(tree: &str) -> SnapshotKey {
    SnapshotKey {
        repo: "forge-ci/soldr".into(),
        tree_hash: tree.into(),
        toolchain_hash: test_sha256("rustc-1.98.1-abc123"),
        target_triple: soldr_core::core::TargetTriple::X86_64_UNKNOWN_LINUX_GNU.into(),
        feature_set: BTreeSet::from(["default".into()]),
        lockfile_hash: test_sha256("lock-sha-001"),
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
    diff_toolchain.toolchain_hash = test_sha256("rustc-1.99.0");
    assert_ne!(diff_toolchain.compat_key().unwrap(), base_compat);

    let mut diff_dylint = base.clone();
    diff_dylint.dylint_driver_abi = Some("nightly-2026-09-01".into());
    assert_ne!(diff_dylint.compat_key().unwrap(), base_compat);

    let mut diff_features = base.clone();
    diff_features.feature_set.insert("tokio-console".into());
    assert_ne!(diff_features.compat_key().unwrap(), base_compat);

    let mut diff_lock = base.clone();
    diff_lock.lockfile_hash = test_sha256("lock-sha-002");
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
            RequestedSnapshotBackend::Copy,
            Some(1000),
        )
        .await
        .unwrap();
    assert_eq!(base.file_count, 3);
    assert_eq!(base.total_bytes, 4096 + 8192 + 2048);
    assert_eq!(base.backend, RealizedSnapshotBackend::Copy);

    // CI job checks out delta-layer-1 for exact attested head.
    let job_target = tmp.path().join("nested/new-job/ci-job-target");
    let marker = store
        .checkout_delta_layer_1(
            &base.key_id,
            &job_target,
            5000, // 5 KiB rebase threshold
            RequestedSnapshotBackend::Copy,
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
            RequestedSnapshotBackend::Copy,
            Some(2000),
        )
        .await
        .unwrap();
    assert!(!flat_base.path.join(DELTA_LAYER_MARKER).exists());

    // And the earlier delta-1 on `main` now sees it was superseded -> needs_rebase = true.
    let superseded_status = store.measure_delta(&job_target, Some(100_000)).unwrap();
    assert_eq!(
        superseded_status.superseded_by.as_ref(),
        Some(&flat_base.key_id)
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
            RequestedSnapshotBackend::Copy,
            Some(100),
        )
        .await
        .unwrap();
    let s2 = store
        .freeze(
            &target,
            &sample_key(&t2),
            "feature-a",
            RequestedSnapshotBackend::Copy,
            Some(200),
        )
        .await
        .unwrap();
    let s3 = store
        .freeze(
            &target,
            &sample_key(&t3),
            "main",
            RequestedSnapshotBackend::Copy,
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
    let toolchain_hex = test_sha256("rustc-1.98.1").to_hex();
    let lock_hex = test_sha256("lock-1").to_hex();
    // Freeze via CLI.
    let code = run_cli(SnapshotArgs {
        command: SnapshotCommand::Freeze {
            store: store_path.clone(),
            target_dir: gate_target,
            repo: "forge-ci/soldr".into(),
            tree: tree.clone(),
            branch: "main".into(),
            toolchain_hash: toolchain_hex.clone(),
            target: "x86_64-unknown-linux-gnu".into(),
            lockfile_hash: lock_hex.clone(),
            features: vec!["default".into()],
            dylint_abi: Some("abi-1".into()),
            codegen_env: vec!["CARGO_INCREMENTAL=0".into()],
            backend: RequestedSnapshotBackend::Copy,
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
            toolchain_hash: toolchain_hex,
            target: "x86_64-unknown-linux-gnu".into(),
            lockfile_hash: lock_hex,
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
            RequestedSnapshotBackend::Copy,
            None,
        )
        .await
        .unwrap();
    store
        .checkout_delta_layer_1(
            &key_id,
            &slot_b,
            DEFAULT_MAX_DELTA_BYTES,
            RequestedSnapshotBackend::Copy,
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
fn snapshot_store_opens_sqlite_with_bounded_wal_and_durability_policy() {
    use crate::platform::durability::DurabilityMode;

    assert_eq!(synchronous_pragma_for(DurabilityMode::Strict), "NORMAL");
    assert_eq!(synchronous_pragma_for(DurabilityMode::AsyncOnExit), "OFF");
    assert_eq!(synchronous_pragma_for(DurabilityMode::None), "OFF");

    let dir = kernal_api::fs::TemporaryDirectory::new().expect("tempdir");
    let store = SnapshotStore::open(dir.path()).expect("open store");
    store
        .with_conn(|conn| {
            let journal_mode: String = conn
                .query_row("PRAGMA journal_mode", [], |row| row.get(0))
                .expect("journal_mode");
            let synchronous: i64 = conn
                .query_row("PRAGMA synchronous", [], |row| row.get(0))
                .expect("synchronous");
            let autocheckpoint: i64 = conn
                .query_row("PRAGMA wal_autocheckpoint", [], |row| row.get(0))
                .expect("wal_autocheckpoint");
            let journal_limit: i64 = conn
                .query_row("PRAGMA journal_size_limit", [], |row| row.get(0))
                .expect("journal_size_limit");
            let no_ckpt_on_close = conn
                .db_config(rusqlite::config::DbConfig::SQLITE_DBCONFIG_NO_CKPT_ON_CLOSE)
                .expect("db_config");
            assert_eq!(journal_mode.to_ascii_lowercase(), "wal");
            let expected_sync = if DurabilityMode::current() == DurabilityMode::Strict {
                1
            } else {
                0
            };
            assert_eq!(synchronous, expected_sync);
            assert_eq!(autocheckpoint, WAL_AUTOCHECKPOINT_PAGES);
            assert_eq!(journal_limit, WAL_JOURNAL_SIZE_LIMIT_BYTES);
            assert!(
                no_ckpt_on_close,
                "SnapshotStore must set SQLITE_DBCONFIG_NO_CKPT_ON_CLOSE"
            );
            Ok(())
        })
        .expect("inspect persistent conn");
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
                .freeze(
                    &src_target,
                    &key,
                    "main",
                    RequestedSnapshotBackend::Auto,
                    Some(1000),
                )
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
            RequestedSnapshotBackend::Auto,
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
            RequestedSnapshotBackend::Copy,
            Some(10),
        )
        .await
        .expect("freeze 1");
    store
        .freeze(
            &target,
            &sample_key("tree-2"),
            "main",
            RequestedSnapshotBackend::Copy,
            Some(20),
        )
        .await
        .expect("freeze 2");
    store
        .freeze(
            &target,
            &sample_key("tree-3"),
            "feat",
            RequestedSnapshotBackend::Copy,
            Some(30),
        )
        .await
        .expect("freeze 3");

    let report = store.gc(10, u64::MAX).await.expect("gc superseded");
    assert_eq!(report.evicted_superseded.len(), 1);

    store
        .with_conn(|conn| {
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
            Ok(())
        })
        .expect("check checkpoint");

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

// ---------------------------------------------------------------------------
// soldr#5835 adversarial / strong-type regression tests
// ---------------------------------------------------------------------------

#[test]
fn realized_backend_parse_stored_fails_closed_on_unknown_and_auto() {
    assert_eq!(
        RealizedSnapshotBackend::parse_stored("btrfs"),
        Ok(RealizedSnapshotBackend::Btrfs)
    );
    assert_eq!(
        RealizedSnapshotBackend::parse_stored("reflink"),
        Ok(RealizedSnapshotBackend::Reflink)
    );
    assert_eq!(
        RealizedSnapshotBackend::parse_stored("copy"),
        Ok(RealizedSnapshotBackend::Copy)
    );
    for bad in ["auto", "", "Btrfs", "unknown", "btrfs ", "copy\n"] {
        assert!(
            RealizedSnapshotBackend::parse_stored(bad).is_err(),
            "parse_stored must fail closed on {bad:?}"
        );
    }
}

#[test]
fn flat_delta_depth_rejects_stacked_or_zero_depths() {
    assert_eq!(serde_json::to_string(&FlatDeltaDepth).unwrap(), "1");
    assert_eq!(
        serde_json::from_str::<FlatDeltaDepth>("1").unwrap(),
        FlatDeltaDepth
    );
    for bad in ["0", "2", "255"] {
        assert!(
            serde_json::from_str::<FlatDeltaDepth>(bad).is_err(),
            "FlatDeltaDepth must reject {bad}"
        );
    }
}

#[kernal_api::rt::tokio::test(crate = "kernal_api::rt::tokio")]
async fn cli_checkout_rejects_path_traversal_key_ids() {
    let tmp = kernal_api::fs::TemporaryDirectory::new().unwrap();
    for bad_key in [
        "../outside",
        "../../etc/passwd",
        "a/b",
        "a\\b",
        ".hidden",
        "",
    ] {
        let err = run_cli(SnapshotArgs {
            command: SnapshotCommand::Checkout {
                store: tmp.path().join("store"),
                key: bad_key.to_owned(),
                dest: tmp.path().join("dest"),
                max_delta_bytes: DEFAULT_MAX_DELTA_BYTES,
                backend: RequestedSnapshotBackend::Copy,
                json: false,
            },
        })
        .await
        .expect_err(&format!("key {bad_key:?} must be rejected"));
        assert_eq!(err.kind(), io::ErrorKind::InvalidInput);
    }
}

#[test]
fn streaming_scan_tree_manifest_hashes_multi_chunk_files_accurately() {
    let tmp = kernal_api::fs::TemporaryDirectory::new().unwrap();
    let root = tmp.path().join("tree");
    fs::create_dir_all(root.join("nested")).unwrap();
    // Span > 3 x 64 KiB streaming buffer chunks plus empty file and delta marker.
    let large: Vec<u8> = (0..(210 * 1024)).map(|i| (i % 251) as u8).collect();
    fs::write(root.join("nested/large.rlib"), &large).unwrap();
    fs::write(root.join("empty.rmeta"), b"").unwrap();
    fs::write(root.join(DELTA_LAYER_MARKER), b"{\"ignored\":true}").unwrap();

    let manifest = scan_tree_manifest(&root).unwrap();
    assert_eq!(manifest.len(), 2);
    assert!(!manifest.contains_key(DELTA_LAYER_MARKER));
    assert_eq!(manifest["nested/large.rlib"].size, large.len() as u64);
    assert_eq!(
        manifest["nested/large.rlib"].sha256,
        Sha256Hex::from_bytes(*Sha256Hasher::digest(&large).as_bytes())
    );
    assert_eq!(manifest["empty.rmeta"].size, 0);
    assert_eq!(
        manifest["empty.rmeta"].sha256,
        Sha256Hex::from_bytes(*Sha256Hasher::digest(b"").as_bytes())
    );
}

#[kernal_api::rt::tokio::test(crate = "kernal_api::rt::tokio")]
async fn materialize_writable_delta_forbids_silent_downgrade_and_prevents_nesting() {
    let tmp = kernal_api::fs::TemporaryDirectory::new().unwrap();
    let store = SnapshotStore::open(tmp.path().join("store")).unwrap();
    let src = tmp.path().join("src");
    populate_target_dir(&src);

    let base = store
        .freeze(
            &src,
            &sample_key("tree-no-downgrade"),
            "main",
            RequestedSnapshotBackend::Copy,
            Some(100),
        )
        .await
        .unwrap();
    assert_eq!(base.backend, RealizedSnapshotBackend::Copy);

    // Explicit Btrfs against a Copy base must error (never silently downgrade).
    let dest_btrfs = tmp.path().join("dest-btrfs");
    let err = store
        .checkout_delta_layer_1(
            &base.key_id,
            &dest_btrfs,
            DEFAULT_MAX_DELTA_BYTES,
            RequestedSnapshotBackend::Btrfs,
            Some(110),
        )
        .await
        .expect_err("explicit Btrfs checkout from Copy base must not silently downgrade");
    assert_eq!(err.kind(), io::ErrorKind::InvalidInput);
    assert!(!dest_btrfs.exists());

    // Direct call to materialize_writable_delta with already-existing dest_dir
    // must fail with AlreadyExists (preventing nested subvolume creation).
    let existing = tmp.path().join("already-exists");
    fs::create_dir_all(&existing).unwrap();
    let nest_err = materialize_writable_delta(
        &base.path,
        &existing,
        RealizedSnapshotBackend::Copy,
        RequestedSnapshotBackend::Copy,
    )
    .await
    .expect_err("existing dest_dir must be refused to prevent nested subvolumes");
    assert_eq!(nest_err.kind(), io::ErrorKind::AlreadyExists);

    // Explicit Reflink on a non-reflink volume must error (never silently downgrade).
    let supports_reflink =
        crate::platform::fs::delivery_probe::probe_delivery_capability(&base.path, tmp.path())
            == crate::platform::fs::delivery_probe::DeliveryCapability::Reflink;
    if !supports_reflink {
        let dest_reflink = tmp.path().join("dest-reflink");
        let reflink_err = store
            .checkout_delta_layer_1(
                &base.key_id,
                &dest_reflink,
                DEFAULT_MAX_DELTA_BYTES,
                RequestedSnapshotBackend::Reflink,
                Some(120),
            )
            .await
            .expect_err("explicit Reflink on non-reflink volume must fail, not downgrade");
        assert!(
            reflink_err.to_string().contains("reflink"),
            "unexpected error: {reflink_err}"
        );
        assert!(
            !dest_reflink.exists(),
            "failed explicit reflink checkout must clean up partial destination"
        );
    }
}

#[kernal_api::rt::tokio::test(crate = "kernal_api::rt::tokio")]
async fn empty_tree_on_non_reflink_volume_is_not_classified_as_reflink() {
    let tmp = kernal_api::fs::TemporaryDirectory::new().unwrap();
    let store = SnapshotStore::open(tmp.path().join("store")).unwrap();
    let empty_src = tmp.path().join("empty-target");
    fs::create_dir_all(&empty_src).unwrap();

    let supports_reflink =
        crate::platform::fs::delivery_probe::probe_delivery_capability(&empty_src, tmp.path())
            == crate::platform::fs::delivery_probe::DeliveryCapability::Reflink;
    if supports_reflink {
        return;
    }

    let auto_rec = store
        .freeze(
            &empty_src,
            &sample_key("tree-empty-auto"),
            "main",
            RequestedSnapshotBackend::Auto,
            Some(100),
        )
        .await
        .unwrap();
    assert_eq!(
        auto_rec.backend,
        RealizedSnapshotBackend::Copy,
        "empty tree on ext4 must not be misrecorded as Reflink (ADV1-11)"
    );

    let reflink_err = store
        .freeze(
            &empty_src,
            &sample_key("tree-empty-reflink"),
            "main",
            RequestedSnapshotBackend::Reflink,
            Some(110),
        )
        .await
        .expect_err("explicit Reflink freeze on non-reflink volume must fail even for empty dir");
    assert!(reflink_err.to_string().contains("reflink"));
}

#[kernal_api::rt::tokio::test(crate = "kernal_api::rt::tokio")]
async fn gc_preserves_sqlite_row_when_subvolume_delete_fails_and_commits_succeeded_victims() {
    let tmp = kernal_api::fs::TemporaryDirectory::new().unwrap();
    let store = SnapshotStore::open(tmp.path().join("store")).unwrap();
    let target = tmp.path().join("target");
    populate_target_dir(&target);

    // Freeze three snapshots on `main` so s1 and s2 are both superseded by s3.
    let s1 = store
        .freeze(
            &target,
            &sample_key("tree-gc-1"),
            "main",
            RequestedSnapshotBackend::Copy,
            Some(10),
        )
        .await
        .unwrap();
    let s2 = store
        .freeze(
            &target,
            &sample_key("tree-gc-2"),
            "main",
            RequestedSnapshotBackend::Copy,
            Some(20),
        )
        .await
        .unwrap();
    let s3 = store
        .freeze(
            &target,
            &sample_key("tree-gc-3"),
            "main",
            RequestedSnapshotBackend::Copy,
            Some(30),
        )
        .await
        .unwrap();

    // Mark s2 as `btrfs` in SQLite on a non-btrfs directory so `btrfs subvolume
    // delete` fails. `remove_tree_classified` must NOT fall through to
    // `remove_dir_all_exclusive`, GC must return `Err`, s2's SQLite row + disk
    // directory must be preserved (no leaked orphan), and s1 (whose deletion
    // succeeded) must be committed cleanly (no ghost row!).
    store
        .with_conn(|conn| {
            conn.execute(
                "UPDATE snapshots SET backend = 'btrfs' WHERE key_id = ?1",
                [s2.key_id.as_str()],
            )
            .map_err(io::Error::other)?;
            Ok(())
        })
        .unwrap();

    let err = store
        .gc(10, u64::MAX)
        .await
        .expect_err("GC must surface btrfs subvolume deletion failure");
    assert!(
        err.to_string().contains("btrfs subvolume delete failed"),
        "unexpected GC error: {err}"
    );

    // s1 succeeded and its SQLite row was committed cleanly (no ghost row).
    assert!(!s1.path.exists());
    assert!(store.get_by_key(&s1.key_id).unwrap().is_none());

    // s2 failed deletion -> BOTH disk tree and SQLite row remain intact.
    assert!(
        s2.path.is_dir(),
        "btrfs deletion failure must never fall through to remove_dir_all"
    );
    assert!(
        store.get_by_key(&s2.key_id).unwrap().is_some(),
        "SQLite row must be preserved when on-disk deletion fails"
    );

    // s3 stays untouched.
    assert!(s3.path.is_dir());
    assert!(store.get_by_key(&s3.key_id).unwrap().is_some());
}

#[kernal_api::rt::tokio::test(crate = "kernal_api::rt::tokio")]
async fn checkout_delta_rebase_respects_existing_btrfs_marker_instead_of_hardcoding_copy() {
    let tmp = kernal_api::fs::TemporaryDirectory::new().unwrap();
    let store = SnapshotStore::open(tmp.path().join("store")).unwrap();
    let target = tmp.path().join("target");
    populate_target_dir(&target);

    let base = store
        .freeze(
            &target,
            &sample_key("tree-rebase-btrfs"),
            "main",
            RequestedSnapshotBackend::Copy,
            Some(100),
        )
        .await
        .unwrap();

    let dest = tmp.path().join("slot-target");
    let mut marker = store
        .checkout_delta_layer_1(
            &base.key_id,
            &dest,
            DEFAULT_MAX_DELTA_BYTES,
            RequestedSnapshotBackend::Copy,
            Some(110),
        )
        .await
        .unwrap();
    // Simulate a checked-out Btrfs delta-layer-1 marker on disk.
    marker.backend = RealizedSnapshotBackend::Btrfs;
    write_json_atomic(&dest.join(DELTA_LAYER_MARKER), &marker).unwrap();

    // Rebase must detect `marker.backend == Btrfs` and route deletion through
    // `btrfs subvolume delete` (failing on a plain non-btrfs dir) rather than
    // hardcoding `Copy` removal.
    let err = store
        .checkout_delta_layer_1(
            &base.key_id,
            &dest,
            DEFAULT_MAX_DELTA_BYTES,
            RequestedSnapshotBackend::Copy,
            Some(120),
        )
        .await
        .expect_err("rebase over Btrfs-marked delta must use btrfs delete, not hardcoded Copy");
    assert!(
        err.to_string().contains("btrfs subvolume delete failed"),
        "unexpected rebase error: {err}"
    );
    assert!(dest.is_dir(), "must not fall through to remove_dir_all");
}

#[test]
fn corrupted_stored_backend_in_sqlite_fails_closed_on_read() {
    let tmp = kernal_api::fs::TemporaryDirectory::new().unwrap();
    let store = SnapshotStore::open(tmp.path().join("store")).unwrap();
    let key = sample_key("tree-corrupt-backend");
    let key_id = key.key_id().unwrap();
    let compat_hex = key.compat_key().unwrap().to_hex();

    store
        .with_conn(|conn| {
            conn.execute(
                "INSERT INTO snapshots (
                    key_id, compat_key, repo, branch, tree_hash, toolchain_hash,
                    target_triple, lockfile_hash, created_unix_ms, last_used_unix_ms,
                    total_bytes, file_count, backend, path, superseded_by
                ) VALUES (?1, ?2, 'r', 'main', 't', ?3, 'x86_64-unknown-linux-gnu', ?4, 1, 1, 0, 0, 'bogus_backend', '/tmp/x', NULL)",
                params![
                    key_id.as_str(),
                    compat_hex,
                    key.toolchain_hash.to_hex(),
                    key.lockfile_hash.to_hex(),
                ],
            )
            .map_err(io::Error::other)?;
            Ok(())
        })
        .unwrap();

    let err = store
        .get_by_key(&key_id)
        .expect_err("corrupt stored backend must fail closed instead of mapping to Copy");
    assert!(
        err.to_string().contains("invalid stored snapshot backend"),
        "unexpected error: {err}"
    );
}
