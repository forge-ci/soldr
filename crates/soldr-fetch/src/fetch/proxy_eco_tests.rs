//! forge-ci/soldr#4316 slice 3: named endpoints, ecosystem index verifiers
//! (PyPI, npm, crates, GitHub), Go pass-through, negative caching, stale
//! indexes and per-route stats, against loopback fake upstreams.

use kernal_api::rt::tokio;
use soldr_core::core::CommandEnvExt as _;
use std::collections::HashMap;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};

use kernal_api::rt::tokio::io::{AsyncReadExt, AsyncWriteExt};
use kernal_api::rt::tokio::net::TcpStream;

use super::proxy_ops_tests::{runtime, spawn_upstream, Handler};
use crate::fetch::proxy::ecosystems::Sha512;
use crate::fetch::proxy::routes::{IndexKind, Mode, Route, Routes};
use crate::fetch::proxy::store::{self, sha256_hex};
use crate::fetch::proxy::{Proxy, ProxyStats};

const WHEEL: &[u8] = b"wheel bytes\n";
const TARBALL: &[u8] = b"npm tarball\n";
const CRATE: &[u8] = b"crate bytes\n";

type Counts = Arc<Mutex<HashMap<String, usize>>>;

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

/// GET `target` (a named endpoint or `/<host>/<path>`); `(status, body)`.
async fn fetch(proxy: &str, target: &str) -> (u16, Vec<u8>) {
    let (status, _head, body) = fetch_with(proxy, target, "").await;
    (status, body)
}

/// GET with extra raw header lines; `(status, lowercased head, body)`.
pub(super) async fn fetch_with(proxy: &str, target: &str, extra: &str) -> (u16, String, Vec<u8>) {
    let mut socket = TcpStream::connect(proxy).await.unwrap();
    let request = format!("GET {target} HTTP/1.1\r\nHost: {proxy}\r\n{extra}\r\n");
    socket.write_all(request.as_bytes()).await.unwrap();
    let mut response = Vec::new();
    socket.read_to_end(&mut response).await.unwrap();
    let split = response
        .windows(4)
        .position(|window| window == b"\r\n\r\n")
        .expect("response head");
    let head = String::from_utf8_lossy(&response[..split]).to_ascii_lowercase();
    let status = head.split(' ').nth(1).unwrap().parse().unwrap();
    (status, head, response[split + 4..].to_vec())
}

fn count(counts: &Counts, path: &str) -> usize {
    counts.lock().unwrap().get(path).copied().unwrap_or(0)
}

fn sha512_b64(bytes: &[u8]) -> String {
    let mut hasher = Sha512::default();
    hasher.update(bytes);
    hasher.finalize_base64()
}

/// A fake PyPI + npm + crates.io + GitHub origin. Each index lists a good
/// artifact and a `bad` one whose recorded digest is for other bytes.
fn ecosystem_origin() -> Handler {
    let wheel = sha256_hex(WHEEL);
    let other = sha256_hex(b"other");
    let simple = format!(
        "<a href=\"https://files.pythonhosted.org/p/demo-1.whl#sha256={wheel}\">ok</a>\n\
         <a href=\"https://files.pythonhosted.org/p/bad-1.whl#sha256={other}\">bad</a>\n"
    );
    let packument = format!(
        "{{\"versions\":{{\
         \"1.0.0\":{{\"dist\":{{\"tarball\":\"https://registry.npmjs.org/demo/-/demo-1.0.0.tgz\",\"integrity\":\"sha512-{}\"}}}},\
         \"2.0.0\":{{\"dist\":{{\"tarball\":\"https://registry.npmjs.org/demo/-/demo-2.0.0.tgz\",\"integrity\":\"sha512-{}\"}}}}}}}}",
        sha512_b64(TARBALL),
        sha512_b64(b"other")
    );
    let index = format!(
        "{{\"name\":\"demo\",\"vers\":\"1.0.0\",\"cksum\":\"{}\"}}\n",
        sha256_hex(CRATE)
    );
    let release = format!(
        "{{\"assets\":[{{\"browser_download_url\":\"https://github.com/o/r/releases/download/v1/tool.tar.gz\",\"digest\":\"sha256:{}\"}}]}}",
        sha256_hex(WHEEL)
    );
    Arc::new(move |path, _| {
        let ok = |body: Vec<u8>| (200, vec![("content-type", "text/html".to_owned())], body);
        match path {
            "/pypi.org/simple/demo/" => ok(simple.clone().into_bytes()),
            "/files.pythonhosted.org/p/demo-1.whl"
            | "/github.com/o/r/releases/download/v1/tool.tar.gz" => ok(WHEEL.to_vec()),
            "/files.pythonhosted.org/p/bad-1.whl" => ok(b"tampered wheel".to_vec()),
            "/registry.npmjs.org/demo" => ok(packument.clone().into_bytes()),
            "/registry.npmjs.org/demo/-/demo-1.0.0.tgz" => ok(TARBALL.to_vec()),
            "/registry.npmjs.org/demo/-/demo-2.0.0.tgz" => ok(b"tampered tarball".to_vec()),
            "/index.crates.io/de/mo/demo" => ok(index.clone().into_bytes()),
            "/index.crates.io/config.json" => ok(
                br#"{"dl":"https://static.crates.io/crates","api":"https://crates.io"}"#.to_vec(),
            ),
            "/static.crates.io/crates/demo/demo-1.0.0.crate" => ok(CRATE.to_vec()),
            "/api.github.com/repos/o/r/releases/tags/v1" => ok(release.clone().into_bytes()),
            "/proxy.golang.org/example.com/m/@v/v1.0.0.zip" => ok(b"go zip".to_vec()),
            _ => (404, vec![], Vec::new()),
        }
    })
}

