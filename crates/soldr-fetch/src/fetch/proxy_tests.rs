//! forge-ci/soldr#4316: a soldr client pointed at `soldr proxy` with
//! `SOLDR_DOWNLOAD_MIRROR` reads through once, then hits the store.
//!
//! The upstream is a loopback fake that counts requests; strict mirror mode
//! keeps every client request on the proxy, so no real host is contacted.

use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::Arc;
use std::time::Duration;

use kernal_api::rt::tokio::io::{AsyncReadExt, AsyncWriteExt};
use kernal_api::rt::tokio::net::TcpListener;

use super::catalogue_model::Part;
use super::catalogue_transport::materialize_catalogue_part;
use super::download_mirror_tests::MirrorEnv;
use crate::fetch::proxy::{Proxy, ProxyStats};

const BODY: &[u8] = b"soldr proxy read-through fixture\n";
const ORIGIN_URL: &str = "https://github.com/forge-ci/proxy-fixture/releases/download/v1/part.bin";

/// Serve `body` after `delay` for every request; count the requests.
async fn spawn_upstream(body: &'static [u8], delay: Duration) -> (String, Arc<AtomicUsize>) {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let base = format!("http://{}", listener.local_addr().unwrap());
    let count = Arc::new(AtomicUsize::new(0));
    let seen = Arc::clone(&count);
    kernal_api::rt::tokio::spawn(async move {
        while let Ok((mut socket, _)) = listener.accept().await {
            seen.fetch_add(1, Ordering::SeqCst);
            kernal_api::rt::tokio::spawn(async move {
                let mut request = Vec::new();
                let mut chunk = [0u8; 2048];
                while !request.windows(4).any(|window| window == b"\r\n\r\n") {
                    match socket.read(&mut chunk).await {
                        Ok(0) | Err(_) => break,
                        Ok(read) => request.extend_from_slice(&chunk[..read]),
                    }
                }
                kernal_api::rt::tokio::time::sleep(delay).await;
                let head = format!(
                    "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                    body.len()
                );
                let _ = socket.write_all(head.as_bytes()).await;
                let _ = socket.write_all(body).await;
                let _ = socket.shutdown().await;
            });
        }
    });
    (base, count)
}

fn sha256_hex(bytes: &[u8]) -> String {
    let mut hasher = kernal_api::hash::Sha256Hasher::new();
    hasher.update(bytes);
    hasher.finalize().to_hex()
}

fn part() -> Part {
    Part {
        number: 1,
        size_bytes: BODY.len() as u64,
        sha256: sha256_hex(BODY),
        urls: vec![ORIGIN_URL.to_owned()],
    }
}

/// Start a proxy over `upstream`; returns its base URL, stats and store.
async fn start_proxy(
    upstream: &str,
) -> (String, Arc<ProxyStats>, kernal_api::fs::TemporaryDirectory) {
    let store = kernal_api::fs::TemporaryDirectory::new().unwrap();
    let proxy = Proxy::bind(
        "127.0.0.1:0".parse().unwrap(),
        store.path().to_path_buf(),
        Some(upstream.to_owned()),
    )
    .await
    .unwrap();
    let base = format!("http://{}", proxy.local_addr().unwrap());
    let stats = proxy.stats();
    kernal_api::rt::tokio::spawn(proxy.serve());
    (base, stats, store)
}

/// One client download into a fresh client cache, returning the bytes.
async fn client_download() -> Result<Vec<u8>, crate::core::SoldrError> {
    let cache = kernal_api::fs::TemporaryDirectory::new().unwrap();
    std::fs::create_dir_all(cache.path().join("parts")).unwrap();
    let asset = materialize_catalogue_part(cache.path(), &part()).await?;
    Ok(std::fs::read(asset.path()).unwrap())
}

fn stored_blobs(store: &std::path::Path) -> usize {
    walk(&store.join("blobs"))
}

fn walk(dir: &std::path::Path) -> usize {
    std::fs::read_dir(dir).map_or(0, |entries| {
        entries
            .flatten()
            .map(|entry| {
                let path = entry.path();
                if path.is_dir() {
                    walk(&path)
                } else {
                    1
                }
            })
            .sum()
    })
}

fn runtime() -> kernal_api::rt::tokio::runtime::Runtime {
    kernal_api::rt::tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .unwrap()
}

#[test]
fn second_download_is_served_from_the_store() {
    runtime().block_on(async {
        let (upstream, count) = spawn_upstream(BODY, Duration::ZERO).await;
        let (mirror, stats, store) = start_proxy(&upstream).await;
        let _env = MirrorEnv::set(&mirror, true);
        let first = client_download().await.expect("first download");
        let second = client_download().await.expect("second download");
        assert_eq!(first, BODY);
        assert_eq!(first, second, "identical bytes");
        assert_eq!(count.load(Ordering::SeqCst), 1, "one upstream fetch");
        assert_eq!(stats.hits.load(Ordering::SeqCst), 1);
        assert_eq!(stored_blobs(store.path()), 1);
    });
}

#[test]
fn concurrent_misses_share_one_upstream_fetch() {
    runtime().block_on(async {
        let (upstream, count) = spawn_upstream(BODY, Duration::from_millis(300)).await;
        let (mirror, _stats, _store) = start_proxy(&upstream).await;
        let _env = MirrorEnv::set(&mirror, true);
        let (a, b, c, d) = kernal_api::rt::tokio::join!(
            client_download(),
            client_download(),
            client_download(),
            client_download()
        );
        for bytes in [a, b, c, d] {
            assert_eq!(bytes.expect("coalesced download"), BODY);
        }
        assert_eq!(count.load(Ordering::SeqCst), 1, "misses coalesced");
    });
}

#[test]
fn corrupt_upstream_is_rejected_and_not_stored() {
    runtime().block_on(async {
        let (upstream, count) = spawn_upstream(b"tampered bytes!\n", Duration::ZERO).await;
        let (mirror, stats, store) = start_proxy(&upstream).await;
        let _env = MirrorEnv::set(&mirror, true);
        assert!(client_download().await.is_err(), "tampered bytes refused");
        assert!(stats.verify_failed.load(Ordering::SeqCst) >= 1);
        assert_eq!(stored_blobs(store.path()), 0, "nothing stored");
        let fetches = count.load(Ordering::SeqCst);
        assert!(client_download().await.is_err());
        assert!(
            count.load(Ordering::SeqCst) > fetches,
            "a rejected object is never served from the store"
        );
    });
}
