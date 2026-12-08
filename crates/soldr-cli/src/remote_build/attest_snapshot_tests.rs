use super::*;

fn sample_key(tree: &str) -> SnapshotKey {
    SnapshotKey {
        repo: "forge-ci/soldr".into(),
        tree_hash: tree.into(),
        toolchain_hash: "rustc-1.98.1-abc123".into(),
        target_triple: "x86_64-unknown-linux-gnu".into(),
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

#[test]
fn freeze_checkout_delta_layer_1_measures_warm_hit_rate_and_never_stacks_deltas() {
    let tmp = tempfile::tempdir().unwrap();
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

#[test]
fn descendant_resolves_nearest_attested_ancestor_and_gc_evicts_superseded_then_lru() {
    let tmp = tempfile::tempdir().unwrap();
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
        .unwrap();
    let s2 = store
        .freeze(
            &target,
            &sample_key(&t2),
            "feature-a",
            SnapshotBackend::Copy,
            Some(200),
        )
        .unwrap();
    let s3 = store
        .freeze(
            &target,
            &sample_key(&t3),
            "main",
            SnapshotBackend::Copy,
            Some(300),
        )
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
    let report = store.gc(1, u64::MAX).unwrap();
    assert_eq!(report.evicted_superseded, vec![s1.key_id.clone()]);
    assert_eq!(report.evicted_lru, vec![s2.key_id.clone()]);
    assert_eq!(report.remaining_snapshots, 1);
    assert!(!s1.path.exists());
    assert!(!s2.path.exists());
    assert!(s3.path.exists());
}

#[test]
fn concurrent_slots_share_immutable_base_with_isolated_delta_layer_1_and_cli_roundtrip() {
    let tmp = tempfile::tempdir().unwrap();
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
        .unwrap();
    store
        .checkout_delta_layer_1(
            &key_id,
            &slot_b,
            DEFAULT_MAX_DELTA_BYTES,
            SnapshotBackend::Copy,
            None,
        )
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
fn concurrent_cold_opens_on_fresh_snapshot_store_never_fail_with_sqlite_busy() {
    use std::sync::Arc;

    const ROUNDS: usize = 6;
    const THREADS: usize = 10;

    for round in 0..ROUNDS {
        let dir = tempfile::tempdir().unwrap();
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
