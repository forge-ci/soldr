use super::*;
use crate::attestation_v2::AttestationSigner;
use crate::cache_peer_engine::tests::make_block;
use kernal_api::fs::TemporaryDirectory;

async fn endpoint() -> Endpoint {
    Endpoint::bind(SecretKey::generate(), None, RelayMode::Default)
        .await
        .unwrap()
}

fn address(ep: &Endpoint) -> std::net::SocketAddr {
    let port = ep
        .bound_sockets()
        .into_iter()
        .find(|a| a.is_ipv4())
        .unwrap()
        .port();
    ([127, 0, 0, 1], port).into()
}

fn lane(conn: Connection, locality: Locality) -> Lane {
    Lane {
        source: Source::Peer(conn),
        locality,
        ms: 1,
        busy: false,
        failed: false,
        bytes: 0,
    }
}

#[tokio::test(crate = "kernal_api::rt::tokio")]
async fn swarm_recovers_on_another_authorized_peer_and_rejects_replay() {
    let tmp = TemporaryDirectory::new().unwrap();
    let src = ChunkStore::new(tmp.path().join("src"));
    let dst = ChunkStore::new(tmp.path().join("dst"));
    let data = b"12345678abcdefghijklmnop";
    let (block, _) = make_block(&src, data, 4);
    let signer = AttestationSigner::from_seed([7; 32], None);
    let seed = endpoint().await;
    let reader = endpoint().await;
    let other = endpoint().await;
    seed.set_alpns(&[wire::ALPN]);
    other.set_alpns(&[wire::ALPN]);
    let lease = signal::signed_lease(&signer, seed.id(), reader.id(), &block, now());
    assert!(lease
        .verify(
            &signer.public_key_bytes(),
            seed.id(),
            other.id(),
            &block,
            now()
        )
        .is_err());
    assert!(lease
        .verify(
            &signer.public_key_bytes(),
            seed.id(),
            reader.id(),
            &block,
            lease.expires_at
        )
        .is_err());
    let task = tokio::spawn(
        wire::Seeder {
            endpoint: seed.clone(),
            key: signer.public_key_bytes(),
            block: Arc::new(block.clone()),
            chunks: src.clone(),
            bytes_per_second: 10_000_000,
        }
        .serve(),
    );
    let good = wire::connect(&reader, seed.id(), address(&seed), &lease)
        .await
        .unwrap();
    assert!(wire::connect(&reader, seed.id(), address(&seed), &lease)
        .await
        .is_err());
    // Second authorized endpoint sends a clean FIN in the middle of a piece.
    let partial = async {
        let conn = other.accept().await.unwrap().unwrap();
        let (mut tx, mut rx) = conn.accept_bi().await.unwrap();
        let _ = rx.read_to_end(4).await.unwrap();
        tx.write_all(b"12").await.unwrap();
        tx.finish().unwrap();
        conn
    };
    let transfer = async {
        let failing = reader
            .connect_direct(other.id(), address(&other), wire::ALPN)
            .await
            .unwrap();
        let mut lanes = vec![lane(failing, Locality::Lan), lane(good, Locality::Region)];
        let mut report = Report::default();
        let work = missing_pieces(&dst, &block, &mut report);
        restore(
            work,
            &dst,
            &block,
            &mut lanes,
            async { Vec::new() },
            &mut report,
        )
        .await
        .unwrap();
        assert_eq!(report.reassigned, 1);
        assert_eq!(report.rejected_pieces, 0);
        assert_eq!(report.peer_bytes, data.len() as u64);
        assert_eq!(dst.assemble_bytes(&block.manifest).unwrap(), data);
        assert!(!dst.has_chunk(&zccache::hash::hash_bytes(b"12").to_hex()));
    };
    let _ = timeout(Duration::from_secs(6), async {
        tokio::join!(partial, transfer)
    })
    .await
    .unwrap();
    task.abort();
    let _ = task.await;
}

#[tokio::test(crate = "kernal_api::rt::tokio")]
async fn swarm_resumes_verified_pieces_and_preserves_existing_output_on_miss() {
    let tmp = TemporaryDirectory::new().unwrap();
    let store = DagStore::open(tmp.path()).unwrap();
    let (block, _) = make_block(store.chunks(), b"12345678", 4);
    let dest = tmp.path().join("result");
    let plan = tmp.path().join("plan");
    std::fs::write(
        &plan,
        serde_json::to_vec(&serde_json::json!({"block":block,"output":dest})).unwrap(),
    )
    .unwrap();
    assert!(run(&store, &plan, "wrong").await.is_err());
    let local = run(&store, &plan, &block.block_id).await.unwrap();
    assert_eq!(local.local_pieces, 2);
    assert_eq!(std::fs::read(&dest).unwrap(), b"12345678");
    std::fs::write(
        store.chunks().chunk_path(&block.manifest.chunks[1].blake3),
        b"bad!",
    )
    .unwrap();
    assert!(run(&store, &plan, &block.block_id).await.is_err());
    assert_eq!(std::fs::read(&dest).unwrap(), b"12345678");
    assert!(read_verified(store.chunks(), &block.manifest.chunks[0]).is_ok());
}

