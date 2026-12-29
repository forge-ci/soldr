use std::sync::atomic::AtomicU64;

use super::*;

#[path = "actions_cache_v4_tests.rs"]
mod actions_cache_v4_tests;

const PR_ONE: &str = "refs/pull/1/merge";
const PR_TWO: &str = "refs/pull/2/merge";
const MAIN: &str = "refs/heads/main";
const BASE: &str = "refs/heads/base";
const VERSION: &str = "v1";
const LARGE_ARCHIVE: usize = 25 << 20;
const LARGE_BLOCKS: u64 = (LARGE_ARCHIVE as u64).div_ceil(8 << 20);

struct Fixture {
    store: kernal_api::fs::TemporaryDirectory,
    address: SocketAddr,
    upstream: Arc<AtomicU64>,
    archive_gets: Arc<AtomicU64>,
    stats: Arc<ProxyStats>,
}

fn injected_block_error_status(head: &Head, start: u64, flaky_503: &AtomicU64) -> Option<u16> {
    if head.method != "GET" {
        return None;
    }
    if head.target.contains("versionid=large-broken") {
        return Some(412);
    }
    if start != 8 << 20 {
        return None;
    }
    if head.target.contains("versionid=large-etag-changed") {
        return Some(412);
    }
    if head.target.contains("versionid=large-block1-503")
        || (head.target.contains("versionid=large-flaky")
            && flaky_503.fetch_add(1, Ordering::Relaxed) == 0)
    {
        return Some(503);
    }
    None
}

async fn write_fixture_archive_body(
    socket: &mut TcpStream,
    head: &Head,
    start: u64,
    size: u64,
    large: bool,
    flaky_truncated: &AtomicU64,
) {
    if head.target.contains("versionid=large-flaky")
        && start == 16 << 20
        && flaky_truncated.fetch_add(1, Ordering::Relaxed) == 0
    {
        socket.write_all(&[7u8; 4096]).await.unwrap();
        return;
    }
    if large {
        let block = vec![7u8; 1 << 20];
        let mut remaining = size as usize;
        while remaining > 0 {
            let count = remaining.min(block.len());
            socket.write_all(&block[..count]).await.unwrap();
            remaining -= count;
        }
    } else if head.target.contains("versionid=broken") {
        socket.write_all(b"bad").await.unwrap();
    } else {
        socket.write_all(b"archive").await.unwrap();
    }
}

async fn serve_fixture_archive(
    socket: &mut TcpStream,
    head: &Head,
    archive_reads: &AtomicU64,
    flaky_503: &AtomicU64,
    flaky_truncated: &AtomicU64,
) {
    assert!(head.header("authorization").is_none());
    let large = head.target.contains("versionid=large");
    let length = if large { LARGE_ARCHIVE } else { 7 };

    let (start, end, status) = match head.header("range") {
        Some(range) => {
            let (start, end) = blob::parse_range(range, length as u64).unwrap();
            (start, end, "206 Partial Content")
        }
        None => (0, length as u64 - 1, "200 OK"),
    };
    if let Some(error_status) = injected_block_error_status(head, start, flaky_503) {
        archive_reads.fetch_add(1, Ordering::Relaxed);
        respond_status(socket, error_status).await.unwrap();
        return;
    }
    let size = end - start + 1;
    let range = if status.starts_with("206") {
        format!("Content-Range: bytes {start}-{end}/{length}\r\n")
    } else {
        String::new()
    };
    let response = format!("HTTP/1.1 {status}\r\nContent-Length: {size}\r\n{range}ETag: \"v1\"\r\nConnection: close\r\n\r\n");
    socket.write_all(response.as_bytes()).await.unwrap();
    if head.method == "GET" {
        assert_eq!(head.header("if-match"), Some("\"v1\""));
        archive_reads.fetch_add(1, Ordering::Relaxed);
        write_fixture_archive_body(socket, head, start, size, large, flaky_truncated).await;
    } else {
        assert_eq!(head.method, "HEAD");
    }
    socket.shutdown().await.unwrap();
}

fn fixture_origin_entry(head: &Head, hit: u64) -> Value {
    let generation = if head.header("authorization") == Some("Bearer new-generation") {
        "v2"
    } else {
        "v1"
    };
    json!({
        "ok": true, "matchedKey": "existing",
        "signedDownloadUrl": format!("https://fixture.blob.core.windows.net/archive?versionid={generation}&sig={hit}")
    })
}

fn fixture_lookup_reply(head: &Head, lookup: &Value, hits: u64) -> Value {
    match lookup["key"].as_str() {
        Some(
            key @ ("broken" | "large-broken" | "large-flaky" | "large-etag-changed"
            | "large-block1-503" | "large"),
        ) => json!({
            "ok": true,
            "matchedKey": key,
            "signedDownloadUrl": format!("https://fixture.blob.core.windows.net/archive?versionid={key}&sig=fixture"),
        }),
        Some("existing") if head.header("authorization") != Some("Bearer denied") => {
            fixture_origin_entry(head, hits)
        }
        _ => json!({"ok": false, "origin": true}),
    }
}

impl Fixture {
    async fn start() -> Self {
        Self::start_with_hdd(false).await
    }

    async fn start_with_hdd(hdd: bool) -> Self {
        Self::start_with_shutdown(hdd, std::future::pending())
            .await
            .0
    }

