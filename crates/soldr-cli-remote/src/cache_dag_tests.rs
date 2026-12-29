use super::{
    BlockAttestationRef, BlockHeader, BuildDirLayout, CacheBlock, DagStore, ResolveQuery, TrustTier,
};
use crate::attestation_v2::AttestationSigner;

fn sample_header(branch: &str, commit: &str, parents: Vec<String>, compat: &str) -> BlockHeader {
    BlockHeader {
        schema_version: 1,
        parent_block_ids: parents,
        compat_key: compat.to_owned(),
        repo: "forge-ci/soldr".to_owned(),
        branch: branch.to_owned(),
        git_commit: commit.to_owned(),
        git_tree_id: format!("tree-{commit}"),
        toolchain_hash: "rustc-1.100.1".to_owned(),
        target_triple: soldr_core::core::TargetTriple::X86_64_UNKNOWN_LINUX_GNU.into(),
        profile: "debug".to_owned(),
        build_dir_layout: BuildDirLayout::NewLayout,
        lockfile_hash: "lock-v1".to_owned(),
        feature_set: "default".to_owned(),
        dylint_driver_abi: "6.6.0".to_owned(),
        codegen_env: "default".to_owned(),
        chunks_merkle_root: String::new(),
        tree_manifest_blake3: format!("manifest-{commit}"),
        cargo_global_cache_digest: Some("gc-1".to_owned()),
    }
}

#[test]
fn block_id_merkle_root_and_tamper_detection() {
    let tmp = kernal_api::fs::TemporaryDirectory::new().expect("tmpdir");
    let store = DagStore::open(tmp.path().join("dag")).expect("open dag");
    let manifest = store
        .chunks()
        .ingest_bytes(b"hello-world-cache-payload", 8)
        .expect("ingest");
    let mut block =
        CacheBlock::seal(sample_header("main", "c0", vec![], "compat-a"), manifest).expect("seal");
    block.verify(Some(store.chunks())).expect("valid block");

    // Mutating any header field must fail verification.
    let mut tampered_header = block.clone();
    tampered_header.header.branch = "evil".to_owned();
    assert!(tampered_header.verify(Some(store.chunks())).is_err());

    // Mutating a chunk byte on disk must fail verification.
    let first_chunk = block.manifest.chunks[0].blake3.clone();
    let chunk_path = store.chunks().chunk_path(&first_chunk);
    std::fs::write(&chunk_path, b"corrupted").expect("corrupt");
    assert!(block.verify(Some(store.chunks())).is_err());

    // Restoring chunk passes again.
    std::fs::write(&chunk_path, b"hello-wo").expect("restore");
    block.verify(Some(store.chunks())).expect("restored");
    block.header.parent_block_ids.push("forged".into());
    assert!(block.verify(Some(store.chunks())).is_err());
}

#[test]
fn ed25519_attestation_binding_accepts_valid_and_rejects_forged_or_replayed() {
    let tmp = kernal_api::fs::TemporaryDirectory::new().expect("tmpdir");
    let store = DagStore::open(tmp.path().join("dag")).expect("open");
    let signer = AttestationSigner::from_seed([7u8; 32], Some("dell-01".into()));

    let m1 = store.chunks().ingest_bytes(b"block-one-bytes", 8).unwrap();
    let mut b1 = CacheBlock::seal(sample_header("main", "c1", vec![], "compat-a"), m1).unwrap();
    let att = BlockAttestationRef::sign(
        &signer,
        &b1.block_id,
        "sha256-att-v2",
        TrustTier::FleetAttested,
    );
    b1.attestations.push(att.clone());
    b1.verify(Some(store.chunks())).expect("valid signature");
    assert_eq!(b1.max_trust_tier(), TrustTier::FleetAttested);

    // Forged signature must fail.
    let mut forged = b1.clone();
    forged.attestations[0].signature_hex = "00".repeat(64);
    assert!(forged.verify(Some(store.chunks())).is_err());

    // Replaying b1's attestation onto a different block b2 must fail.
    let m2 = store.chunks().ingest_bytes(b"block-two-bytes", 8).unwrap();
    let mut b2 = CacheBlock::seal(sample_header("main", "c2", vec![], "compat-a"), m2).unwrap();
    b2.attestations.push(att);
    assert!(b2.verify(Some(store.chunks())).is_err());
}