#[test]
fn pypi_wheel_is_verified_against_the_simple_index_fragment() {
    runtime().block_on(async {
        let (upstream, counts) = spawn_upstream(ecosystem_origin()).await;
        let (proxy, stats, dir) = start(&upstream, Routes::builtin()).await;
        let (status, index) = fetch(&proxy, "/pypi/simple/demo/").await;
        assert_eq!(status, 200);
        let index = String::from_utf8(index).unwrap();
        assert!(
            index.contains(&format!("http://{proxy}/pypi-files/p/demo-1.whl#sha256=")),
            "links rewritten to the proxy: {index}"
        );
        assert_eq!(
            fetch(&proxy, "/pypi-files/p/demo-1.whl").await,
            (200, WHEEL.to_vec())
        );
        assert_eq!(
            fetch(&proxy, "/pypi-files/p/demo-1.whl").await,
            (200, WHEEL.to_vec())
        );
        assert_eq!(
            count(&counts, "/files.pythonhosted.org/p/demo-1.whl"),
            1,
            "second from store"
        );
        // Seeded fault: a wheel whose bytes do not match its index digest.
        assert_eq!(fetch(&proxy, "/pypi-files/p/bad-1.whl").await.0, 502);
        assert_eq!(stats.verify_failed.load(Ordering::SeqCst), 1);
        assert_eq!(
            store::stats(dir.path()).blobs,
            1,
            "the bad wheel is not stored"
        );
        let bytes = stats.route_bytes("files.pythonhosted.org/");
        let len = WHEEL.len() as u64;
        assert_eq!((bytes.served, bytes.saved), (2 * len, len));
        assert_eq!(bytes.upstream, len + b"tampered wheel".len() as u64);
        assert_eq!((bytes.hits, bytes.misses), (1, 2));
    });
}

#[test]
fn npm_tarball_is_checked_against_packument_integrity() {
    runtime().block_on(async {
        let (upstream, counts) = spawn_upstream(ecosystem_origin()).await;
        let (proxy, stats, dir) = start(&upstream, Routes::builtin()).await;
        let (status, packument) = fetch(&proxy, "/npm/demo").await;
        assert_eq!(status, 200);
        assert!(String::from_utf8(packument)
            .unwrap()
            .contains(&format!("http://{proxy}/npm/demo/-/demo-1.0.0.tgz")));
        assert_eq!(
            fetch(&proxy, "/npm/demo/-/demo-1.0.0.tgz").await,
            (200, TARBALL.to_vec())
        );
        assert_eq!(
            fetch(&proxy, "/npm/demo/-/demo-1.0.0.tgz").await,
            (200, TARBALL.to_vec())
        );
        assert_eq!(
            count(&counts, "/registry.npmjs.org/demo/-/demo-1.0.0.tgz"),
            1
        );
        // Seeded fault: a tarball served without (or failing) its integrity.
        assert_eq!(fetch(&proxy, "/npm/demo/-/demo-2.0.0.tgz").await.0, 502);
        assert_eq!(stats.verify_failed.load(Ordering::SeqCst), 1);
        assert_eq!(store::stats(dir.path()).blobs, 1);
    });
}