    async fn start_with_shutdown(
        hdd: bool,
        shutdown: impl std::future::Future<Output = ()> + Send + 'static,
    ) -> (
        Self,
        kernal_api::rt::tokio::task::JoinHandle<io::Result<()>>,
    ) {
        let store = kernal_api::fs::TemporaryDirectory::new().unwrap();
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let origin = listener.local_addr().unwrap();
        let upstream = Arc::new(AtomicU64::new(0));
        let hits = Arc::clone(&upstream);
        let archive_gets = Arc::new(AtomicU64::new(0));
        let archive_reads = Arc::clone(&archive_gets);
        let flaky_503 = Arc::new(AtomicU64::new(0));
        let flaky_truncated = Arc::new(AtomicU64::new(0));
        kernal_api::rt::tokio::spawn(async move {
            loop {
                let (mut socket, _) = listener.accept().await.unwrap();
                let head = super::super::read_head(&mut socket).await.unwrap();
                if head.target.starts_with("/archive?") || head.target.starts_with("/archive.zip?")
                {
                    serve_fixture_archive(
                        &mut socket,
                        &head,
                        &archive_reads,
                        &flaky_503,
                        &flaky_truncated,
                    )
                    .await;
                    continue;
                }
                let body = blob::read_body(&mut socket, &head, 4096).await.unwrap();
                hits.fetch_add(1, Ordering::Relaxed);
                assert_eq!(head.header("content-type"), Some("application/json"));
                assert!(head.header("authorization").unwrap().starts_with("Bearer "));
                assert!(!body.is_empty());
                let lookup: Value = serde_json::from_slice(&body).unwrap();
                if lookup["key"] == "opaque" {
                    let bytes = br#"{"ok":true,"matchedKey":"opaque","signedDownloadUrl":"https://fixture.blob.core.windows.net/archive?sig=fixture"}"#;
                    socket.write_all(format!(
                        "HTTP/1.1 200 OK\r\nContent-Type: application/octet-stream\r\nContent-Length: {}\r\nConnection: close\r\n\r\n", bytes.len()
                    ).as_bytes()).await.unwrap();
                    socket.write_all(bytes).await.unwrap();
                    socket.shutdown().await.unwrap();
                    continue;
                }
                if head.target == ARTIFACT_LOOKUP {
                    if head.header("authorization") == Some("Bearer denied") {
                        respond_status(&mut socket, 403).await.unwrap();
                    } else {
                        send_json(&mut socket, json!({
                            "signed_url": "https://fixture.blob.core.windows.net/archive.zip?versionid=large&sig=fixture"
                        })).await.unwrap();
                    }
                    continue;
                }
                let reply = fixture_lookup_reply(&head, &lookup, hits.load(Ordering::Relaxed));
                send_json(&mut socket, reply).await.unwrap();
            }
        });
        fs::create_dir_all(store.path().join("actions-jobs")).unwrap();
        fs::write(
            store.path().join("actions-policy.json"),
            r#"{"enabled":true,"org_class":{"forge-ci":"house","other":"third_party"}}"#,
        )
        .unwrap();
        let mut routes = Routes::load(None, store.path()).unwrap();
        if hdd {
            routes.quotas.tiers.insert("hdd".into(), 1 << 20);
        }
        let proxy = Proxy::bind_with_routes(
            "127.0.0.1:0".parse().unwrap(),
            store.path().into(),
            Some(format!("http://{origin}")),
            routes,
        )
        .await
        .unwrap();
        let address = proxy.local_addr().unwrap();
        let stats = proxy.stats();
        let proxy_task = kernal_api::rt::tokio::spawn(proxy.serve_until(shutdown));
        (
            Self {
                store,
                address,
                upstream,
                archive_gets,
                stats,
            },
            proxy_task,
        )
    }

    fn job(&self, token: &str, repository: &str, reference: &str, read_refs: &[&str]) {
        fs::write(
            self.store
                .path()
                .join("actions-jobs")
                .join(store::sha256_hex(token.as_bytes())),
            json!({
                "repository": repository,
                "write_ref": reference,
                "allow_write": token != "readonly",
                "read_refs": read_refs,
                "expires_at": seconds() + 60,
                "public_url": format!("http://{}", self.address),
                "results_url": RESULTS,
                "blob_secret": store::sha256_hex(format!("{token}-blob").as_bytes())
            })
            .to_string(),
        )
        .unwrap();
    }

    async fn http(&self, method: &str, path: &str, headers: &str, body: &[u8]) -> (u16, Vec<u8>) {
        let target = path
            .strip_prefix(&format!("http://{}", self.address))
            .unwrap_or(path);
        let mut socket = TcpStream::connect(self.address).await.unwrap();
        socket
            .write_all(
                format!(
                    "{method} {target} HTTP/1.1\r\nHost: {}\r\nContent-Length: {}\r\n{headers}\r\n",
                    self.address,
                    body.len(),
                )
                .as_bytes(),
            )
            .await
            .unwrap();
        socket.write_all(body).await.unwrap();
        let mut response = Vec::new();
        socket.read_to_end(&mut response).await.unwrap();
        let split = response
            .windows(4)
            .position(|window| window == b"\r\n\r\n")
            .unwrap();
        let status = std::str::from_utf8(&response[..split])
            .unwrap()
            .split_ascii_whitespace()
            .nth(1)
            .unwrap()
            .parse()
            .unwrap();
        (status, response.split_off(split + 4))
    }

    async fn rpc(&self, token: &str, method: &str, request: Value) -> Value {
        let (status, body) = self
            .http(
                "POST",
                &format!("{TWIRP}{SERVICE}{method}"),
                &format!("Authorization: Bearer {token}\r\nContent-Type: application/json\r\n"),
                request.to_string().as_bytes(),
            )
            .await;
        assert_eq!(status, 200);
        serde_json::from_slice(&body).unwrap()
    }

    async fn save(&self, token: &str, key: &str, bytes: &[u8], blocked: bool) {
        let result = self
            .rpc(
                token,
                "CreateCacheEntry",
                json!({
                    "key": key,
                    "version": VERSION,
                    "ref": MAIN
                }),
            )
            .await;
        let url = result["signedUploadUrl"].as_str().unwrap();
        if blocked {
            let (first, second) = bytes.split_at(2);
            for (id, body) in [("YQ%3D%3D", first), ("Yg%3D%3D", second)] {
                let (status, _) = self
                    .http("PUT", &format!("{url}?comp=block&blockid={id}"), "", body)
                    .await;
                assert_eq!(status, 201);
            }
            let (status, _) = self.http("PUT", &format!("{url}?comp=blocklist"), "",
                br#"<?xml version="1.0"?><BlockList><Latest>YQ==</Latest><Latest>Yg==</Latest></BlockList>"#,
            ).await;
            assert_eq!(status, 201);
        } else {
            let (status, _) = self
                .http("PUT", url, "x-ms-blob-type: BlockBlob\r\n", bytes)
                .await;
            assert_eq!(status, 201);
        }
        let result = self
            .rpc(
                token,
                "FinalizeCacheEntryUpload",
                json!({
                    "key": key,
                    "version": VERSION,
                    "sizeBytes": bytes.len().to_string(),
                    "ref": MAIN
                }),
            )
            .await;
        assert_eq!(result["ok"], true);
    }

    async fn restore(&self, token: &str, key: &str, version: &str, prefixes: &[&str]) -> Value {
        self.rpc(
            token,
            "GetCacheEntryDownloadURL",
            json!({
                "key": key,
                "version": version,
                "restoreKeys": prefixes
            }),
        )
        .await
    }
}

#[kernal_api::rt::tokio::test(crate = "kernal_api::rt::tokio")]
async fn cache_v2_save_restore_uses_zero_upstream_requests() {
    let fixture = Fixture::start().await;
    fixture.job("one", "forge-ci/soldr", PR_ONE, &[BASE, MAIN]);
    fixture.job("later", "forge-ci/soldr", PR_ONE, &[BASE, MAIN]);
    fixture.save("one", "cache", b"archive", true).await;
    let result = fixture.restore("later", "cache", VERSION, &[]).await;
    assert_eq!(result["matchedKey"], "cache");
    let url = result["signedDownloadUrl"].as_str().unwrap();
    assert_eq!(fixture.http("HEAD", url, "", b"").await, (200, vec![]));
    assert_eq!(
        fixture.http("GET", url, "", b"").await,
        (200, b"archive".to_vec())
    );
    assert_eq!(
        fixture
            .http("GET", url, "x-ms-range: bytes=2-4\r\n", b"")
            .await,
        (206, b"chi".to_vec())
    );
    assert_eq!(fixture.upstream.load(Ordering::Relaxed), 0);
}

