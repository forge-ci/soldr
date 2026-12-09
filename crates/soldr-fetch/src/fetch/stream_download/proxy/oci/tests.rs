use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::Arc;
use std::time::{Duration, SystemTime};

use crate::fetch::proxy::store::{blob_path, sha256_hex};
use crate::fetch::proxy::Proxy;
use kernal_api::rt::tokio::io::{AsyncReadExt, AsyncWriteExt};
use kernal_api::rt::tokio::net::{TcpListener, TcpStream};

const BLOB: &[u8] = b"layer contents";
const OLD: &[u8] = br#"{"schemaVersion":2,"layers":[]}"#;
const NEW: &[u8] = br#"{"schemaVersion":2,"layers":[],"annotations":{"revision":"2"}}"#;
const MANIFEST: &str = "/v2/library/demo/manifests/latest";

type Reply = (u16, Vec<(&'static str, String)>, Vec<u8>);

fn runtime() -> kernal_api::rt::tokio::runtime::Runtime {
    kernal_api::rt::tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .unwrap()
}

async fn start(
    handler: impl Fn(&str, &str) -> Reply + Send + Sync + 'static,
) -> (String, kernal_api::fs::TemporaryDirectory) {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let upstream = format!("http://{}", listener.local_addr().unwrap());
    let handler = Arc::new(handler);
    kernal_api::rt::tokio::spawn(async move {
        while let Ok((socket, _)) = listener.accept().await {
            kernal_api::rt::tokio::spawn(serve_origin(socket, Arc::clone(&handler)));
        }
    });
    let dir = kernal_api::fs::TemporaryDirectory::new().unwrap();
    let proxy = Proxy::bind(
        "127.0.0.1:0".parse().unwrap(),
        dir.path().to_path_buf(),
        Some(upstream),
    )
    .await
    .unwrap();
    let addr = proxy.local_addr().unwrap().to_string();
    kernal_api::rt::tokio::spawn(proxy.serve());
    (addr, dir)
}

async fn serve_origin(mut socket: TcpStream, handler: Arc<impl Fn(&str, &str) -> Reply>) {
    let request = super::super::read_head(&mut socket).await.unwrap();
    let (status, headers, body) = handler(
        &request.target,
        request.header("authorization").unwrap_or(""),
    );
    let mut head = format!(
        "HTTP/1.1 {status} Registry\r\nContent-Length: {}\r\nConnection: close\r\n",
        body.len()
    );
    for (name, value) in headers {
        head.push_str(&format!("{name}: {value}\r\n"));
    }
    head.push_str("\r\n");
    let _ = socket.write_all(head.as_bytes()).await;
    if request.method != "HEAD" {
        let _ = socket.write_all(&body).await;
    }
}

async fn request(addr: &str, method: &str, target: &str, headers: &str) -> (u16, String, Vec<u8>) {
    let mut socket = TcpStream::connect(addr).await.unwrap();
    socket
        .write_all(
            format!("{method} {target} HTTP/1.1\r\nHost: {addr}\r\n{headers}\r\n").as_bytes(),
        )
        .await
        .unwrap();
    let mut response = Vec::new();
    socket.read_to_end(&mut response).await.unwrap();
    let split = response.windows(4).position(|w| w == b"\r\n\r\n").unwrap();
    let head = String::from_utf8_lossy(&response[..split]).to_ascii_lowercase();
    (
        head.split(' ').nth(1).unwrap().parse().unwrap(),
        head,
        response[split + 4..].to_vec(),
    )
}

fn blob_target(digest: &str) -> String {
    format!("/v2/library/demo/blobs/sha256:{digest}")
}

#[test]
fn oci_repeat_pull_uses_no_upstream_blob_bytes() {
    runtime().block_on(async {
        let bytes = Arc::new(AtomicUsize::new(0));
        let sent = Arc::clone(&bytes);
        let (addr, dir) = start(move |path, authorization| {
            if path.starts_with("/auth.docker.io/token?") {
                assert!(path.contains("scope=repository:library/demo:pull"));
                return (200, vec![], br#"{"token":"test-token"}"#.to_vec());
            }
            if authorization != "Bearer test-token" {
                return (401, vec![("www-authenticate", "Bearer realm=\"https://auth.docker.io/token\",service=\"registry.docker.io\"".into())], vec![]);
            }
            if path.contains("/blobs/") {
                sent.fetch_add(BLOB.len(), Ordering::Relaxed);
                return (200, vec![], BLOB.to_vec());
            }
            (200, vec![("content-type", "application/vnd.oci.image.manifest.v1+json".into())], OLD.to_vec())
        })
        .await;
        let digest = sha256_hex(BLOB);
        let target = blob_target(&digest);
        assert_eq!(request(&addr, "GET", "/v2/", "").await.0, 200);
        assert_eq!(request(&addr, "GET", MANIFEST, "").await.2, OLD);
        assert_eq!(request(&addr, "GET", &target, "").await.2, BLOB);
        assert_eq!(bytes.swap(0, Ordering::Relaxed), BLOB.len());
        let (status, head, body) = request(&addr, "HEAD", &target, "").await;
        assert_eq!(status, 200);
        assert!(head.contains(&format!("docker-content-digest: sha256:{digest}")));
        assert!(body.is_empty());
        assert_eq!(request(&addr, "GET", MANIFEST, "").await.2, OLD);
        assert_eq!(request(&addr, "GET", &target, "").await.2, BLOB);
        assert_eq!(bytes.load(Ordering::Relaxed), 0);
        assert_eq!(std::fs::read(blob_path(dir.path(), &digest)).unwrap(), BLOB);
    });
}

#[test]
fn oci_corrupt_blob_is_rejected() {
    runtime().block_on(async {
        let (addr, dir) = start(|_, _| (200, vec![], b"corrupt".to_vec())).await;
        let digest = sha256_hex(BLOB);
        let (status, _, body) = request(&addr, "GET", &blob_target(&digest), "").await;
        assert_eq!(status, 502);
        assert!(body.is_empty());
        assert!(!blob_path(dir.path(), &digest).exists());
    });
}

#[test]
fn oci_tag_move_is_picked_up_after_ttl() {
    runtime().block_on(async {
        let moved = Arc::new(AtomicBool::new(false));
        let origin = Arc::clone(&moved);
        let (addr, dir) = start(move |_, _| {
            let body = if origin.load(Ordering::Relaxed) {
                NEW
            } else {
                OLD
            };
            (200, vec![], body.to_vec())
        })
        .await;
        let target = format!("/oci/docker.io{MANIFEST}");
        assert_eq!(request(&addr, "GET", &target, "").await.2, OLD);
        moved.store(true, Ordering::Relaxed);
        assert_eq!(request(&addr, "GET", &target, "").await.2, OLD);
        for entry in std::fs::read_dir(dir.path().join("oci")).unwrap() {
            let file = std::fs::File::options()
                .write(true)
                .open(entry.unwrap().path())
                .unwrap();
            file.set_modified(SystemTime::now() - Duration::from_secs(61))
                .unwrap();
        }
        assert_eq!(request(&addr, "GET", &target, "").await.2, NEW);
        let target = format!("/v2/library/demo/manifests/sha256:{}", sha256_hex(OLD));
        assert_eq!(request(&addr, "GET", &target, "").await.2, OLD);
    });
}

#[test]
fn oci_credentialed_pull_streams_without_caching() {
    runtime().block_on(async {
        let (addr, dir) = start(|path, authorization| {
            assert!(path.starts_with("/ghcr.io/v2/"));
            if authorization == "Bearer private-token" {
                return (200, vec![], BLOB.to_vec());
            }
            (
                401,
                vec![("www-authenticate", "Basic realm=\"registry\"".into())],
                vec![],
            )
        })
        .await;
        let digest = sha256_hex(BLOB);
        let target = format!("/oci/ghcr.io{}?ns=ghcr.io", blob_target(&digest));
        let (status, _, body) = request(
            &addr,
            "GET",
            &target,
            "Authorization: Bearer private-token\r\n",
        )
        .await;
        assert_eq!(status, 200);
        assert_eq!(body, BLOB);
        assert!(!blob_path(dir.path(), &digest).exists());
        let (status, head, _) = request(&addr, "GET", &target, "").await;
        assert_eq!(status, 401);
        assert!(head.contains("www-authenticate: basic"));
        assert_eq!(request(&addr, "PUT", &target, "").await.0, 405);
    });
}

#[test]
fn oci_ghcr_digest_pull_verifies_and_caches_anonymous_content() {
    runtime().block_on(async {
        let fetches = Arc::new(AtomicUsize::new(0));
        let origin_fetches = Arc::clone(&fetches);
        let digest = sha256_hex(BLOB);
        let valid = blob_target(&digest);
        let origin_valid = format!("/ghcr.io{valid}");
        let (addr, dir) = start(move |path, authorization| {
            if path == "/ghcr.io/token?service=ghcr.io&scope=repository:library/demo:pull" {
                assert!(authorization.is_empty());
                return (200, vec![], br#"{"token":"anonymous"}"#.to_vec());
            }
            if authorization != "Bearer anonymous" {
                return (
                    401,
                    vec![(
                        "www-authenticate",
                        "Bearer realm=\"https://ghcr.io/token\"".into(),
                    )],
                    vec![],
                );
            }
            origin_fetches.fetch_add(1, Ordering::Relaxed);
            assert!(!path.contains('?'));
            let body = if path == origin_valid {
                BLOB
            } else {
                b"corrupt"
            };
            (200, vec![], body.to_vec())
        })
        .await;

        let target = format!("/oci/ghcr.io{valid}?ns=ghcr.io");
        for _ in 0..2 {
            let (status, _, body) = request(&addr, "GET", &target, "").await;
            assert_eq!(status, 200);
            assert_eq!(sha256_hex(&body), digest);
        }
        assert_eq!(fetches.load(Ordering::Relaxed), 1);
        assert_eq!(std::fs::read(blob_path(dir.path(), &digest)).unwrap(), BLOB);
        let bad_digest = sha256_hex(b"expected");
        let target = format!("/oci/ghcr.io{}?ns=ghcr.io", blob_target(&bad_digest));
        assert_eq!(request(&addr, "GET", &target, "").await.0, 502);
        assert!(!blob_path(dir.path(), &bad_digest).exists());
    });
}
