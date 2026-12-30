use super::{
    download_block_multi_peer, ChunkPeer, DownloadBudget, LeaseReplayGuard, NonceLease,
    PeerFallbackReason, PeerFetchError,
};
use crate::attestation_v2::AttestationSigner;
use crate::cache_dag::{BlockHeader, BuildDirLayout, CacheBlock, ChunkStore};
use std::collections::HashMap;
use std::time::Duration;

struct MockPeer {
    id: String,
    chunks: HashMap<String, Vec<u8>>,
    fail_after: Option<usize>,
    corrupt_chunk: Option<String>,
    always_timeout: bool,
    served: usize,
}

impl ChunkPeer for MockPeer {
    fn peer_id(&self) -> &str {
        &self.id
    }

    fn has_chunk(&self, blake3: &str) -> bool {
        self.chunks.contains_key(blake3)
    }

    fn fetch_chunk(
        &mut self,
        _lease: &NonceLease,
        blake3: &str,
    ) -> Result<Vec<u8>, PeerFetchError> {
        if self.always_timeout {
            std::thread::sleep(Duration::from_millis(15));
            return Err(PeerFetchError::TimedOut);
        }
        if let Some(limit) = self.fail_after {
            if self.served >= limit {
                return Err(PeerFetchError::Disconnected("peer killed".into()));
            }
        }
        let mut data = self
            .chunks
            .get(blake3)
            .cloned()
            .ok_or(PeerFetchError::NotFound)?;
        self.served += 1;
        if self.corrupt_chunk.as_deref() == Some(blake3) && !data.is_empty() {
            data[0] ^= 0xff;
        }
        Ok(data)
    }
}

pub(crate) fn make_block(
    store: &ChunkStore,
    data: &[u8],
    chunk_size: usize,
) -> (CacheBlock, HashMap<String, Vec<u8>>) {
    let manifest = store.ingest_bytes(data, chunk_size).unwrap();
    let mut map = HashMap::new();
    for c in &manifest.chunks {
        map.insert(c.blake3.clone(), store.read_chunk(&c.blake3).unwrap());
    }
    let header = BlockHeader {
        schema_version: 1,
        parent_block_ids: vec![],
        compat_key: "compat-p2p".into(),
        repo: "forge-ci/soldr".into(),
        branch: "main".into(),
        git_commit: "c1".into(),
        git_tree_id: "t1".into(),
        toolchain_hash: "1.100.1".into(),
        target_triple: soldr_core::core::TargetTriple::X86_64_UNKNOWN_LINUX_GNU.into(),
        profile: "debug".into(),
        build_dir_layout: BuildDirLayout::NewLayout,
        lockfile_hash: "lock".into(),
        feature_set: "default".into(),
        dylint_driver_abi: "6.6.0".into(),
        codegen_env: "default".into(),
        chunks_merkle_root: String::new(),
        tree_manifest_blake3: "m1".into(),
        cargo_global_cache_digest: None,
    };
    (CacheBlock::seal(header, manifest).unwrap(), map)
}

fn make_lease(
    signer: &AttestationSigner,
    block_id: &str,
    nonce: &str,
    expires_at: u64,
) -> NonceLease {
    NonceLease::sign(
        NonceLease {
            lease_id: format!("lease-{nonce}"),
            nonce_hex: nonce.to_owned(),
            transfer_code: "7-code".to_owned(),
            block_id: block_id.to_owned(),
            authorized_seeders: vec!["peer-a".into(), "peer-b".into()],
            expires_at_unix_ms: expires_at,
            max_bytes: 1024 * 1024,
            signal_public_key_hex: String::new(),
            signal_signature_hex: String::new(),
        },
        signer,
    )
}

#[test]
fn mid_transfer_peer_kill_failover_completes_without_redownload() {
    let tmp = kernal_api::fs::TemporaryDirectory::new().unwrap();
    let src = ChunkStore::new(tmp.path().join("src"));
    let dst = ChunkStore::new(tmp.path().join("dst"));
    let payload: Vec<u8> = (0..10_000u32).map(|i| (i % 239) as u8).collect();
    let (block, map) = make_block(&src, &payload, 1000);
    let signer = AttestationSigner::from_seed([1u8; 32], None);
    let lease = make_lease(&signer, &block.block_id, "nonce-1", u64::MAX);

    let mut peers: Vec<Box<dyn ChunkPeer>> = vec![
        Box::new(MockPeer {
            id: "peer-a".into(),
            chunks: map.clone(),
            fail_after: Some(2),
            corrupt_chunk: None,
            always_timeout: false,
            served: 0,
        }),
        Box::new(MockPeer {
            id: "peer-b".into(),
            chunks: map,
            fail_after: None,
            corrupt_chunk: None,
            always_timeout: false,
            served: 0,
        }),
    ];

    let summary =
        download_block_multi_peer(&block, &lease, &dst, &mut peers, &DownloadBudget::default())
            .expect("failover must succeed");
    assert_eq!(summary.total_chunks, 10);
    assert_eq!(summary.downloaded_chunks, 10);
    assert_eq!(summary.reused_local_chunks, 0);
    assert!(summary.anomalies.iter().any(|a| a.peer_id == "peer-a"));
    assert_eq!(dst.assemble_bytes(&block.manifest).unwrap(), payload);
}