#[kernal_api::rt::tokio::test(crate = "kernal_api::rt::tokio")]
async fn graceful_shutdown_persists_actions_upload_and_stats() {
    let (shutdown, stop) = kernal_api::rt::tokio::sync::oneshot::channel();
    let (fixture, proxy_task) = Fixture::start_with_shutdown(false, async {
        stop.await.unwrap();
    })
    .await;
    fixture.job("writer", "forge-ci/soldr", PR_ONE, &[BASE, MAIN]);
    fixture.save("writer", "cache", b"archive", true).await;

    shutdown.send(()).unwrap();
    proxy_task.await.unwrap().unwrap();

    let digest = store::sha256_hex(b"archive");
    let store = fixture.store.path();
    assert_eq!(
        fs::read(store::actions_blob_path(store, &digest)).unwrap(),
        b"archive"
    );
    let stats = fs::read(store.join("stats.json")).unwrap();
    assert!(serde_json::from_slice::<Value>(&stats).unwrap().is_object());
    assert!(TcpStream::connect(fixture.address).await.is_err());
}

#[kernal_api::rt::tokio::test(crate = "kernal_api::rt::tokio")]
async fn cache_v2_ref_repository_and_tenant_isolation() {
    let fixture = Fixture::start().await;
    fixture.job("one", "forge-ci/soldr", PR_ONE, &[BASE, MAIN]);
    fixture.job("two", "forge-ci/soldr", PR_TWO, &[BASE, MAIN, PR_ONE]);
    fixture.job("main", "forge-ci/soldr", MAIN, &[]);
    fixture.job("base", "forge-ci/soldr", BASE, &[MAIN]);
    fixture.job("readonly", "forge-ci/soldr", MAIN, &[]);
    fixture.job("other_repo", "forge-ci/other", PR_ONE, &[MAIN]);
    fixture.job("third_party", "other/project", PR_ONE, &[MAIN]);
    fixture.save("one", "pr", b"pr", false).await;
    for token in ["two", "main", "base", "other_repo", "third_party"] {
        assert_eq!(
            fixture.restore(token, "pr", VERSION, &[]).await["origin"],
            true
        );
    }
    assert_eq!(
        fixture
            .rpc(
                "third_party",
                "CreateCacheEntry",
                json!({"key":"cache","version":VERSION})
            )
            .await["origin"],
        true
    );
    let result = fixture
        .rpc(
            "readonly",
            "CreateCacheEntry",
            json!({"key":"cache","version":VERSION}),
        )
        .await;
    assert_eq!(result, json!({"ok":false}));
    for (source, key) in [("main", "default"), ("base", "base")] {
        fixture.save(source, key, key.as_bytes(), false).await;
        assert_eq!(
            fixture.restore("one", key, VERSION, &[]).await["matchedKey"],
            key
        );
    }
}

#[kernal_api::rt::tokio::test(crate = "kernal_api::rt::tokio")]
async fn cache_v2_restore_keys_use_order_and_version() {
    let fixture = Fixture::start().await;
    fixture.job("one", "forge-ci/soldr", PR_ONE, &[BASE, MAIN]);
    fixture.save("one", "first-suffix", b"first", false).await;
    fixture.save("one", "second-suffix", b"second", false).await;
    assert_eq!(
        fixture
            .restore("one", "first-", VERSION, &["second-"])
            .await["matchedKey"],
        "first-suffix"
    );
    let keys = ["unknown-", "second-", "first-"];
    assert_eq!(
        fixture.restore("one", "missing", VERSION, &keys).await["matchedKey"],
        "second-suffix"
    );
    assert_eq!(
        fixture
            .restore("one", "missing", "other-version", &keys)
            .await["origin"],
        true
    );
}

#[kernal_api::rt::tokio::test(crate = "kernal_api::rt::tokio")]
async fn cache_v2_unavailable_store_and_non_cache_twirp_relay() {
    let fixture = Fixture::start().await;
    fixture.job("one", "forge-ci/soldr", PR_ONE, &[BASE, MAIN]);
    fixture.save("one", "cache", b"data", false).await;
    fs::rename(
        fixture.store.path().join("actions-blobs"),
        fixture.store.path().join("offline"),
    )
    .unwrap();
    assert_eq!(
        fixture.restore("one", "cache", VERSION, &[]).await["origin"],
        true
    );
    fs::remove_file(fixture.store.path().join("quota.lock")).unwrap();
    fs::create_dir_all(fixture.store.path().join("quota.lock")).unwrap();
    assert_eq!(
        fixture
            .rpc(
                "one",
                "CreateCacheEntry",
                json!({"key":"new","version":VERSION})
            )
            .await["origin"],
        true
    );
    let (status, body) = fixture
        .http(
            "POST",
            "/twirp/github.actions.results.api.v1.ArtifactService/CreateArtifact",
            "Authorization: Bearer one\r\nContent-Type: application/json\r\n",
            br#"{"artifact":"example"}"#,
        )
        .await;
    assert_eq!(status, 200);
    assert_eq!(
        serde_json::from_slice::<Value>(&body).unwrap()["origin"],
        true
    );
    assert_eq!(fixture.upstream.load(Ordering::Relaxed), 3);
}

#[kernal_api::rt::tokio::test(crate = "kernal_api::rt::tokio")]
async fn cache_v2_readthrough_reuses_archive_but_rechecks_upstream_grant() {
    let fixture = Fixture::start().await;
    for token in ["first", "second", "denied"] {
        fixture.job(token, "forge-ci/soldr", MAIN, &[]);
    }
    let (first, second) = kernal_api::rt::tokio::join!(
        fixture.restore("first", "existing", VERSION, &[]),
        fixture.restore("second", "existing", VERSION, &[]),
    );
    let report = store::gc(fixture.store.path(), 0).unwrap();
    assert_eq!(report.kept_bytes, 7);
    for result in [first, second] {
        let url = result["signedDownloadUrl"].as_str().unwrap();
        assert!(url.starts_with(&format!("http://{}", fixture.address)));
        let (status, body) = fixture.http("GET", url, "", b"").await;
        assert_eq!((status, body.as_slice()), (200, b"archive".as_slice()));
    }
    assert_eq!(
        fixture.restore("denied", "existing", VERSION, &[]).await["ok"],
        false
    );
    assert_eq!(fixture.upstream.load(Ordering::Relaxed), 3);
    assert_eq!(fixture.archive_gets.load(Ordering::Relaxed), 1);
    assert_eq!(
        fixture
            .stats
            .actions_archive_upstream_gets
            .load(Ordering::Relaxed),
        1
    );
    let stats = fixture.stats.route_bytes(origin::ROUTE);
    assert_eq!((stats.hits, stats.misses, stats.upstream), (1, 1, 7));
}

#[kernal_api::rt::tokio::test(crate = "kernal_api::rt::tokio")]
async fn cache_v2_truncated_readthrough_preserves_origin_and_never_publishes() {
    let fixture = Fixture::start().await;
    fixture.job("first", "forge-ci/soldr", MAIN, &[]);
    let reply = fixture.restore("first", "broken", VERSION, &[]).await;
    assert_eq!(
        reply["signedDownloadUrl"],
        "https://fixture.blob.core.windows.net/archive?versionid=broken&sig=fixture"
    );
    assert!(!fixture.store.path().join("actions-origin").exists());
    assert_eq!(fixture.archive_gets.load(Ordering::Relaxed), 1);
    assert_eq!(
        fixture
            .stats
            .actions_archive_upstream_gets
            .load(Ordering::Relaxed),
        1
    );
}