#[test]
fn artifacts_fetch_their_own_index_on_a_miss() {
    runtime().block_on(async {
        let (upstream, counts) = spawn_upstream(ecosystem_origin()).await;
        let (proxy, _stats, dir) = start(&upstream, Routes::builtin()).await;
        // npm tarball before its packument: the proxy fetches the packument.
        assert_eq!(
            fetch(&proxy, "/npm/demo/-/demo-1.0.0.tgz").await,
            (200, TARBALL.to_vec())
        );
        assert_eq!(count(&counts, "/registry.npmjs.org/demo"), 1);
        // crates `cksum` from the sparse index; `config.json` is rewritten.
        assert_eq!(
            fetch(&proxy, "/crates/dl/demo/demo-1.0.0.crate").await,
            (200, CRATE.to_vec())
        );
        assert_eq!(count(&counts, "/index.crates.io/de/mo/demo"), 1);
        let config = fetch(&proxy, "/crates/index/config.json").await.1;
        assert!(String::from_utf8(config).unwrap().contains(&format!(
            "\"http://{proxy}/crates/dl/{{crate}}/{{crate}}-{{version}}.crate\""
        )));
        // GitHub release asset `digest` from the API.
        let asset = "/gh/o/r/releases/download/v1/tool.tar.gz";
        assert_eq!(fetch(&proxy, asset).await, (200, WHEEL.to_vec()));
        assert_eq!(fetch(&proxy, asset).await, (200, WHEEL.to_vec()));
        assert_eq!(
            count(&counts, "/github.com/o/r/releases/download/v1/tool.tar.gz"),
            1
        );
        assert_eq!(store::stats(dir.path()).blobs, 3);
    });
}

#[test]
fn go_modules_stream_without_being_stored() {
    runtime().block_on(async {
        let (upstream, counts) = spawn_upstream(ecosystem_origin()).await;
        let (proxy, stats, dir) = start(&upstream, Routes::builtin()).await;
        let zip = "/go/example.com/m/@v/v1.0.0.zip";
        assert_eq!(fetch(&proxy, zip).await, (200, b"go zip".to_vec()));
        let legacy = zip.replacen("/go/", "/goproxy/", 1);
        assert_eq!(fetch(&proxy, &legacy).await, (200, b"go zip".to_vec()));
        assert_eq!(
            count(&counts, "/proxy.golang.org/example.com/m/@v/v1.0.0.zip"),
            2
        );
        assert_eq!(store::stats(dir.path()).blobs, 0);
        let counters = stats.route_bytes("proxy.golang.org/");
        assert_eq!((counters.hits, counters.misses), (0, 2));
    });
}

#[test]
fn not_found_is_cached_only_for_the_negative_ttl() {
    runtime().block_on(async {
        let (upstream, counts) = spawn_upstream(ecosystem_origin()).await;
        let (proxy, stats, dir) = start(&upstream, Routes::builtin()).await;
        let missing = "/pypi/simple/missing/";
        assert_eq!(fetch(&proxy, missing).await.0, 404);
        assert_eq!(fetch(&proxy, missing).await.0, 404);
        assert_eq!(count(&counts, "/pypi.org/simple/missing/"), 1, "404 cached");
        assert_eq!(stats.negative_hits.load(Ordering::SeqCst), 1);
        // Seeded fault: a 404 cached forever. Past the TTL it is refetched.
        store::age_entries(dir.path(), 61_000);
        assert_eq!(fetch(&proxy, missing).await.0, 404);
        assert_eq!(count(&counts, "/pypi.org/simple/missing/"), 2);
    });
}