#[test]
fn byzantine_corrupt_chunk_bans_peer_and_fetches_clean_from_peer_b() {
    let tmp = kernal_api::fs::TemporaryDirectory::new().unwrap();
    let src = ChunkStore::new(tmp.path().join("src"));
    let dst = ChunkStore::new(tmp.path().join("dst"));
    let payload = vec![7u8; 4000];
    let (block, map) = make_block(&src, &payload, 1000);
    let bad_hash = block.manifest.chunks[0].blake3.clone();
    let signer = AttestationSigner::from_seed([2u8; 32], None);
    let lease = make_lease(&signer, &block.block_id, "nonce-2", u64::MAX);

    let mut peers: Vec<Box<dyn ChunkPeer>> = vec![
        Box::new(MockPeer {
            id: "rogue-peer".into(),
            chunks: map.clone(),
            fail_after: None,
            corrupt_chunk: Some(bad_hash),
            always_timeout: false,
            served: 0,
        }),
        Box::new(MockPeer {
            id: "honest-peer".into(),
            chunks: map,
            fail_after: None,
            corrupt_chunk: None,
            always_timeout: false,
            served: 0,
        }),
    ];

    let summary =
        download_block_multi_peer(&block, &lease, &dst, &mut peers, &DownloadBudget::default())
            .expect("byzantine failover must succeed");
    assert_eq!(summary.banned_peers, vec!["rogue-peer".to_string()]);
    assert_eq!(dst.assemble_bytes(&block.manifest).unwrap(), payload);
}

#[test]
fn chunk_level_resume_and_delta_set_difference_skip_existing_chunks() {
    let tmp = kernal_api::fs::TemporaryDirectory::new().unwrap();
    let src = ChunkStore::new(tmp.path().join("src"));
    let dst = ChunkStore::new(tmp.path().join("dst"));
    let payload: Vec<u8> = (0..6000u32).map(|i| (i % 199) as u8).collect();
    let (block, map) = make_block(&src, &payload, 1000);
    // Pre-populate 3 of 6 chunks locally (simulating 50% resume or parent branch chunks).
    for c in block.manifest.chunks.iter().take(3) {
        dst.put_chunk(&map[&c.blake3]).unwrap();
    }
    let signer = AttestationSigner::from_seed([3u8; 32], None);
    let lease = make_lease(&signer, &block.block_id, "nonce-3", u64::MAX);
    let mut peers: Vec<Box<dyn ChunkPeer>> = vec![Box::new(MockPeer {
        id: "peer-a".into(),
        chunks: map,
        fail_after: None,
        corrupt_chunk: None,
        always_timeout: false,
        served: 0,
    })];

    let summary =
        download_block_multi_peer(&block, &lease, &dst, &mut peers, &DownloadBudget::default())
            .expect("resume ok");
    assert_eq!(summary.reused_local_chunks, 3);
    assert_eq!(summary.downloaded_chunks, 3);
}

#[test]
fn lease_auth_rejects_forged_replayed_and_expired_leases_and_timeout_falls_back() {
    let signer = AttestationSigner::from_seed([4u8; 32], None);
    let pinned = signer.public_key_hex();
    let valid = make_lease(&signer, "blk-1", "deadbeef", 1_000);

    let mut guard = LeaseReplayGuard::default();
    guard
        .accept(&valid, &pinned, "peer-a", 500)
        .expect("first accept");
    assert!(
        guard.accept(&valid, &pinned, "peer-a", 501).is_err(),
        "replayed nonce must be rejected"
    );

    let expired = make_lease(&signer, "blk-1", "cafe01", 100);
    assert!(
        guard.accept(&expired, &pinned, "peer-a", 200).is_err(),
        "expired lease must be rejected"
    );

    let mut forged = make_lease(&signer, "blk-1", "cafe02", 1_000);
    forged.signal_signature_hex = "00".repeat(64);
    assert!(
        guard.accept(&forged, &pinned, "peer-a", 500).is_err(),
        "forged lease signature must be rejected"
    );

    // Stalled peer triggers typed FirstChunkTimeout fallback.
    let tmp = kernal_api::fs::TemporaryDirectory::new().unwrap();
    let src = ChunkStore::new(tmp.path().join("src"));
    let dst = ChunkStore::new(tmp.path().join("dst"));
    let (block, map) = make_block(&src, b"timeout-bytes", 1000);
    let mut peers: Vec<Box<dyn ChunkPeer>> = vec![Box::new(MockPeer {
        id: "stalled-peer".into(),
        chunks: map,
        fail_after: None,
        corrupt_chunk: None,
        always_timeout: true,
        served: 0,
    })];
    let err = download_block_multi_peer(
        &block,
        &valid,
        &dst,
        &mut peers,
        &DownloadBudget {
            first_chunk_timeout: Duration::from_millis(5),
            max_transfer_budget: Duration::from_secs(1),
        },
    )
    .expect_err("stalled peer must time out cleanly");
    assert_eq!(err, PeerFallbackReason::FirstChunkTimeout);
}

#[test]
fn swarm_proximity_breaks_ties_without_overriding_a_fast_origin() {
    use crate::swarm::Locality;
    let lan = Locality::Lan;
    let region = Locality::Region;
    let unknown = Locality::Unknown;
    assert!(lan.cost(12) < region.cost(12));
    assert!(region.cost(12) < unknown.cost(12));
    assert!(Locality::Origin.cost(10) < lan.cost(100));
}