#[kernal_api::rt::tokio::test(crate = "kernal_api::rt::tokio")]
async fn cache_v2_readthrough_serves_multiple_ranges_from_large_archive() {
    let fixture = Fixture::start().await;
    fixture.job("first", "forge-ci/soldr", MAIN, &[]);
    fixture.job("second", "forge-ci/soldr", MAIN, &[]);
    let cold = fixture.restore("first", "large", VERSION, &[]).await;
    let url = cold["signedDownloadUrl"].as_str().unwrap();
    assert!(url.contains("/origin/"));
    assert_eq!(fixture.archive_gets.load(Ordering::Relaxed), 0);

    // Request the tail first. It must be delivered, but the full archive is not yet published.
    let split = LARGE_ARCHIVE - (1 << 20);
    let tail = format!("x-ms-range: bytes={split}-\r\n");
    let (status, data) = fixture.http("GET", url, &tail, b"").await;
    assert_eq!(status, 206);
    assert_eq!(data.len(), 1 << 20);
    assert!(data.iter().all(|byte| *byte == 7));
    assert!(!fixture.store.path().join("actions-origin").exists());

    let prefix = format!("Range: bytes=0-{}\r\n", split - 1);
    let (status, data) = fixture.http("GET", url, &prefix, b"").await;
    assert_eq!(status, 206);
    assert_eq!(data.len(), split);
    assert!(data.iter().all(|byte| *byte == 7));
    assert_eq!(fixture.archive_gets.load(Ordering::Relaxed), LARGE_BLOCKS);
    assert_eq!(
        fixture.stats.route_bytes(origin::ROUTE).upstream,
        LARGE_ARCHIVE as u64
    );

    let warm = fixture.restore("second", "large", VERSION, &[]).await;
    let url = warm["signedDownloadUrl"].as_str().unwrap();
    assert!(url.contains("/get/"));
    let (status, bytes) = fixture.http("GET", url, "Range: bytes=0-3\r\n", b"").await;
    assert_eq!((status, bytes.as_slice()), (206, &[7; 4][..]));
    assert_eq!(fixture.archive_gets.load(Ordering::Relaxed), LARGE_BLOCKS);
    assert_eq!(
        fixture
            .stats
            .actions_archive_upstream_gets
            .load(Ordering::Relaxed),
        LARGE_BLOCKS
    );
    fixture.stats.persist(fixture.store.path()).unwrap();
    let snapshot: Value =
        serde_json::from_slice(&fs::read(fixture.store.path().join("stats.json")).unwrap())
            .unwrap();
    assert_eq!(snapshot["actions_archive_upstream_gets"], LARGE_BLOCKS);
}

#[kernal_api::rt::tokio::test(crate = "kernal_api::rt::tokio")]
async fn cache_v2_large_archive_falls_back_before_delivering_any_local_ranges() {
    let fixture = Fixture::start().await;
    fixture.job("first", "forge-ci/soldr", MAIN, &[]);
    let reply = fixture.restore("first", "large-broken", VERSION, &[]).await;
    let url = reply["signedDownloadUrl"].as_str().unwrap();
    assert!(url.contains("/origin/"));
    for range in ["Range: bytes=0-3\r\n", "Range: bytes=4-7\r\n"] {
        let (status, bytes) = fixture.http("GET", url, range, b"").await;
        assert_eq!((status, bytes.as_slice()), (307, b"".as_slice()));
    }
    assert_eq!(fixture.archive_gets.load(Ordering::Relaxed), 1);
    assert!(!fixture.store.path().join("actions-origin").exists());
}

#[kernal_api::rt::tokio::test(crate = "kernal_api::rt::tokio")]
async fn cache_v2_large_archive_retries_transient_503_and_truncated_block_mid_stream() {
    let fixture = Fixture::start().await;
    fixture.job("first", "forge-ci/soldr", MAIN, &[]);
    fixture.job("second", "forge-ci/soldr", MAIN, &[]);
    let cold = fixture.restore("first", "large-flaky", VERSION, &[]).await;
    let url = cold["signedDownloadUrl"].as_str().unwrap();
    assert!(url.contains("/origin/"));

    let (status, data) = fixture.http("GET", url, "", b"").await;
    assert_eq!(status, 200);
    assert_eq!(data.len(), LARGE_ARCHIVE);
    assert!(data.iter().all(|byte| *byte == 7));
    drop(data);

    // LARGE_BLOCKS + 1 retry for HTTP 503 on block 1 + 1 retry for truncated body on block 2.
    assert_eq!(
        fixture.archive_gets.load(Ordering::Relaxed),
        LARGE_BLOCKS + 2
    );
    assert_eq!(
        fixture
            .stats
            .actions_archive_block_retries
            .load(Ordering::Relaxed),
        2
    );
    assert_eq!(
        fixture
            .stats
            .actions_archive_block_failures
            .load(Ordering::Relaxed),
        0
    );
    fixture.stats.persist(fixture.store.path()).unwrap();
    let snapshot: Value =
        serde_json::from_slice(&fs::read(fixture.store.path().join("stats.json")).unwrap())
            .unwrap();
    assert_eq!(snapshot["actions_archive_block_retries"], 2);
    assert_eq!(snapshot["actions_archive_block_failures"], 0);

    // Completed archive is published and served locally without more origin GETs.
    let warm = fixture.restore("second", "large-flaky", VERSION, &[]).await;
    let warm_url = warm["signedDownloadUrl"].as_str().unwrap();
    assert!(warm_url.contains("/get/"));
    let (status, bytes) = fixture
        .http("GET", warm_url, "Range: bytes=0-3\r\n", b"")
        .await;
    assert_eq!((status, bytes.as_slice()), (206, &[7; 4][..]));
    assert_eq!(
        fixture.archive_gets.load(Ordering::Relaxed),
        LARGE_BLOCKS + 2
    );
}

#[kernal_api::rt::tokio::test(crate = "kernal_api::rt::tokio")]
async fn cache_v2_large_archive_generation_mismatch_mid_stream_fails_fast_and_counts_failure() {
    let fixture = Fixture::start().await;
    fixture.job("first", "forge-ci/soldr", MAIN, &[]);
    let cold = fixture
        .restore("first", "large-etag-changed", VERSION, &[])
        .await;
    let url = cold["signedDownloadUrl"].as_str().unwrap();
    assert!(url.contains("/origin/"));

    // Block 0 succeeds (8 MiB sent), block 1 returns HTTP 412 -> fail fast without retry.
    let (status, data) = fixture.http("GET", url, "", b"").await;
    assert_eq!(status, 200);
    assert_eq!(data.len(), 8 << 20);
    assert_eq!(fixture.archive_gets.load(Ordering::Relaxed), 2);
    assert_eq!(
        fixture
            .stats
            .actions_archive_block_retries
            .load(Ordering::Relaxed),
        0
    );
    assert_eq!(
        fixture
            .stats
            .actions_archive_block_failures
            .load(Ordering::Relaxed),
        1
    );
    assert!(!fixture.store.path().join("actions-origin").exists());
}