#[test]
fn stale_index_is_served_while_offline_up_to_max_stale() {
    runtime().block_on(async {
        let down = Arc::new(AtomicBool::new(false));
        let flag = Arc::clone(&down);
        let handler: Handler = Arc::new(move |_, _| {
            if flag.load(Ordering::SeqCst) {
                (503, vec![], Vec::new())
            } else {
                (200, vec![], b"index v1".to_vec())
            }
        });
        let (upstream, _counts) = spawn_upstream(handler).await;
        let routes = Routes {
            routes: vec![Route {
                prefix: "pypi.org/simple/".to_owned(),
                mode: Mode::Mutable,
                ttl_secs: 10,
                index: Some(IndexKind::PypiSimple),
                max_stale_secs: 100,
                ..Route::default()
            }],
            ..Routes::default()
        };
        let (proxy, stats, dir) = start(&upstream, routes).await;
        assert_eq!(
            fetch(&proxy, "/pypi/simple/a/").await,
            (200, b"index v1".to_vec())
        );
        down.store(true, Ordering::SeqCst);
        store::age_entries(dir.path(), 50_000);
        assert_eq!(
            fetch(&proxy, "/pypi/simple/a/").await,
            (200, b"index v1".to_vec())
        );
        assert_eq!(stats.stale_served.load(Ordering::SeqCst), 1);
        // Seeded fault: stale served past `max_stale`.
        store::age_entries(dir.path(), 100_000);
        assert_eq!(fetch(&proxy, "/pypi/simple/a/").await.0, 502);
    });
}

#[test]
fn accept_selects_and_keys_the_index_format() {
    runtime().block_on(async {
        const JSON_TYPE: &str = "application/vnd.pypi.simple.v1+json";
        let handler: Handler = Arc::new(move |path, head| {
            if path == "/files.pythonhosted.org/p/demo-1.whl" {
                return (200, vec![], b"tampered wheel".to_vec());
            }
            if head.contains(&format!("accept: {JSON_TYPE}")) {
                let body = format!(
                    "{{\"files\":[{{\"url\":\"https://files.pythonhosted.org/p/demo-1.whl\",\"hashes\":{{\"sha256\":\"{}\"}}}}]}}",
                    sha256_hex(WHEEL)
                );
                (200, vec![("content-type", JSON_TYPE.to_owned())], body.into_bytes())
            } else {
                (200, vec![("content-type", "text/html".to_owned())], b"<html/>".to_vec())
            }
        });
        let (upstream, counts) = spawn_upstream(handler).await;
        let (proxy, _stats, _dir) = start(&upstream, Routes::builtin()).await;
        let accept = format!("Accept: {JSON_TYPE}\r\n");
        for _ in 0..2 {
            let (status, head, body) = fetch_with(&proxy, "/pypi/simple/demo/", &accept).await;
            assert_eq!(status, 200);
            assert!(head.contains(&format!("content-type: {JSON_TYPE}")), "{head}");
            let body = String::from_utf8(body).unwrap();
            assert!(body.contains(&format!("http://{proxy}/pypi-files/p/demo-1.whl")), "{body}");
        }
        let forged_hint = format!("x-soldr-sha256: {}\r\n", sha256_hex(b"tampered wheel"));
        assert_eq!(
            fetch_with(&proxy, "/pypi-files/p/demo-1.whl", &forged_hint).await.0,
            502
        );
        let (_, head, body) = fetch_with(&proxy, "/pypi/simple/demo/", "").await;
        assert!(head.contains("content-type: text/html"), "{head}");
        assert_eq!(body, b"<html/>");
        assert_eq!(count(&counts, "/pypi.org/simple/demo/"), 2, "one fetch per format");
    });
}

#[test]
fn soldr_release_assets_use_published_checksums() {
    runtime().block_on(async {
        let release = "/github.com/forge-ci/soldr/releases/download/v0.9.63";
        let sums = format!(
            "{}  soldr-good.tar.zst\r\n{} *soldr-bad.tar.zst\r\n",
            sha256_hex(TARBALL),
            sha256_hex(b"original")
        );
        let handler: Handler = Arc::new(move |path, _| {
            let body = match path.strip_prefix(release) {
                Some("/soldr-v0.9.63-SHA256SUMS.txt") => sums.as_bytes(),
                Some("/soldr-good.tar.zst" | "/soldr-bad.tar.zst" | "/soldr-unlisted.tar.zst") => {
                    TARBALL
                }
                _ => return (404, vec![], vec![]),
            };
            (200, vec![], body.to_vec())
        });
        let (upstream, counts) = spawn_upstream(handler).await;
        let (proxy, stats, dir) = start(&upstream, Routes::builtin()).await;
        let base = "/gh/forge-ci/soldr/releases/download/v0.9.63";
        for _ in 0..2 {
            assert_eq!(
                fetch(&proxy, &format!("{base}/soldr-good.tar.zst")).await,
                (200, TARBALL.to_vec())
            );
        }
        assert_eq!(count(&counts, &format!("{release}/soldr-good.tar.zst")), 1);
        assert_eq!(
            fetch(&proxy, &format!("{base}/soldr-bad.tar.zst")).await.0,
            502
        );
        for _ in 0..2 {
            assert_eq!(
                fetch(&proxy, &format!("{base}/soldr-unlisted.tar.zst")).await,
                (200, TARBALL.to_vec())
            );
        }
        assert_eq!(
            count(&counts, &format!("{release}/soldr-unlisted.tar.zst")),
            2
        );
        assert_eq!(stats.verify_failed.load(Ordering::SeqCst), 1);
        assert_eq!(store::stats(dir.path()).blobs, 1);
    });
}