#[tokio::test(crate = "kernal_api::rt::tokio")]
async fn unavailable_piece_does_not_consume_lease_or_disconnect_partial_seeder() {
    let tmp = TemporaryDirectory::new().unwrap();
    let src = ChunkStore::new(tmp.path().join("src"));
    let partial = ChunkStore::new(tmp.path().join("partial"));
    let (block, _) = make_block(&src, b"12345678", 4);
    let signer = AttestationSigner::from_seed([8; 32], None);
    let reader = endpoint().await;
    let seed = endpoint().await;
    seed.set_alpns(&[wire::ALPN]);
    let lease = signal::signed_lease(&signer, seed.id(), reader.id(), &block, now());
    let task = tokio::spawn(
        wire::Seeder {
            endpoint: seed.clone(),
            key: signer.public_key_bytes(),
            block: Arc::new(block.clone()),
            chunks: partial.clone(),
            bytes_per_second: 1_000_000,
        }
        .serve(),
    );
    timeout(Duration::from_secs(6), async {
        let conn = wire::connect(&reader, seed.id(), address(&seed), &lease)
            .await
            .unwrap();
        assert!(wire::fetch(&conn, 0, 4).await.unwrap().is_empty());
        for piece in &block.manifest.chunks {
            let data = read_verified(&src, piece).unwrap();
            commit(&partial, piece, &data).unwrap();
            assert_eq!(wire::fetch(&conn, piece.index, 4).await.unwrap(), data);
        }
    })
    .await
    .unwrap();
    task.abort();
    let _ = task.await;
}

#[test]
fn sequential_window_prioritizes_earliest_gap_even_when_retries_arrive_out_of_order() {
    let tmp = TemporaryDirectory::new().unwrap();
    let src = ChunkStore::new(tmp.path().join("src"));
    let (block, _) = make_block(&src, b"abcdefghijklmnop", 1);
    let pieces = &block.manifest.chunks;
    let mut work = Sequential::default();
    for piece in pieces.iter().rev() {
        work.queue(piece);
    }
    // The first piece stalls. Completing subsequent pieces never permits
    // unbounded speculation past the first hole.
    for expected in 0..8 {
        let next = work.next().unwrap();
        assert_eq!(next.index, expected);
        work.start(next);
        if expected > 2 {
            work.finish(next);
        }
    }
    assert!(work.next().is_none());
    work.queue(&pieces[1]);
    work.queue(&pieces[2]);
    assert_eq!(work.next().unwrap().index, 1);
    work.queue(&pieces[0]);
    assert_eq!(work.next().unwrap().index, 0);
    for piece in &pieces[..3] {
        work.start(piece);
        work.finish(piece);
    }
    assert_eq!(work.next().unwrap().index, 8);
}

#[test]
fn paired_origin_work_stays_inside_the_first_missing_window() {
    let tmp = TemporaryDirectory::new().unwrap();
    let src = ChunkStore::new(tmp.path().join("src"));
    let (block, _) = make_block(&src, b"abcdefghijklmnop", 1);
    let mut work = Sequential::default();
    for piece in &block.manifest.chunks {
        work.queue(piece);
    }
    for i in [1, 3, 5, 7] {
        let piece = work.owned(PairSide::Odd).unwrap();
        assert_eq!(piece.index, i);
        work.start(piece);
        work.finish(piece);
    }
    assert!(work.owned(PairSide::Odd).is_none());
    assert_eq!(work.owned(PairSide::Even).unwrap().index, 0);
}

async fn seed_endpoint(
    store: &ChunkStore,
    block: &CacheBlock,
    signer: &AttestationSigner,
) -> (Endpoint, tokio::task::JoinHandle<()>) {
    let ep = endpoint().await;
    ep.set_alpns(&[wire::ALPN]);
    let task = tokio::spawn(
        wire::Seeder {
            endpoint: ep.clone(),
            key: signer.public_key_bytes(),
            block: Arc::new(block.clone()),
            chunks: store.clone(),
            bytes_per_second: 100_000_000,
        }
        .serve(),
    );
    (ep, task)
}

async fn granted_lane(
    reader: &Endpoint,
    source: &Endpoint,
    block: &CacheBlock,
    signer: &AttestationSigner,
    locality: Locality,
) -> Lane {
    let lease = signal::signed_lease(signer, source.id(), reader.id(), block, now());
    let conn = wire::connect(reader, source.id(), address(source), &lease)
        .await
        .unwrap();
    lane(conn, locality)
}