#[kernal_api::rt::tokio::test(crate = "kernal_api::rt::tokio")]
async fn cache_v2_large_archive_persistent_block_failure_retries_bounded_and_counts_failure() {
    let fixture = Fixture::start().await;
    fixture.job("first", "forge-ci/soldr", MAIN, &[]);
    let cold = fixture
        .restore("first", "large-block1-503", VERSION, &[])
        .await;
    let url = cold["signedDownloadUrl"].as_str().unwrap();
    assert!(url.contains("/origin/"));

    // Block 0 succeeds (8 MiB sent), block 1 returns HTTP 503 on every attempt (3 tries).
    let (status, data) = fixture.http("GET", url, "", b"").await;
    assert_eq!(status, 200);
    assert_eq!(data.len(), 8 << 20);
    assert_eq!(fixture.archive_gets.load(Ordering::Relaxed), 4);
    assert_eq!(
        fixture
            .stats
            .actions_archive_block_retries
            .load(Ordering::Relaxed),
        2
    );
    assert_eq!(
        fixture
            .stats
            .actions_archive_block_failures
            .load(Ordering::Relaxed),
        1
    );
    assert!(!fixture.store.path().join("actions-origin").exists());
}

#[kernal_api::rt::tokio::test(crate = "kernal_api::rt::tokio")]
async fn cache_v2_opaque_upstream_restore_is_relayed_without_rewriting_its_url() {
    let fixture = Fixture::start().await;
    fixture.job("first", "forge-ci/soldr", MAIN, &[]);
    let reply = fixture.restore("first", "opaque", VERSION, &[]).await;
    assert_eq!(
        reply["signedDownloadUrl"],
        "https://fixture.blob.core.windows.net/archive?sig=fixture"
    );
    assert_eq!(fixture.archive_gets.load(Ordering::Relaxed), 0);
}

#[kernal_api::rt::tokio::test(crate = "kernal_api::rt::tokio")]
async fn registered_restore_keeps_streaming_when_delegated_mode_is_configured() {
    let fixture = Fixture::start().await;
    fixture.job("one", "forge-ci/soldr", MAIN, &[]);
    fs::write(
        fixture.store.path().join("actions-delegated.json"),
        json!({"results_origin": RESULTS, "public_origin": format!("http://{}", fixture.address)})
            .to_string(),
    )
    .unwrap();
    let response = fixture.restore("one", "large", VERSION, &[]).await;
    let url = response["signedDownloadUrl"].as_str().unwrap();
    assert!(url.contains("/origin/"));
    let (status, data) = fixture.http("GET", url, "Range: bytes=0-3\r\n", b"").await;
    assert_eq!((status, data.as_slice()), (206, &[7; 4][..]));
    assert_eq!(fixture.upstream.load(Ordering::Relaxed), 1);
}

struct DelegatedFixture {
    proxy: Fixture,
    upstream: String,
    gets: Arc<AtomicU64>,
    variant: Arc<AtomicU64>,
    proxy_task: kernal_api::rt::tokio::task::JoinHandle<io::Result<()>>,
    github_client: Client,
}

async fn fake_github(
    socket: &mut tokio_rustls::server::TlsStream<TcpStream>,
    upstream: &str,
    lookups: &AtomicU64,
    gets: &AtomicU64,
    variant: &AtomicU64,
) {
    let head = super::super::read_head(socket).await.unwrap();
    if head.method == "POST" {
        let calls = lookups.fetch_add(1, Ordering::Relaxed) + 1;
        let body = blob::read_body(socket, &head, 4096).await.unwrap();
        let request: Value = serde_json::from_slice(&body).unwrap();
        assert!(request.get("repository").is_none());
        assert!(request.get("origin").is_none());
        match head.header("authorization") {
            Some("Bearer base-reader" | "Bearer writer")
                if request["version"] == VERSION
                    && (request["key"] == "base-cache" || request["restoreKeys"][0] == "base-") =>
            {
                send_json(
                    socket,
                    json!({
                        "ok": true,
                        "matchedKey": "base-cache",
                        "signedDownloadUrl": format!("{upstream}/blob?sig={calls}")
                    }),
                )
                .await
                .unwrap();
            }
            Some("Bearer redirect") => {
                socket.write_all(format!(
                    "HTTP/1.1 307 Temporary Redirect\r\nLocation: {upstream}/never\r\nContent-Length: 0\r\nConnection: close\r\n\r\n"
                ).as_bytes()).await.unwrap();
            }
            Some("Bearer stalled") => {
                std::future::pending::<()>().await;
            }
            Some("Bearer expired") => {
                respond_status(socket, 401).await.unwrap();
            }
            _ => send_json(socket, json!({"ok": false})).await.unwrap(),
        }
    } else {
        assert!(head.target.starts_with("/blob?sig="));
        assert!(head.header("authorization").is_none());
        let etag = match variant.load(Ordering::Relaxed) {
            0 => "\"initial\"",
            1 => "\"changed\"",
            _ => "W/\"initial\"",
        };
        socket
            .write_all(
                format!(
            "HTTP/1.1 200 OK\r\nETag: {etag}\r\nContent-Length: 4\r\nConnection: close\r\n\r\n"
        )
                .as_bytes(),
            )
            .await
            .unwrap();
        if head.method == "GET" {
            assert_eq!(head.header("if-match"), Some(etag));
            gets.fetch_add(1, Ordering::Relaxed);
            socket.write_all(b"data").await.unwrap();
        }
    }
}