#[test]
fn branch_fork_merge_dag_ancestry_resolution_and_refcounted_gc() {
    let tmp = kernal_api::fs::TemporaryDirectory::new().expect("tmpdir");
    let store = DagStore::open(tmp.path().join("dag")).expect("open");
    let signer = AttestationSigner::from_seed([9u8; 32], Some("dell-02".into()));

    // Shared prefix chunk + branch-specific suffix chunk -> proves dedup + GC safety.
    let shared = b"SHARED_8";
    let mut payload_c0 = Vec::from(&shared[..]);
    payload_c0.extend_from_slice(b"C0_TAIL!");
    let mut payload_a1 = Vec::from(&shared[..]);
    payload_a1.extend_from_slice(b"A1_TAIL!");
    let mut payload_b1 = Vec::from(&shared[..]);
    payload_b1.extend_from_slice(b"B1_TAIL!");

    let mk = |branch: &str, commit: &str, parents: Vec<String>, payload: &[u8], tier: TrustTier| {
        let m = store.chunks().ingest_bytes(payload, 8).unwrap();
        let mut blk =
            CacheBlock::seal(sample_header(branch, commit, parents, "compat-a"), m).unwrap();
        if tier > TrustTier::Unverified {
            blk.attestations.push(BlockAttestationRef::sign(
                &signer,
                &blk.block_id,
                "att",
                tier,
            ));
        }
        store.put_block(&blk).unwrap();
        blk
    };

    let c0 = mk("main", "c0", vec![], &payload_c0, TrustTier::FleetAttested);
    let c1 = mk(
        "main",
        "c1",
        vec![c0.block_id.clone()],
        &payload_c0,
        TrustTier::FleetAttested,
    );
    let a1 = mk(
        "feat-a",
        "a1",
        vec![c1.block_id.clone()],
        &payload_a1,
        TrustTier::DeveloperSigned,
    );
    let _b1 = mk(
        "feat-b",
        "b1",
        vec![c1.block_id.clone()],
        &payload_b1,
        TrustTier::Unverified,
    );

    // Query for feat-a head with FleetAttested requirement falls back to c1 (nearest attested ancestor).
    let resolved = store
        .resolve_base(&ResolveQuery {
            repo: "forge-ci/soldr".into(),
            compat_key: "compat-a".into(),
            soft_family_key: None,
            git_ancestors: vec!["a1".into(), "c1".into(), "c0".into()],
            min_trust_tier: TrustTier::FleetAttested,
        })
        .unwrap()
        .expect("resolved");
    assert_eq!(resolved.block.block_id, c1.block_id);

    // Incompatible compat_key without soft_family_key returns None.
    let incompatible = store
        .resolve_base(&ResolveQuery {
            repo: "forge-ci/soldr".into(),
            compat_key: "compat-other".into(),
            soft_family_key: None,
            git_ancestors: vec!["c1".into()],
            min_trust_tier: TrustTier::Unverified,
        })
        .unwrap();
    assert!(incompatible.is_none());

    // Deleting a1 removes its unique chunk while retaining the shared chunk used by c0/c1.
    let gc = store.delete_block_and_gc(&a1.block_id).unwrap();
    assert_eq!(gc.blocks_removed, 1);
    assert_eq!(gc.chunks_removed, 1);
    assert_eq!(gc.chunks_retained, 1);
    c1.verify(Some(store.chunks()))
        .expect("c1 still intact after a1 GC");
}

