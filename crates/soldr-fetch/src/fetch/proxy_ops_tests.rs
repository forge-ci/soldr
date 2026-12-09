//! forge-ci/soldr#4316 slice 2: routes, the URL -> digest index, per-route
//! verifiers and mutable-index revalidation, through a real `soldr proxy`
//! over a loopback upstream that counts requests per path.

use kernal_api::rt::tokio;
use std::collections::HashMap;
use std::sync::atomic::Ordering;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use kernal_api::rt::tokio::io::{AsyncReadExt, AsyncWriteExt};
use kernal_api::rt::tokio::net::{TcpListener, TcpStream};

use crate::fetch::proxy::routes::{Mode, Route, Routes, Verifier};
use crate::fetch::proxy::store::{self, sha256_hex};
use crate::fetch::proxy::{Proxy, ProxyStats};

const HOST_PATH: &str = "/github.com/forge-ci/proxy-fixture/";

pub(super) type Reply = (u16, Vec<(&'static str, String)>, Vec<u8>);
pub(super) type Handler = Arc<dyn Fn(&str, &str) -> Reply + Send + Sync>;

/// A fake origin: `handler(path, request_head)`; counts requests per path.
pub(super) async fn spawn_upstream(
    handler: Handler,
) -> (String, Arc<Mutex<HashMap<String, usize>>>) {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let base = format!("http://{}", listener.local_addr().unwrap());
    let counts = Arc::new(Mutex::new(HashMap::new()));
    let seen = Arc::clone(&counts);
    tokio::spawn(async move {
        while let Ok((mut socket, _)) = listener.accept().await {
            let handler = Arc::clone(&handler);
            let seen = Arc::clone(&seen);
            tokio::spawn(async move {
                let head = read_head(&mut socket).await;
                let path = head.split(' ').nth(1).unwrap_or_default().to_owned();
                *seen.lock().unwrap().entry(path.clone()).or_insert(0) += 1;
                let (status, headers, body) = handler(&path, &head.to_ascii_lowercase());
                let mut out = format!(
                    "HTTP/1.1 {status} X\r\nContent-Length: {}\r\nConnection: close\r\n",
                    body.len()
                );
                for (name, value) in headers {
                    out.push_str(&format!("{name}: {value}\r\n"));
                }
                out.push_str("\r\n");
                let _ = socket.write_all(out.as_bytes()).await;
                let _ = socket.write_all(&body).await;
                let _ = socket.shutdown().await;
            });
        }
    });
    (base, counts)
}

async fn read_head(socket: &mut TcpStream) -> String {
    let mut request = Vec::new();
    let mut chunk = [0u8; 2048];
    while !request.windows(4).any(|window| window == b"\r\n\r\n") {
        match socket.read(&mut chunk).await {
            Ok(0) | Err(_) => break,
            Ok(read) => request.extend_from_slice(&chunk[..read]),
        }
    }
    String::from_utf8_lossy(&request).into_owned()
}

fn route(mode: Mode, verifier: Verifier, ttl_secs: u64) -> Routes {
    Routes {
        routes: vec![Route {
            prefix: "github.com/forge-ci/proxy-fixture/".to_owned(),
            mode,
            verifier,
            ttl_secs,
            ..Route::default()
        }],
        ..Routes::default()
    }
}

async fn start(
    upstream: &str,
    routes: Routes,
) -> (String, Arc<ProxyStats>, kernal_api::fs::TemporaryDirectory) {
    let dir = kernal_api::fs::TemporaryDirectory::new().unwrap();
    let proxy = Proxy::bind_with_routes(
        "127.0.0.1:0".parse().unwrap(),
        dir.path().to_path_buf(),
        Some(upstream.to_owned()),
        routes,
    )
    .await
    .unwrap();
    let addr = proxy.local_addr().unwrap().to_string();
    let stats = proxy.stats();
    tokio::spawn(proxy.serve());
    (addr, stats, dir)
}

/// GET `/<host>/<path>` from the proxy; returns `(status, body)`.
async fn get(proxy: &str, name: &str, digest: Option<&str>) -> (u16, Vec<u8>) {
    let mut socket = TcpStream::connect(proxy).await.unwrap();
    let extra = digest.map_or(String::new(), |d| format!("x-soldr-sha256: {d}\r\n"));
    let request = format!("GET {HOST_PATH}{name} HTTP/1.1\r\nHost: p\r\n{extra}\r\n");
    socket.write_all(request.as_bytes()).await.unwrap();
    let mut response = Vec::new();
    socket.read_to_end(&mut response).await.unwrap();
    let split = response
        .windows(4)
        .position(|window| window == b"\r\n\r\n")
        .expect("response head");
    let head = String::from_utf8_lossy(&response[..split]).into_owned();
    let status = head.split(' ').nth(1).unwrap().parse().unwrap();
    (status, response[split + 4..].to_vec())
}

fn count(counts: &Mutex<HashMap<String, usize>>, name: &str) -> usize {
    let key = format!("{HOST_PATH}{name}");
    counts.lock().unwrap().get(&key).copied().unwrap_or(0)
}

pub(super) fn runtime() -> tokio::runtime::Runtime {
    tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .unwrap()
}

fn fixed(body: &'static [u8]) -> Handler {
    Arc::new(move |_, _| (200, vec![], body.to_vec()))
}

#[test]
fn digestless_request_is_served_from_index_after_verified_fetch() {
    runtime().block_on(async {
        const BODY: &[u8] = b"indexed object\n";
        let (upstream, counts) = spawn_upstream(fixed(BODY)).await;
        let (proxy, stats, dir) = start(&upstream, route(Mode::Immutable, Verifier::None, 0)).await;
        let digest = sha256_hex(BODY);
        assert_eq!(
            get(&proxy, "a.bin", Some(&digest)).await,
            (200, BODY.to_vec())
        );
        assert_eq!(get(&proxy, "a.bin", None).await, (200, BODY.to_vec()));
        assert_eq!(count(&counts, "a.bin"), 1, "served from the store");
        assert_eq!(stats.index_hits.load(Ordering::SeqCst), 1);
        assert_eq!(store::stats(dir.path()).index_entries, 1);
        // An unrecorded URL with no verifier is never stored.
        get(&proxy, "b.bin", None).await;
        get(&proxy, "b.bin", None).await;
        assert_eq!(count(&counts, "b.bin"), 2);
    });
}

#[test]
fn mutable_route_never_uses_the_index() {
    runtime().block_on(async {
        const BODY: &[u8] = b"index body\n";
        let (upstream, counts) = spawn_upstream(fixed(BODY)).await;
        let (proxy, _stats, dir) = start(&upstream, route(Mode::Mutable, Verifier::None, 0)).await;
        get(&proxy, "a.bin", Some(&sha256_hex(BODY))).await;
        assert_eq!(
            store::stats(dir.path()).index_entries,
            0,
            "no index on mutable routes"
        );
        get(&proxy, "a.bin", None).await;
        assert_eq!(count(&counts, "a.bin"), 2);
    });
}

#[test]
fn sidecar_route_verifies_and_stores_digestless_downloads() {
    runtime().block_on(async {
        const BODY: &[u8] = b"rust-std component\n";
        let good = format!("{}  a.tar.xz\n", sha256_hex(BODY));
        let handler: Handler = Arc::new(move |path, _| {
            if path.ends_with("good.tar.xz.sha256") {
                (200, vec![], good.clone().into_bytes())
            } else if path.ends_with("bad.tar.xz.sha256") {
                (
                    200,
                    vec![],
                    format!("{}\n", sha256_hex(b"other")).into_bytes(),
                )
            } else {
                (200, vec![], BODY.to_vec())
            }
        });
        let (upstream, counts) = spawn_upstream(handler).await;
        let (proxy, stats, dir) = start(
            &upstream,
            route(Mode::Immutable, Verifier::Sha256Sidecar, 0),
        )
        .await;
        assert_eq!(get(&proxy, "good.tar.xz", None).await, (200, BODY.to_vec()));
        assert_eq!(get(&proxy, "good.tar.xz", None).await, (200, BODY.to_vec()));
        assert_eq!(count(&counts, "good.tar.xz"), 1, "second request is a hit");
        assert_eq!(
            count(&counts, "good.tar.xz.sha256"),
            1,
            "index skips the sidecar"
        );
        assert_eq!(get(&proxy, "bad.tar.xz", None).await.0, 502);
        assert_eq!(stats.verify_failed.load(Ordering::SeqCst), 1);
        assert_eq!(store::stats(dir.path()).blobs, 1, "mismatch not stored");
    });
}

#[test]
fn digest_in_path_route_verifies_against_the_path() {
    runtime().block_on(async {
        const BODY: &[u8] = b"layer bytes\n";
        let (upstream, counts) = spawn_upstream(fixed(BODY)).await;
        let (proxy, _stats, dir) =
            start(&upstream, route(Mode::Immutable, Verifier::DigestInPath, 0)).await;
        let good = format!("blobs/sha256:{}", sha256_hex(BODY));
        assert_eq!(get(&proxy, &good, None).await, (200, BODY.to_vec()));
        assert_eq!(get(&proxy, &good, None).await, (200, BODY.to_vec()));
        assert_eq!(count(&counts, &good), 1);
        let bad = format!("blobs/sha256:{}", sha256_hex(b"different"));
        assert_eq!(get(&proxy, &bad, None).await.0, 502);
        assert_eq!(store::stats(dir.path()).blobs, 1);
    });
}

/// Body `v<N>` where N counts upstream requests.
fn versioned() -> Handler {
    let version = Arc::new(std::sync::atomic::AtomicUsize::new(0));
    Arc::new(move |_, _| {
        let n = version.fetch_add(1, Ordering::SeqCst) + 1;
        (200, vec![], format!("v{n}").into_bytes())
    })
}

#[test]
fn mutable_index_is_refetched_after_its_ttl() {
    runtime().block_on(async {
        let (upstream, counts) = spawn_upstream(versioned()).await;
        let (proxy, stats, _dir) = start(&upstream, route(Mode::Mutable, Verifier::None, 1)).await;
        assert_eq!(get(&proxy, "index.json", None).await.1, b"v1");
        assert_eq!(
            get(&proxy, "index.json", None).await.1,
            b"v1",
            "fresh within TTL"
        );
        assert_eq!(count(&counts, "index.json"), 1);
        assert_eq!(stats.mutable_hits.load(Ordering::SeqCst), 1);
        tokio::time::sleep(Duration::from_millis(1200)).await;
        assert_eq!(
            get(&proxy, "index.json", None).await.1,
            b"v2",
            "stale past TTL"
        );
        assert_eq!(count(&counts, "index.json"), 2);
    });
}

#[test]
fn mutable_index_revalidates_with_etag() {
    runtime().block_on(async {
        let handler: Handler = Arc::new(|_, head| {
            if head.contains("if-none-match: \"e1\"") {
                (304, vec![("etag", "\"e1\"".to_owned())], Vec::new())
            } else {
                (
                    200,
                    vec![("etag", "\"e1\"".to_owned())],
                    b"manifest".to_vec(),
                )
            }
        });
        let (upstream, counts) = spawn_upstream(handler).await;
        let (proxy, stats, _dir) = start(&upstream, route(Mode::Mutable, Verifier::None, 0)).await;
        assert_eq!(
            get(&proxy, "channel.toml", None).await,
            (200, b"manifest".to_vec())
        );
        assert_eq!(
            get(&proxy, "channel.toml", None).await,
            (200, b"manifest".to_vec())
        );
        assert_eq!(
            count(&counts, "channel.toml"),
            2,
            "TTL 0 always revalidates"
        );
        assert_eq!(stats.revalidations.load(Ordering::SeqCst), 1);
        assert_eq!(
            stats.mutable_hits.load(Ordering::SeqCst),
            1,
            "304 served from store"
        );
    });
}

#[test]
fn proxy_quota_evicts_lru_in_affected_tier_and_warns_without_failing_requests() {
    runtime().block_on(async {
        use crate::fetch::proxy::{policy, quota};

        let config = kernal_api::fs::TemporaryDirectory::new().unwrap();
        let file = config.path().join("policy.yaml");
        std::fs::write(
            &file,
            r"
url_cache:
  version: 1
  tiers:
    downloads: {max_bytes: 8}
    index: {max_bytes: 100}
  routes:
    index: {prefix: github.com/forge-ci/proxy-fixture/index, mode: mutable, tier: index}
    downloads: {prefix: github.com/forge-ci/proxy-fixture/, mode: immutable, tier: downloads}
",
        )
        .unwrap();
        let routes = Routes::load(Some(&file), config.path()).unwrap();
        let quotas = routes.quotas.clone();
        let (upstream, _) = spawn_upstream(Arc::new(|path, _| {
            (
                200,
                vec![],
                path.rsplit('/').next().unwrap().as_bytes().to_vec(),
            )
        }))
        .await;
        let (proxy, _, dir) = start(&upstream, routes).await;
        let downloads = policy::tier_store(dir.path(), Some("downloads"));
        let index = policy::tier_store(dir.path(), Some("index"));
        assert_eq!(get(&proxy, "index", None).await, (200, b"index".to_vec()));
        for name in ["aaaa", "bbbb", "cccc"] {
            assert_eq!(
                get(&proxy, name, Some(&sha256_hex(name.as_bytes()))).await,
                (200, name.as_bytes().to_vec())
            );
        }
        let oldest = sha256_hex(b"bbbb");
        std::fs::File::options()
            .write(true)
            .open(store::blob_path(&downloads, &oldest))
            .unwrap()
            .set_modified(std::time::UNIX_EPOCH + Duration::from_secs(1))
            .unwrap();

        let lease = quota::lease(&downloads).await.unwrap();
        let report = quota::gc(dir.path(), &quotas).unwrap();
        assert!(report.busy);
        assert!(report.evicted.is_empty());
        assert!(store::blob_path(&downloads, &oldest).is_file());
        drop(lease);

        let report = quota::gc(dir.path(), &quotas).unwrap();
        assert_eq!(report.evicted, [oldest]);
        assert_eq!(report.kept_bytes, 13);
        assert_eq!(store::stats(&index).mutable_files, 2);

        let oversized = b"too-large";
        assert_eq!(
            get(&proxy, "too-large", Some(&sha256_hex(oversized))).await,
            (200, oversized.to_vec())
        );
    });
}