impl DelegatedFixture {
    async fn start() -> Self {
        use kernal_api::http::Limits;
        use tokio_rustls::rustls::{
            pki_types::{CertificateDer, PrivatePkcs8KeyDer},
            ServerConfig,
        };

        // Archived tests run against the source checkout remapped by Nextest.
        let workspace = soldr_core::core::EnvKey::SoldrTestWorkspaceRoot
            .get_os()
            .map(std::path::PathBuf::from)
            .or_else(|| {
                std::env::current_dir().ok().and_then(|cwd| {
                    cwd.ancestors()
                        .find(|path| path.join("crates/soldr-fetch/Cargo.toml").is_file())
                        .map(std::path::Path::to_path_buf)
                })
            })
            .expect("run from the soldr workspace or set SOLDR_TEST_WORKSPACE_ROOT");
        // These public fixture keys derive from kernal-api's TLS test chain.
        let ca =
            fs::read(workspace.join("_vender/kernal-api/tests/fixtures/http-tls/chain-root.pem"))
                .unwrap();
        let fixtures = workspace.join("crates/soldr-fetch/tests/fixtures/actions-cache-tls");
        let cert = fs::read_to_string(fixtures.join("localhost.cert.b64")).unwrap();
        let key = fs::read_to_string(fixtures.join("localhost.key.b64")).unwrap();
        let decode = |input: &str| {
            kernal_api::encoding::base64_decode(&input.lines().collect::<String>()).unwrap()
        };
        let tls = tokio_rustls::TlsAcceptor::from(Arc::new(
            ServerConfig::builder()
                .with_no_client_auth()
                .with_single_cert(
                    vec![CertificateDer::from(decode(&cert))],
                    PrivatePkcs8KeyDer::from(decode(&key)).into(),
                )
                .unwrap(),
        ));
        let store = kernal_api::fs::TemporaryDirectory::new().unwrap();
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        let upstream = format!("https://localhost:{port}");
        let lookups = Arc::new(AtomicU64::new(0));
        let gets = Arc::new(AtomicU64::new(0));
        let variant = Arc::new(AtomicU64::new(0));
        let counts = (lookups.clone(), gets.clone(), variant.clone());
        let origin = upstream.clone();
        kernal_api::rt::tokio::spawn(async move {
            loop {
                let (socket, _) = listener.accept().await.unwrap();
                let (lookups, gets, variant) = counts.clone();
                let (tls, upstream) = (tls.clone(), origin.clone());
                kernal_api::rt::tokio::spawn(async move {
                    let mut socket = tls.accept(socket).await.unwrap();
                    fake_github(&mut socket, &upstream, &lookups, &gets, &variant).await;
                });
            }
        });
        fs::write(store.path().join("actions-policy.json"), "{}").unwrap();
        let mut proxy = Proxy::bind("127.0.0.1:0".parse().unwrap(), store.path().into(), None)
            .await
            .unwrap();
        let github_client = Client::with_test_root(
            Limits {
                max_redirects: 0,
                ..Limits::default()
            },
            &ca,
        )
        .unwrap();
        Arc::get_mut(&mut proxy.inner).unwrap().actions_client = Some(github_client.clone());
        let address = proxy.local_addr().unwrap();
        fs::write(
            store.path().join("actions-delegated.json"),
            json!({
                "results_origin": upstream,
                "public_origin": format!("http://{address}"),
                "verified_blob_mirror": true,
            })
            .to_string(),
        )
        .unwrap();
        let stats = proxy.inner.stats.clone();
        let proxy_task = kernal_api::rt::tokio::spawn(proxy.serve());
        Self {
            proxy: Fixture {
                store,
                address,
                upstream: lookups,
                archive_gets: gets.clone(),
                stats,
            },
            upstream,
            gets,
            variant,
            proxy_task,
            github_client,
        }
    }

    async fn download(&self, url: &str, token: &str) -> (u16, Vec<u8>) {
        self.proxy
            .http(
                "GET",
                url,
                &format!("Authorization: Bearer {token}\r\n"),
                b"",
            )
            .await
    }
}

#[kernal_api::rt::tokio::test(crate = "kernal_api::rt::tokio")]
async fn delegated_restore_cold_and_warm_authorize_with_one_blob_get() {
    let f = DelegatedFixture::start().await;
    let cold = f.proxy.restore("writer", "base-cache", VERSION, &[]).await;
    let cold_url = cold["signedDownloadUrl"].as_str().unwrap();
    assert_eq!(
        f.download(cold_url, "writer").await,
        (200, b"data".to_vec())
    );

    let warm = f
        .proxy
        .restore("base-reader", "missing", VERSION, &["base-"])
        .await;
    assert_eq!(warm["matchedKey"], "base-cache");
    let warm_url = warm["signedDownloadUrl"].as_str().unwrap();
    assert_eq!(
        f.download(warm_url, "base-reader").await,
        (200, b"data".to_vec())
    );
    assert_eq!(f.download(cold_url, "base-reader").await, (404, Vec::new()));
    assert_eq!(f.proxy.upstream.load(Ordering::Relaxed), 2);
    assert_eq!(f.gets.load(Ordering::Relaxed), 1);

    let mut files = Vec::new();
    for directory in [
        "actions-entries/delegated",
        "tmp/actions-delegated-downloads",
    ] {
        store::files(&f.proxy.store.path().join(directory), &mut files);
    }
    assert_eq!(files.len(), 3);
    for path in files {
        let contents = fs::read(path).unwrap();
        assert!(!contents
            .windows(b"base-reader".len())
            .any(|bytes| bytes == b"base-reader"));
        assert!(!contents
            .windows(b"?sig=".len())
            .any(|bytes| bytes == b"?sig="));
    }
}

#[kernal_api::rt::tokio::test(crate = "kernal_api::rt::tokio")]
async fn delegated_restore_denials_and_unverifiable_blobs_fall_through() {
    let f = DelegatedFixture::start().await;
    let cold = f.proxy.restore("writer", "base-cache", VERSION, &[]).await;
    let cold_url = cold["signedDownloadUrl"].as_str().unwrap();
    for token in ["denied", "cross-repo", "sibling-pr"] {
        let response = f.proxy.restore(token, "base-cache", VERSION, &[]).await;
        assert_eq!(response, json!({"ok": false}));
        assert_eq!(f.download(cold_url, token).await, (404, Vec::new()));
    }
    for (token, expected) in [("expired", 401), ("redirect", 502)] {
        let (status, bytes) = f
            .proxy
            .http(
                "POST",
                &format!("{TWIRP}{SERVICE}GetCacheEntryDownloadURL"),
                &format!("Authorization: Bearer {token}\r\n"),
                br#"{"key":"base-cache","version":"v1"}"#,
            )
            .await;
        assert_eq!((status, bytes), (expected, Vec::new()));
    }
    for variant in [1, 2] {
        f.variant.store(variant, Ordering::Relaxed);
        let response = f
            .proxy
            .restore("base-reader", "base-cache", VERSION, &[])
            .await;
        assert!(response["signedDownloadUrl"]
            .as_str()
            .unwrap()
            .starts_with(&format!("{}/blob?sig=", f.upstream),));
    }
    assert_eq!(f.gets.load(Ordering::Relaxed), 1);
}

#[kernal_api::rt::tokio::test(crate = "kernal_api::rt::tokio")]
async fn delegated_origin_is_pinned_and_saves_stay_on_github() {
    let f = DelegatedFixture::start().await;
    let (status, bytes) = f
        .proxy
        .http(
            "POST",
            &format!("{TWIRP}{SERVICE}CreateCacheEntry"),
            "Authorization: Bearer writer\r\n",
            br#"{"key":"base-cache","version":"v1"}"#,
        )
        .await;
    assert_eq!((status, bytes), (405, Vec::new()));
    fs::write(
        f.proxy.store.path().join("actions-delegated.json"),
        json!({
            "results_origin": f.upstream.replacen("https", "http", 1),
            "public_origin": format!("http://{}", f.proxy.address),
        })
        .to_string(),
    )
    .unwrap();
    let (status, bytes) = f
        .proxy
        .http(
            "POST",
            &format!("{TWIRP}{SERVICE}GetCacheEntryDownloadURL"),
            "Authorization: Bearer writer\r\n",
            br#"{"key":"base-cache","version":"v1"}"#,
        )
        .await;
    assert_eq!((status, bytes), (502, Vec::new()));
    assert_eq!(f.proxy.upstream.load(Ordering::Relaxed), 0);
}