#[test]
fn dag_sqlite_uses_wal_incremental_vacuum_skips_ddl_and_recovers_corrupt_db() {
    let tmp = kernal_api::fs::TemporaryDirectory::new().expect("tmpdir");
    let dag_root = tmp.path().join("dag");
    let store = DagStore::open(&dag_root).expect("open dag");

    let mode: String = store
        .conn
        .query_row("PRAGMA journal_mode", [], |r| r.get(0))
        .expect("journal_mode");
    let auto_vacuum: i64 = store
        .conn
        .query_row("PRAGMA auto_vacuum", [], |r| r.get(0))
        .expect("auto_vacuum");
    assert_eq!(mode.to_ascii_lowercase(), "wal");
    assert_eq!(auto_vacuum, 2, "auto_vacuum must be INCREMENTAL");

    // Hold a write txn on `store`; a concurrent opener on the already-
    // initialized DB must succeed without DDL write lock contention (soldr#5080).
    store
        .conn
        .write_txn(crate::cache_lib::sqlite_open::DEFAULT_BUSY_TIMEOUT, |_tx| {
            let second = DagStore::open(&dag_root).expect("concurrent open must skip DDL");
            assert!(second
                .get_block("missing")
                .expect("read during write")
                .is_none());
            Ok(())
        })
        .expect("hold write lock");
    drop(store);

    // Corrupt dag.sqlite3 and confirm quarantine-and-recreate recovery (soldr#5084).
    std::fs::write(dag_root.join("dag.sqlite3"), b"corrupt-dag-header").expect("corrupt");
    let recovered = DagStore::open(&dag_root).expect("recover corrupt dag.sqlite3");
    assert!(recovered.get_block("missing").unwrap().is_none());
}

#[test]
fn dag_gc_passively_checkpoints_wal_without_blocking_readers() {
    let tmp = kernal_api::fs::TemporaryDirectory::new().expect("tmpdir");
    let dag_root = tmp.path().join("dag");
    let store = DagStore::open(&dag_root).expect("open dag");
    // WalBoundedConn enforces wal_autocheckpoint=2000 (> the handful of pages
    // written below), so WAL frames stay uncheckpointed unless
    // `delete_block_and_gc` explicitly runs `wal_checkpoint(PASSIVE)`.
    let autockpt: i64 = store
        .conn
        .query_row("PRAGMA wal_autocheckpoint", [], |r| r.get(0))
        .expect("query wal_autocheckpoint");
    assert_eq!(
        autockpt,
        i64::from(crate::cache_lib::sqlite_open::WAL_AUTOCHECKPOINT_PAGES)
    );

    let m1 = store.chunks().ingest_bytes(b"dag-gc-block-1", 8).unwrap();
    let b1 = CacheBlock::seal(sample_header("main", "c1", vec![], "compat-a"), m1).unwrap();
    let m2 = store.chunks().ingest_bytes(b"dag-gc-block-2", 8).unwrap();
    let b2 = CacheBlock::seal(sample_header("main", "c2", vec![], "compat-a"), m2).unwrap();
    store.put_block(&b1).unwrap();
    store.put_block(&b2).unwrap();

    // Case 1: with no active reader, GC checkpoints all WAL frames (soldr#5098).
    let report = store.delete_block_and_gc(&b1.block_id).unwrap();
    assert_eq!(report.blocks_removed, 1);
    let (busy, log, checkpointed): (i32, i32, i32) = store
        .conn
        .query_row("PRAGMA wal_checkpoint(PASSIVE)", [], |r| {
            Ok((r.get(0)?, r.get(1)?, r.get(2)?))
        })
        .expect("check wal checkpoint");
    assert_eq!(
        (busy, log),
        (0, checkpointed),
        "dag GC must passively checkpoint WAL frames even when freelist_count == 0"
    );

    // Case 2: with an active DEFERRED read transaction open, GC completes
    // promptly without blocking (non-blocking PASSIVE checkpoint).
    let reader = crate::cache_lib::sqlite_open::open_read_only(
        &dag_root.join("dag.sqlite3"),
        std::time::Duration::from_secs(5),
    )
    .expect("open ro reader");
    reader
        .with_read_snapshot(|reader| {
            let _: i64 = reader.query_row("SELECT COUNT(*) FROM blocks", [], |r| r.get(0))?;

            let started = std::time::Instant::now();
            let report2 = store.delete_block_and_gc(&b2.block_id).unwrap();
            assert_eq!(report2.blocks_removed, 1);
            assert!(
                started.elapsed() < std::time::Duration::from_secs(2),
                "dag GC must not stall behind an active WAL reader"
            );
            Ok(())
        })
        .unwrap();
}