#[test]
fn apt_debs_use_sha256_from_packages_index() {
    use std::io::Write;

    let index = format!(
        "Package: demo\nFilename: pool/main/d/demo/demo_1_amd64.deb\nSHA256: {}\n\n\
         Package: bad\nSHA256: {}\nFilename: pool/main/b/bad/bad_1_amd64.deb\n",
        sha256_hex(CRATE),
        sha256_hex(b"original")
    );
    let mut gzip = kernal_api::archive::streaming::GzEncoder::new(
        Vec::new(),
        kernal_api::archive::streaming::GzipCompression::fast(),
    );
    gzip.write_all(index.as_bytes()).unwrap();
    let compressed = gzip.finish().unwrap();
    runtime().block_on(async {
        let packages = format!(
            "/ubuntu/dists/noble/main/binary-amd64/by-hash/SHA256/{}",
            sha256_hex(&compressed)
        );
        let origin_packages = format!("/archive.ubuntu.com{packages}");
        let deb = "/apt/ubuntu/pool/main/d/demo/demo_1_amd64.deb";
        let handler: Handler = Arc::new(move |path, _| match path {
            path if path == origin_packages => (200, vec![], compressed.clone()),
            path if path.ends_with(".deb") => (200, vec![], CRATE.to_vec()),
            _ => (404, vec![], vec![]),
        });
        let (upstream, counts) = spawn_upstream(handler).await;
        let (proxy, stats, dir) = start(&upstream, Routes::builtin()).await;
        let packages = packages.strip_prefix("/ubuntu").unwrap();
        assert_eq!(
            fetch(&proxy, &format!("/apt/ubuntu{packages}")).await.0,
            200
        );
        for _ in 0..2 {
            assert_eq!(fetch(&proxy, deb).await, (200, CRATE.to_vec()));
        }
        assert_eq!(
            count(
                &counts,
                "/archive.ubuntu.com/ubuntu/pool/main/d/demo/demo_1_amd64.deb"
            ),
            1
        );
        assert_eq!(
            fetch(&proxy, "/apt/ubuntu/pool/main/b/bad/bad_1_amd64.deb")
                .await
                .0,
            502
        );
        // The same pool path on a different origin has no expectation yet.
        for _ in 0..2 {
            assert_eq!(
                fetch(
                    &proxy,
                    &deb.replace("/apt/ubuntu/", "/apt/ubuntu-security/")
                )
                .await,
                (200, CRATE.to_vec())
            );
        }
        assert_eq!(
            count(
                &counts,
                "/security.ubuntu.com/ubuntu/pool/main/d/demo/demo_1_amd64.deb"
            ),
            2
        );
        assert_eq!(stats.verify_failed.load(Ordering::SeqCst), 1);
        assert_eq!(store::stats(dir.path()).blobs, 1);
    });
}

#[test]
fn pypi_cache_write_failure_preserves_verification_and_serves_good_wheel() {
    runtime().block_on(async {
        let (upstream, _) = spawn_upstream(ecosystem_origin()).await;
        let (proxy, _, dir) = start(&upstream, Routes::builtin()).await;
        assert_eq!(fetch(&proxy, "/pypi/simple/demo/").await.0, 200);

        // Block blob publication even when the test runs as root.
        let digest = sha256_hex(WHEEL);
        std::fs::write(dir.path().join("blobs").join(&digest[..2]), b"blocked").unwrap();
        assert_eq!(
            fetch(&proxy, "/pypi-files/p/demo-1.whl").await,
            (200, WHEEL.to_vec())
        );
        assert_eq!(fetch(&proxy, "/pypi-files/p/bad-1.whl").await.0, 502);
        assert_eq!(store::stats(dir.path()).blobs, 0);
    });
}

