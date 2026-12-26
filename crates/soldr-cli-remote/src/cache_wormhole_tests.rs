use super::{receive_once, serve_once, TransferPathKind};
use crate::cache_dag::{BlockHeader, BuildDirLayout, CacheBlock, ChunkStore};
use std::net::{IpAddr, Ipv4Addr, SocketAddr};

fn test_block(store: &ChunkStore, payload: &[u8]) -> CacheBlock {
    let manifest = store.ingest_bytes(payload, 1024).expect("ingest");
    let header = BlockHeader {
        schema_version: 1,
        parent_block_ids: Vec::new(),
        compat_key: "compat-wormhole".into(),
        repo: "forge-ci/soldr".into(),
        branch: "main".into(),
        git_commit: "abc123".into(),
        git_tree_id: "tree123".into(),
        toolchain_hash: "1.100.1".into(),
        target_triple: soldr_core::core::TargetTriple::X86_64_UNKNOWN_LINUX_GNU.into(),
        profile: "debug".into(),
        build_dir_layout: BuildDirLayout::NewLayout,
        lockfile_hash: "lock".into(),
        feature_set: "default".into(),
        dylint_driver_abi: "6.6.0".into(),
        codegen_env: "default".into(),
        chunks_merkle_root: String::new(),
        tree_manifest_blake3: "tree".into(),
        cargo_global_cache_digest: None,
    };
    CacheBlock::seal(header, manifest).expect("seal")
}

#[test]
fn loopback_wormhole_transfer_verifies_blake3_and_emits_benchmark_metrics() {
    let tmp = kernal_api::fs::TemporaryDirectory::new().expect("tmpdir");
    let src_store = ChunkStore::new(tmp.path().join("src"));
    let dst_store = ChunkStore::new(tmp.path().join("dst"));
    let payload: Vec<u8> = (0..4096u32).map(|i| (i % 251) as u8).collect();
    let block = test_block(&src_store, &payload);

    let bind = SocketAddr::new(IpAddr::V4(Ipv4Addr::LOCALHOST), 0);
    let (addr, handle) =
        serve_once(bind, "7-cobalt-tiger", &block, &src_store, None).expect("serve");
    let (received, metrics) =
        receive_once(addr, "7-cobalt-tiger", &block.block_id, &dst_store).expect("recv");
    handle.join().expect("join").expect("sender ok");

    assert_eq!(received.block_id, block.block_id);
    assert_eq!(
        dst_store
            .assemble_bytes(&received.manifest)
            .expect("assemble"),
        payload
    );
    assert_eq!(metrics.path_kind, TransferPathKind::DirectLoopback);
    assert_eq!(metrics.total_chunks, 4);
    assert_eq!(metrics.transferred_chunks, 4);
    assert!(metrics.bytes_transferred >= payload.len() as u64);
    assert!(metrics.throughput_mb_s > 0.0);
    // Validate JSON metric schema fields required by #5032.
    let json = serde_json::to_value(&metrics).expect("json");
    for field in [
        "rendezvous_ms",
        "ttfb_ms",
        "path_kind",
        "throughput_mb_s",
        "bytes_transferred",
        "dedup_ratio",
    ] {
        assert!(json.get(field).is_some(), "missing field {field}");
    }
}

#[test]
fn loopback_wormhole_transfer_fails_loudly_on_tampered_chunk_and_wrong_code() {
    let tmp = kernal_api::fs::TemporaryDirectory::new().expect("tmpdir");
    let src_store = ChunkStore::new(tmp.path().join("src"));
    let dst_store = ChunkStore::new(tmp.path().join("dst"));
    let payload = vec![42u8; 2048];
    let block = test_block(&src_store, &payload);

    let bind = SocketAddr::new(IpAddr::V4(Ipv4Addr::LOCALHOST), 0);
    let (addr, handle) =
        serve_once(bind, "9-amber-hawk", &block, &src_store, Some(1)).expect("serve tampered");
    let err = receive_once(addr, "9-amber-hawk", &block.block_id, &dst_store)
        .expect_err("tampered chunk must fail loudly");
    assert!(err.contains("tampered"), "unexpected error: {err}");
    let _ = handle.join();

    // Wrong transfer code must fail PAKE handshake.
    let (addr2, handle2) =
        serve_once(bind, "9-amber-hawk", &block, &src_store, None).expect("serve");
    let err2 = receive_once(addr2, "9-wrong-code", &block.block_id, &dst_store)
        .expect_err("wrong PAKE code must fail");
    assert!(err2.contains("PAKE"), "unexpected error: {err2}");
    let _ = handle2.join();
}