#[tokio::test(crate = "kernal_api::rt::tokio")]
async fn paired_readers_exchange_only_verified_pieces_and_rescue_after_departure() {
    timeout(Duration::from_secs(10), paired_trial())
        .await
        .unwrap();
}

async fn paired_trial() {
    let tmp = TemporaryDirectory::new().unwrap();
    let src = ChunkStore::new(tmp.path().join("src"));
    let a = ChunkStore::new(tmp.path().join("a"));
    let b = ChunkStore::new(tmp.path().join("b"));
    let data: Vec<_> = (0..12u8).flat_map(|i| vec![i; 65536]).collect();
    let (block, _) = make_block(&src, &data, 65536);
    let signer = AttestationSigner::from_seed([9; 32], None);
    // A third authenticated endpoint acts as the authoritative byte source.
    let (origin, origin_task) = seed_endpoint(&src, &block, &signer).await;
    let (john, john_task) = seed_endpoint(&a, &block, &signer).await;
    let (mary, mary_task) = seed_endpoint(&b, &block, &signer).await;
    let mut left = vec![
        granted_lane(&john, &origin, &block, &signer, Locality::Origin).await,
        granted_lane(&john, &mary, &block, &signer, Locality::Lan).await,
    ];
    let mut right = vec![
        granted_lane(&mary, &origin, &block, &signer, Locality::Origin).await,
        granted_lane(&mary, &john, &block, &signer, Locality::Lan).await,
    ];
    let mut ra = Report::default();
    let mut rb = Report::default();
    let mut wa = missing_pieces(&a, &block, &mut ra);
    let mut wb = missing_pieces(&b, &block, &mut rb);
    wa.side = Some(PairSide::Even);
    wb.side = Some(PairSide::Odd);
    let (x, y) = tokio::join!(
        restore(wa, &a, &block, &mut left, async { Vec::new() }, &mut ra),
        restore(wb, &b, &block, &mut right, async { Vec::new() }, &mut rb)
    );
    x.unwrap();
    y.unwrap();
    assert_eq!(a.assemble_bytes(&block.manifest).unwrap(), data);
    assert_eq!(b.assemble_bytes(&block.manifest).unwrap(), data);
    assert_eq!(ra.origin_bytes + rb.origin_bytes, data.len() as u64);
    assert_eq!(ra.paired_rescues + rb.paired_rescues, 0);
    assert_eq!(ra.peer_bytes, ra.origin_bytes);
    assert_eq!(rb.peer_bytes, rb.origin_bytes);
    mary_task.abort();
    let _ = mary_task.await;
    let c = ChunkStore::new(tmp.path().join("c"));
    let mut recovered = Report::default();
    let mut work = missing_pieces(&c, &block, &mut recovered);
    work.side = Some(PairSide::Odd);
    left[0] = granted_lane(&john, &origin, &block, &signer, Locality::Origin).await;
    restore(
        work,
        &c,
        &block,
        &mut left,
        async { Vec::new() },
        &mut recovered,
    )
    .await
    .unwrap();
    assert_eq!(c.assemble_bytes(&block.manifest).unwrap(), data);
    assert_eq!(recovered.origin_bytes, data.len() as u64);
    assert_eq!(recovered.rejected_pieces, 0);
    assert_eq!(recovered.paired_rescues, 6);
    john_task.abort();
    origin_task.abort();
}

#[test]
fn paired_plans_require_a_pinned_seeder_and_one_distinct_nearby_partner() {
    use crate::cache_dag::{BlockAttestationRef, TrustTier};
    let tmp = TemporaryDirectory::new().unwrap();
    let src = ChunkStore::new(tmp.path().join("src"));
    let (mut block, _) = make_block(&src, b"abc", 1);
    let signer = AttestationSigner::from_seed([10; 32], None);
    block.attestations.push(BlockAttestationRef::sign(
        &signer,
        &block.block_id,
        &"ad".repeat(32),
        TrustTier::FleetAttested,
    ));
    let mut plan: Plan = serde_json::from_value(serde_json::json!({
        "pair_side":"odd","block":block,"token_file":"fixture",
        "origin":"https://example.invalid/layer",
        "seed":{"ip":"127.0.0.1","signer_hex":signer.public_key_hex(),"bytes_per_second":500000,"seconds":10},
        "allowed":{"127.0.0.2":"lan"}
    })).unwrap();
    assert!(matches!(plan.side(), Some(PairSide::Odd)));
    let addr = IpAddr::from([127, 0, 0, 2]);
    plan.allowed.insert(addr, Locality::Region);
    assert!(plan.side().is_none());
    plan.allowed.insert(addr, Locality::Zone);
    assert!(plan.side().is_some());
    plan.allowed
        .insert(IpAddr::from([127, 0, 0, 3]), Locality::Lan);
    assert!(plan.side().is_none());
    plan.allowed.remove(&addr);
    plan.block.attestations.clear();
    assert!(plan.side().is_none());
}