#[test]
fn go_client_verifies_zip_and_falls_back_after_proxy_error() {
    let Some(go) = soldr_core::core::EnvKey::SoldrTestGo.get_os() else {
        return;
    };
    use std::{process::Command, time::Duration};

    let zip = go_fixture_zip();
    let sums = concat!(
        "example.com/m v1.0.0 h1:/kqd+G8UY+4kXWKHJylHdbPzSt9MgI5kv8xO4Stm/6o=\n",
        "example.com/m v1.0.0/go.mod h1:1PQX3PQCTSLmC0Te0lhrf6lEdhjhPdh+cAdXyv/CpD0=\n",
    );
    runtime().block_on(async {
        let origin: Handler = Arc::new(move |path, _| {
            let body = match path.strip_prefix("/proxy.golang.org").unwrap_or(path) {
                "/example.com/m/@v/v1.0.0.zip" => &zip,
                "/example.com/m/@v/v1.0.0.mod" => b"module example.com/m\n\ngo 1.20\n".as_slice(),
                "/example.com/m/@v/v1.0.0.info" => br#"{"Version":"v1.0.0"}"#.as_slice(),
                _ => return (404, vec![], vec![]),
            };
            (200, vec![], body.to_vec())
        });
        let (upstream, counts) = spawn_upstream(origin).await;
        let store = kernal_api::fs::TemporaryDirectory::new().unwrap();
        std::fs::write(store.path().join("go.sum"), sums).unwrap();
        let proxy = Proxy::bind(
            "127.0.0.1:0".parse().unwrap(),
            store.path().to_path_buf(),
            Some(upstream.clone()),
        )
        .await
        .unwrap();
        let addr = proxy.local_addr().unwrap();
        tokio::spawn(proxy.serve());
        let proxy = addr.to_string();
        let (broken_origin, failures) =
            spawn_upstream(Arc::new(|_, _| (502, vec![], vec![]))).await;
        let (broken_proxy, _, _broken_store) = start(&broken_origin, Routes::builtin()).await;

        for (mirror, sum) in [
            (
                format!("http://{broken_proxy}/go|{upstream}"),
                sums.to_owned(),
            ),
            (format!("http://{proxy}/go"), sums.to_owned()),
            (format!("http://{proxy}/go"), sums.to_owned()),
            (
                format!("http://{proxy}/go"),
                sums.replace(
                    "h1:/kqd+G8UY+4kXWKHJylHdbPzSt9MgI5kv8xO4Stm/6o=",
                    "h1:f4SRa+po1bizVBRILq0xip08+JTWY84w/ec6c6hNMmY=",
                ),
            ),
        ] {
            let success = sum == sums;
            let go = go.clone();
            let output = tokio::task::spawn_blocking(move || {
                let dir = kernal_api::fs::TemporaryDirectory::new().unwrap();
                std::fs::write(
                    dir.path().join("go.mod"),
                    "module example.net/test\n\ngo 1.20\n\nrequire example.com/m v1.0.0\n",
                )
                .unwrap();
                std::fs::write(dir.path().join("go.sum"), sum).unwrap();
                let mut command = Command::new(go);
                command
                    .current_dir(dir.path())
                    .args(["mod", "download", "-json", "example.com/m"])
                    .env_key(soldr_core::core::EnvKey::Goenv, "off")
                    .env_key(soldr_core::core::EnvKey::Goflags, "")
                    .env_key(soldr_core::core::EnvKey::Gotoolchain, "local")
                    .env_key(soldr_core::core::EnvKey::Gowork, "off")
                    .env_key(soldr_core::core::EnvKey::Goprivate, "")
                    .env_key(soldr_core::core::EnvKey::Gonoproxy, "none")
                    .env_key(soldr_core::core::EnvKey::Gonosumdb, "example.com")
                    .env_key(soldr_core::core::EnvKey::Goproxy, mirror)
                    .env_key(
                        soldr_core::core::EnvKey::Gomodcache,
                        dir.path().join("modcache"),
                    );
                crate::platform::wait::output_for(&mut command, Duration::from_secs(30)).unwrap()
            })
            .await
            .unwrap();
            let stdout = String::from_utf8_lossy(&output.stdout);
            let stderr = String::from_utf8_lossy(&output.stderr);
            assert_eq!(output.status.success(), success, "{stdout}\n{stderr}");
            if !success {
                assert!(stderr.contains("checksum mismatch"), "{stdout}\n{stderr}");
            }
        }
        assert!(count(&failures, "/proxy.golang.org/example.com/m/@v/v1.0.0.info") > 0);
        assert_eq!(
            count(&counts, "/proxy.golang.org/example.com/m/@v/v1.0.0.zip"),
            1
        );
        assert_eq!(count(&counts, "/example.com/m/@v/v1.0.0.zip"), 1);
        assert_eq!(store::stats(store.path()).blobs, 2);
    });
}