#[kernal_api::rt::tokio::test(crate = "kernal_api::rt::tokio")]
async fn delegated_unavailable_mirror_leaves_github_download_url() {
    let f = DelegatedFixture::start().await;
    fs::create_dir_all(f.proxy.store.path().join("quota.lock")).unwrap();
    let response = f
        .proxy
        .restore("base-reader", "base-cache", VERSION, &[])
        .await;
    assert!(response["signedDownloadUrl"]
        .as_str()
        .unwrap()
        .starts_with(&format!("{}/blob?sig=", f.upstream),));
    assert_eq!(f.gets.load(Ordering::Relaxed), 0);
}

#[kernal_api::rt::tokio::test(
    crate = "kernal_api::rt::tokio",
    flavor = "multi_thread",
    worker_threads = 2
)]
async fn delegated_lookup_times_out_with_warm_bytes() {
    let f = DelegatedFixture::start().await;
    let cold = f.proxy.restore("writer", "base-cache", VERSION, &[]).await;
    let cold_url = cold["signedDownloadUrl"].as_str().unwrap();
    let (status, bytes) = f
        .proxy
        .http(
            "POST",
            &format!("{TWIRP}{SERVICE}GetCacheEntryDownloadURL"),
            "Authorization: Bearer stalled\r\n",
            br#"{"key":"base-cache","version":"v1"}"#,
        )
        .await;
    assert_eq!((status, bytes), (502, Vec::new()));
    assert_eq!(f.download(cold_url, "stalled").await, (404, Vec::new()));
    assert_eq!(f.gets.load(Ordering::Relaxed), 1);
}

#[kernal_api::rt::tokio::test(crate = "kernal_api::rt::tokio")]
async fn delegated_proxy_down_leaves_github_restore_available() {
    let f = DelegatedFixture::start().await;
    f.proxy_task.abort();
    assert!(f.proxy_task.await.unwrap_err().is_cancelled());
    assert!(TcpStream::connect(f.proxy.address).await.is_err());
    let url = format!("{}{TWIRP}{SERVICE}GetCacheEntryDownloadURL", f.upstream);
    let mut response = post_request(&f.github_client, &url)
        .header("authorization", "Bearer base-reader")
        .header("content-type", "application/json")
        .execute(&url, br#"{"key":"base-cache","version":"v1"}"#)
        .await
        .unwrap();
    assert_eq!(response.status(), 200);
    let mut bytes = Vec::new();
    while let Some(chunk) = next_asset_chunk(&mut response).await.unwrap() {
        bytes.extend_from_slice(chunk.as_ref());
    }
    let response: Value = serde_json::from_slice(&bytes).unwrap();
    assert_eq!(response["matchedKey"], "base-cache");
    assert!(response["signedDownloadUrl"]
        .as_str()
        .unwrap()
        .starts_with(&f.upstream));
}

#[kernal_api::rt::tokio::test(crate = "kernal_api::rt::tokio")]
async fn bootstrap_artifact_streams_then_reuses_without_origin_gets() {
    let fixture = Fixture::start().await;
    for token in ["first", "second", "denied"] {
        fixture.job(token, "forge-ci/soldr", MAIN, &[]);
    }

    let lookup = |token: &'static str| {
        let fixture = &fixture;
        async move {
            fixture
                .http(
                    "POST",
                    ARTIFACT_LOOKUP,
                    &format!("Authorization: Bearer {token}\r\nContent-Type: application/json\r\n"),
                    br#"{"name":"soldr-ci-bootstrap-linux-gnu"}"#,
                )
                .await
        }
    };
    assert_eq!(lookup("denied").await.0, 403);
    let (status, body) = lookup("first").await;
    assert_eq!(status, 200);
    let body: Value = serde_json::from_slice(&body).unwrap();
    let cold_url = body["signed_url"].as_str().unwrap();
    assert!(cold_url.contains("/_soldr/actions/artifact.zip?sig="));
    let blob_secret = store::sha256_hex(b"first-blob");
    assert!(!cold_url.contains(&blob_secret));
    assert_eq!(fixture.archive_gets.load(Ordering::Relaxed), 0);
    let (status, cold) = fixture.http("GET", cold_url, "", b"").await;
    assert_eq!((status, cold.len()), (200, LARGE_ARCHIVE));
    assert!(cold.iter().all(|byte| *byte == 7));
    drop(cold);
    let cold_gets = fixture.archive_gets.load(Ordering::Relaxed);
    assert!(cold_gets > 0);
    assert_eq!(
        fixture.stats.route_bytes(origin::ROUTE).upstream,
        LARGE_ARCHIVE as u64
    );

    let (status, body) = lookup("second").await;
    assert_eq!(status, 200);
    let body: Value = serde_json::from_slice(&body).unwrap();
    let warm_url = body["signed_url"].as_str().unwrap();
    assert_ne!(cold_url, warm_url);
    let (status, warm) = fixture.http("GET", warm_url, "", b"").await;
    assert_eq!((status, warm.len()), (200, LARGE_ARCHIVE));
    assert!(warm.iter().all(|byte| *byte == 7));
    assert_eq!(fixture.archive_gets.load(Ordering::Relaxed), cold_gets);
    assert_eq!(
        fixture.stats.route_bytes(origin::ROUTE).upstream,
        LARGE_ARCHIVE as u64
    );

    fs::remove_file(
        fixture
            .store
            .path()
            .join("actions-jobs")
            .join(store::sha256_hex(b"first")),
    )
    .unwrap();
    assert_eq!(fixture.http("GET", cold_url, "", b"").await.0, 404);
}

fn configure_peer(fixture: &Fixture, upstream: SocketAddr, allow_hdd: bool) {
    let secret = store::sha256_hex(b"fixture peer secret");
    fs::write(
        fixture.store.path().join("actions-peers.json"),
        json!({
            "incoming": {store::sha256_hex(secret.as_bytes()): ["house"]},
            "origin": format!("http://{upstream}"),
            "secret": secret,
            "allow_hdd": allow_hdd,
        })
        .to_string(),
    )
    .unwrap();
}

fn peer_job(fixture: &Fixture, token: &str, repo: &str, reference: &str, tenant: &str) {
    fixture.job(token, repo, reference, &[]);
    let path = fixture
        .store
        .path()
        .join("actions-jobs")
        .join(store::sha256_hex(token.as_bytes()));
    let mut grant: Value = read_json(&path).unwrap();
    grant["peer_tenant"] = json!(tenant);
    grant["expires_at"] = json!(seconds() + 600);
    fs::write(path, grant.to_string()).unwrap();
}

