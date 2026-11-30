use std::sync::atomic::AtomicU64;

use super::*;

const PR_ONE: &str = "refs/pull/1/merge";
const PR_TWO: &str = "refs/pull/2/merge";
const MAIN: &str = "refs/heads/main";
const BASE: &str = "refs/heads/base";
const VERSION: &str = "v1";

struct Fixture {
    store: tempfile::TempDir,
    address: SocketAddr,
    upstream: Arc<AtomicU64>,
}

impl Fixture {
    async fn start() -> Self {
        let store = tempfile::tempdir().unwrap();
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let origin = listener.local_addr().unwrap();
        let upstream = Arc::new(AtomicU64::new(0));
        let hits = Arc::clone(&upstream);
        tokio::spawn(async move {
            loop {
                let (mut socket, _) = listener.accept().await.unwrap();
                let head = super::super::read_head(&mut socket).await.unwrap();
                let body = blob::read_body(&mut socket, &head, 4096).await.unwrap();
                hits.fetch_add(1, Ordering::Relaxed);
                assert_eq!(head.header("content-type"), Some("application/json"));
                assert!(head.header("authorization").unwrap().starts_with("Bearer "));
                assert!(!body.is_empty());
                send_json(&mut socket, json!({"ok": false, "origin": true}))
                    .await
                    .unwrap();
            }
        });
        fs::create_dir(store.path().join("actions-jobs")).unwrap();
        fs::write(
            store.path().join("actions-policy.json"),
            r#"{"enabled":true,"org_class":{"forge-ci":"house","other":"third_party"}}"#,
        )
        .unwrap();
        let proxy = Proxy::bind(
            "127.0.0.1:0".parse().unwrap(),
            store.path().into(),
            Some(format!("http://{origin}")),
        )
        .await
        .unwrap();
        let address = proxy.local_addr().unwrap();
        tokio::spawn(proxy.serve());
        Self {
            store,
            address,
            upstream,
        }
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

#[tokio::test]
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

#[tokio::test]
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

#[tokio::test]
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

#[tokio::test]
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
    fs::create_dir(fixture.store.path().join("quota.lock")).unwrap();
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