fn go_fixture_zip() -> Vec<u8> {
    use base64::Engine as _;
    // A two-file example.com/m@v1.0.0 module ZIP and its trusted go.sum pins.
    base64::engine::general_purpose::STANDARD
        .decode(concat!(
            "UEsDBBQAAAAIAAAAIQDTII8yIAAAAB4AAAAbAAAAZXhhbXBsZS5jb20vbUB2MS4wLjAvZ28ubW9k",
            "y81PKc1JVUitSMwtyEnVS87P1c/l4krPVzDUMzLgAgBQSwMEFAAAAAgAAAAhAMkNh2UMAAAACgAA",
            "ABkAAABleGFtcGxlLmNvbS9tQHYxLjAuMC9tLmdvK0hMzk5MT1XI5QIAUEsBAhQDFAAAAAgAAAAh",
            "ANMgjzIgAAAAHgAAABsAAAAAAAAAAAAAAIABAAAAAGV4YW1wbGUuY29tL21AdjEuMC4wL2dvLm1v",
            "ZFBLAQIUAxQAAAAIAAAAIQDJDYdlDAAAAAoAAAAZAAAAAAAAAAAAAACAAVkAAABleGFtcGxlLmNv",
            "bS9tQHYxLjAuMC9tLmdvUEsFBgAAAAACAAIAkAAAAJwAAAAAAA==",
        ))
        .unwrap()
}

#[test]
fn go_sum_verifies_before_caching() {
    runtime().block_on(async {
        let zip = go_fixture_zip();
        let upstream: Handler = Arc::new(move |path, _| {
            let body = if path.ends_with(".zip") {
                zip.as_slice()
            } else if path.contains("v1.0.1") {
                b"tampered".as_slice()
            } else {
                b"module example.com/m\n\ngo 1.20\n".as_slice()
            };
            (200, vec![], body.to_vec())
        });
        let (upstream, counts) = spawn_upstream(upstream).await;
        let dir = kernal_api::fs::TemporaryDirectory::new().unwrap();
        let sum = "h1:1PQX3PQCTSLmC0Te0lhrf6lEdhjhPdh+cAdXyv/CpD0=";
        let zip_sum = "h1:/kqd+G8UY+4kXWKHJylHdbPzSt9MgI5kv8xO4Stm/6o=";
        std::fs::write(
            dir.path().join("go.sum"),
            format!("example.com/m v1.0.0/go.mod {sum}\nexample.com/m v1.0.1/go.mod {sum}\nexample.com/m v1.0.0 {zip_sum}\nexample.com/m v1.0.1 {sum}\n"),
        )
        .unwrap();
        let proxy = Proxy::bind(
            "127.0.0.1:0".parse().unwrap(),
            dir.path().to_path_buf(),
            Some(upstream),
        )
        .await
        .unwrap();
        let addr = proxy.local_addr().unwrap().to_string();
        tokio::spawn(proxy.serve());

        for suffix in ["mod", "zip"] {
            let invalid = format!("/go/example.com/m/@v/v1.0.1.{suffix}");
            assert_eq!(fetch(&addr, &invalid).await.0, 502);
        }
        assert_eq!(store::stats(dir.path()).blobs, 0);
        for suffix in ["mod", "zip"] {
            let valid = format!("/go/example.com/m/@v/v1.0.0.{suffix}");
            for result in ["miss", "hit"] {
                let (status, head, _) = fetch_with(&addr, &valid, "").await;
                assert_eq!(status, 200);
                assert!(head.contains(&format!("x-soldr-cache: {result}")), "{head}");
            }
            assert_eq!(count(&counts, &format!("/proxy.golang.org/example.com/m/@v/v1.0.0.{suffix}")), 1);
        }
        assert_eq!(store::stats(dir.path()).blobs, 2);
    });
}