#[kernal_api::rt::tokio::test(crate = "kernal_api::rt::tokio")]
async fn cache_v2_peer_restore_and_fallback() {
    let source = Fixture::start().await;
    let client = Fixture::start_with_hdd(true).await;
    let unreachable = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let offline = unreachable.local_addr().unwrap();
    drop(unreachable);
    configure_peer(&source, client.address, false);
    configure_peer(&client, source.address, true);
    peer_job(&source, "save", "forge-ci/soldr", MAIN, "house");
    peer_job(&client, "restore", "forge-ci/soldr", MAIN, "house");
    source.save("save", "cross-node", b"archive", false).await;
    for (token, repo, reference, tenant, version) in [
        ("tenant", "forge-ci/soldr", MAIN, "other-tenant", VERSION),
        ("repo", "forge-ci/other", MAIN, "house", VERSION),
        ("ref", "forge-ci/soldr", PR_ONE, "house", VERSION),
        ("version", "forge-ci/soldr", MAIN, "house", "wrong-version"),
    ] {
        peer_job(&client, token, repo, reference, tenant);
        let result = client.restore(token, "cross-node", version, &[]).await;
        assert_eq!(result["origin"], true, "{token}");
    }
    let result = client.restore("restore", "cross-", VERSION, &[]).await;
    assert_eq!(result["matchedKey"], "cross-node");
    let url = result["signedDownloadUrl"].as_str().unwrap();
    assert_eq!(
        client.http("GET", url, "", b"").await,
        (200, b"archive".to_vec())
    );
    assert_eq!(client.upstream.load(Ordering::Relaxed), 4);
    for (key, archive) in [
        ("expired", b"expired".as_slice()),
        ("evicted", b"evicted"),
        ("corrupt", b"correct"),
    ] {
        source.save("save", key, archive, false).await;
        let digest = store::sha256_hex(archive);
        let blob = store::actions_blob_path(source.store.path(), &digest);
        match key {
            "expired" => {
                let mut paths = Vec::new();
                store::files(&source.store.path().join("actions-peer"), &mut paths);
                let path = paths
                    .into_iter()
                    .find(|path| {
                        path.file_name().unwrap() == store::sha256_hex(key.as_bytes()).as_str()
                    })
                    .unwrap();
                let mut entry: Value = read_json(&path).unwrap();
                entry["expires_at"] = json!(seconds());
                fs::write(path, entry.to_string()).unwrap();
            }
            "evicted" => fs::remove_file(blob).unwrap(),
            "corrupt" => fs::write(blob, b"corrupt").unwrap(),
            _ => unreachable!(),
        }
        assert_eq!(
            client.restore("restore", key, VERSION, &[]).await["origin"],
            true,
            "{key}"
        );
        assert!(!store::actions_blob_path(client.store.path(), &digest).exists());
    }

    source.save("save", "tier-order", b"peer", false).await;
    client.save("restore", "tier-order", b"local", false).await;
    let local_digest = store::sha256_hex(b"local");
    let hdd = client.store.path().join("tiers/hdd");
    assert!(store::actions_blob_path(&hdd, &local_digest).is_file());
    for (step, expected) in [b"local".as_slice(), b"local", b"peer"]
        .into_iter()
        .enumerate()
    {
        let result = client.restore("restore", "tier-order", VERSION, &[]).await;
        let url = result["signedDownloadUrl"].as_str().unwrap();
        assert_eq!(
            client.http("GET", url, "", b"").await,
            (200, expected.to_vec())
        );
        let path = store::actions_blob_path(client.store.path(), &local_digest);
        if step < 2 {
            fs::remove_file(path).unwrap();
        }
        if step == 1 {
            // Even with the tier mounted and warm, SSD-only policy skips it.
            configure_peer(&client, source.address, false);
        }
    }
    check_peer_origin_generation(&source, &client).await;

    configure_peer(&client, offline, false);
    assert_eq!(
        client.restore("restore", "miss", VERSION, &[]).await["origin"],
        true
    );
}

async fn check_peer_origin_generation(source: &Fixture, client: &Fixture) {
    source.restore("save", "existing", VERSION, &[]).await;
    assert_eq!(source.archive_gets.load(Ordering::Relaxed), 1);
    let result = client.restore("restore", "existing", VERSION, &[]).await;
    let url = result["signedDownloadUrl"].as_str().unwrap();
    assert_eq!(
        client.http("GET", url, "", b"").await,
        (200, b"archive".to_vec())
    );
    assert_eq!(client.archive_gets.load(Ordering::Relaxed), 0);
    peer_job(client, "denied", "forge-ci/soldr", MAIN, "house");
    assert_eq!(
        client.restore("denied", "existing", VERSION, &[]).await["ok"],
        false
    );
    peer_job(client, "new-generation", "forge-ci/soldr", MAIN, "house");
    client
        .restore("new-generation", "existing", VERSION, &[])
        .await;
    assert_eq!(client.archive_gets.load(Ordering::Relaxed), 1);
}

#[kernal_api::rt::tokio::test(crate = "kernal_api::rt::tokio")]
async fn general_zip_artifact_caches_and_shares_across_peers() {
    let source = Fixture::start().await;
    let client = Fixture::start().await;
    configure_peer(&source, client.address, false);
    configure_peer(&client, source.address, false);
    peer_job(&source, "shard-a", "forge-ci/soldr", MAIN, "house");
    peer_job(&client, "shard-b", "forge-ci/soldr", MAIN, "house");
    peer_job(&client, "other-tenant", "forge-ci/soldr", MAIN, "other");

    async fn lookup(fixture: &Fixture, token: &str, name: &str) -> (u16, Vec<u8>) {
        let headers =
            format!("Authorization: Bearer {token}\r\nContent-Type: application/json\r\n");
        let payload = json!({"name": name}).to_string();
        fixture
            .http("POST", ARTIFACT_LOOKUP, &headers, payload.as_bytes())
            .await
    }

    // Any house-org .zip artifact (not just soldr-ci-bootstrap-linux-gnu) streams on
    // first fetch and publishes to the cross-Dell peer index (gh-runner#543).
    let (status, body) = lookup(&source, "shard-a", "bundle-x86_64-unknown-linux-gnu").await;
    assert_eq!(status, 200);
    let body: Value = serde_json::from_slice(&body).unwrap();
    let cold_url = body["signed_url"].as_str().unwrap();
    assert!(cold_url.contains("/_soldr/actions/artifact.zip?sig="));
    let (status, bytes) = source.http("GET", cold_url, "", b"").await;
    assert_eq!((status, bytes.len()), (200, LARGE_ARCHIVE));
    drop(bytes);
    assert!(source.archive_gets.load(Ordering::Relaxed) > 0);

    // Peer Dell serves the exact same artifact over actions-peer/v1 with 0 upstream GETs.
    let (status, body) = lookup(&client, "shard-b", "bundle-x86_64-unknown-linux-gnu").await;
    assert_eq!(status, 200);
    let body: Value = serde_json::from_slice(&body).unwrap();
    let peer_url = body["signed_url"].as_str().unwrap();
    assert!(peer_url.contains("/_soldr/actions/artifact.zip?sig="));
    let (status, bytes) = client.http("GET", peer_url, "", b"").await;
    assert_eq!((status, bytes.len()), (200, LARGE_ARCHIVE));
    assert!(bytes.iter().all(|byte| *byte == 7));
    drop(bytes);
    assert_eq!(client.archive_gets.load(Ordering::Relaxed), 0);

    // Empty artifact names fail open without rewriting the upstream signed URL.
    let (status, body) = lookup(&client, "shard-b", "").await;
    assert_eq!(status, 200);
    let body: Value = serde_json::from_slice(&body).unwrap();
    assert!(body["signed_url"]
        .as_str()
        .unwrap()
        .starts_with("https://fixture.blob.core.windows.net/"));
}
