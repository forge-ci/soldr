//! forge-ci/soldr#4315: `SOLDR_DOWNLOAD_MIRROR` routes downloads through a
//! node-local mirror as `<mirror>/<host>/<path>`, and sha256 verification
//! still rejects whatever the mirror serves.
//!
//! The fake mirror is a loopback listener; strict mode is on in the
//! end-to-end tests so a missed rewrite can never fall back to a real host.

use std::sync::{Arc, Mutex, MutexGuard};

use kernal_api::rt::tokio::io::{AsyncReadExt, AsyncWriteExt};
use kernal_api::rt::tokio::net::TcpListener;

use super::catalogue_model::Part;
use super::catalogue_transport::materialize_catalogue_part;

/// sha256("hello mirror\n")
const GOOD_BODY: &[u8] = b"hello mirror\n";

#[derive(Clone, Debug)]
struct Seen {
    path: String,
    authorization: bool,
}

/// Serve `body` for every request and record each request line's path.
async fn spawn_mirror(body: &[u8]) -> (String, Arc<Mutex<Vec<Seen>>>) {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let base = format!("http://{}", listener.local_addr().unwrap());
    let seen = Arc::new(Mutex::new(Vec::new()));
    let record = Arc::clone(&seen);
    let body = body.to_vec();
    kernal_api::rt::tokio::spawn(async move {
        while let Ok((mut socket, _)) = listener.accept().await {
            // Read the whole request head: closing with unread bytes makes
            // Windows (and wine) reset the connection under the client.
            let mut request = Vec::new();
            let mut chunk = [0u8; 2048];
            while !request.windows(4).any(|window| window == b"\r\n\r\n") {
                match socket.read(&mut chunk).await {
                    Ok(0) | Err(_) => break,
                    Ok(read) => request.extend_from_slice(&chunk[..read]),
                }
            }
            let text = String::from_utf8_lossy(&request).to_string();
            let path = text.split_whitespace().nth(1).unwrap_or("").to_owned();
            let authorization = text.to_ascii_lowercase().contains("\r\nauthorization:");
            record
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .push(Seen {
                    path,
                    authorization,
                });
            let head = format!(
                "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                body.len()
            );
            let _ = socket.write_all(head.as_bytes()).await;
            let _ = socket.write_all(&body).await;
            let _ = socket.shutdown().await;
        }
    });
    (base, seen)
}

fn sha256_hex(bytes: &[u8]) -> String {
    let mut hasher = kernal_api::hash::Sha256Hasher::new();
    hasher.update(bytes);
    hasher.finalize().to_hex()
}

fn part(url: &str) -> Part {
    Part {
        number: 1,
        size_bytes: GOOD_BODY.len() as u64,
        sha256: sha256_hex(GOOD_BODY),
        urls: vec![url.to_owned()],
    }
}

const ORIGIN_URL: &str = "https://github.com/forge-ci/mirror-fixture/releases/download/v1/part.bin";

/// The mirror variables are process-global and `cargo test` runs these tests
/// as threads of one process: serialize them on the shared process-env lock,
/// and restore/clear the variables when each test ends.
use soldr_core::test_util::TEST_PROCESS_ENV_LOCK as ENV_LOCK;

pub(crate) struct MirrorEnv(
    #[expect(dead_code, reason = "held for RAII lock duration until Drop")]
    Option<MutexGuard<'static, ()>>,
);

impl MirrorEnv {
    pub(crate) fn set(mirror: &str, strict: bool) -> Self {
        let guard = ENV_LOCK
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        Self::apply(mirror, strict);
        Self(Some(guard))
    }

    /// Configure mirror env vars when the caller already holds
    /// `TEST_PROCESS_ENV_LOCK` (avoids re-locking the non-reentrant mutex).
    pub(crate) fn set_locked(mirror: &str, strict: bool, _lock: &MutexGuard<'static, ()>) -> Self {
        Self::apply(mirror, strict);
        Self(None)
    }

    fn apply(mirror: &str, strict: bool) {
        soldr_core::core::EnvKey::SoldrDownloadMirror.set_var(mirror);
        if strict {
            soldr_core::core::EnvKey::SoldrDownloadMirrorStrict.set_var("1");
        } else {
            soldr_core::core::EnvKey::SoldrDownloadMirrorStrict.remove_var();
        }
    }

    /// Hold the same lock with no mirror set, for a test that must reach its
    /// own server.
    pub(crate) fn unset() -> Self {
        let guard = ENV_LOCK
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        soldr_core::core::EnvKey::SoldrDownloadMirror.remove_var();
        soldr_core::core::EnvKey::SoldrDownloadMirrorStrict.remove_var();
        Self(Some(guard))
    }
}

impl Drop for MirrorEnv {
    fn drop(&mut self) {
        soldr_core::core::EnvKey::SoldrDownloadMirror.remove_var();
        soldr_core::core::EnvKey::SoldrDownloadMirrorStrict.remove_var();
    }
}

fn runtime() -> kernal_api::rt::tokio::runtime::Runtime {
    kernal_api::rt::tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .unwrap()
}

#[test]
fn catalogue_part_download_hits_the_mirror_not_the_origin() {
    runtime().block_on(async {
        let (mirror, seen) = spawn_mirror(GOOD_BODY).await;
        let _env = MirrorEnv::set(&mirror, true);
        let cache = kernal_api::fs::TemporaryDirectory::new().unwrap();
        std::fs::create_dir_all(cache.path().join("parts")).unwrap();
        let asset = materialize_catalogue_part(cache.path(), &part(ORIGIN_URL))
            .await
            .expect("a mirror serving the right bytes installs");
        assert_eq!(asset.sha256(), sha256_hex(GOOD_BODY));
        let seen = seen
            .lock()
            .unwrap_or_else(std::sync::PoisonError::into_inner)
            .clone();
        assert_eq!(seen.len(), 1, "exactly one mirror request: {seen:?}");
        assert_eq!(
            seen[0].path,
            "/github.com/forge-ci/mirror-fixture/releases/download/v1/part.bin"
        );
        assert!(!seen[0].authorization, "no credentials reach the mirror");
    });
}

#[test]
fn tampered_mirror_bytes_fail_sha256_and_install_nothing() {
    runtime().block_on(async {
        let (mirror, seen) = spawn_mirror(b"hello MIRROR\n").await;
        let _env = MirrorEnv::set(&mirror, true);
        let cache = kernal_api::fs::TemporaryDirectory::new().unwrap();
        std::fs::create_dir_all(cache.path().join("parts")).unwrap();
        let expected = part(ORIGIN_URL);
        let error = materialize_catalogue_part(cache.path(), &expected)
            .await
            .expect_err("tampered bytes must be rejected");
        let text = error.to_string();
        assert!(text.contains("integrity"), "{text}");
        assert!(text.contains(&mirror), "error names the mirror: {text}");
        assert!(!cache.path().join("parts").join(&expected.sha256).exists());
        assert!(
            !seen
                .lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .is_empty(),
            "the mirror was asked"
        );
    });
}

#[test]
fn credentialed_and_non_get_requests_never_use_the_mirror() {
    let _env = MirrorEnv::set("http://127.0.0.1:9", false);
    let client = super::super::stream_download::asset_http_client("mirror policy test").unwrap();
    let get = super::super::stream_download::get_request(&client, ORIGIN_URL);
    assert_eq!(
        get.mirror_target().unwrap().as_deref(),
        Some("http://127.0.0.1:9/github.com/forge-ci/mirror-fixture/releases/download/v1/part.bin")
    );
    let authed =
        super::super::stream_download::get_request(&client, ORIGIN_URL).bearer_auth("secret");
    assert_eq!(authed.mirror_target().unwrap(), None);
    let post = super::super::stream_download::post_request(&client, ORIGIN_URL);
    assert_eq!(post.mirror_target().unwrap(), None);
}

#[test]
fn public_http_mirror_is_rejected_before_any_request() {
    let _env = MirrorEnv::set("http://mirror.example.com", false);
    let client = super::super::stream_download::asset_http_client("mirror policy test").unwrap();
    let error = super::super::stream_download::get_request(&client, ORIGIN_URL)
        .mirror_target()
        .expect_err("public http mirror must be refused");
    assert!(error.to_string().contains("plain http"), "{error}");
}

#[test]
fn strict_mode_does_not_fall_back_when_the_mirror_is_down() {
    runtime().block_on(async {
        // Bind then drop: the port is closed, so the mirror is "down".
        let port = std::net::TcpListener::bind("127.0.0.1:0")
            .unwrap()
            .local_addr()
            .unwrap()
            .port();
        let _env = MirrorEnv::set(&format!("http://127.0.0.1:{port}"), true);
        let cache = kernal_api::fs::TemporaryDirectory::new().unwrap();
        std::fs::create_dir_all(cache.path().join("parts")).unwrap();
        let error = materialize_catalogue_part(cache.path(), &part(ORIGIN_URL))
            .await
            .expect_err("strict mode must not reach the origin");
        assert!(
            error.to_string().contains(&format!("127.0.0.1:{port}")),
            "{error}"
        );
    });
}

#[test]
fn catalogue_zccache_reuses_tree_without_another_mirror_request() {
    use kernal_api::archive::streaming;
    use std::fs;

    use super::catalogue_model::{AssetTransport, ManifestEntry};
    use crate::core::{ScopeId, SoldrPaths, TargetTriple};

    let contents = b"zccache fixture";
    let encoder = streaming::ZstdEncoder::new(Vec::new(), 1).unwrap();
    let mut tar = streaming::TarBuilder::new(encoder);
    let mut header = streaming::TarHeader::new_gnu();
    header.set_size(contents.len() as u64);
    header.set_mode(0o755);
    header.set_cksum();
    tar.append_data(&mut header, "zccache", contents.as_slice())
        .unwrap();
    let bytes = tar.into_inner().unwrap().finish().unwrap();
    runtime().block_on(async {
        let (mirror, seen) = spawn_mirror(&bytes).await;
        let _env = MirrorEnv::set(&mirror, true);
        let root = kernal_api::fs::TemporaryDirectory::new().unwrap();
        let paths = SoldrPaths::with_root(root.path().to_path_buf());
        let scoped = paths.scoped(&ScopeId::sanitize("second").unwrap());
        let digest = sha256_hex(&bytes);
        let size_bytes = bytes.len() as u64;
        let entry = ManifestEntry {
            owner: "forge-ci".into(),
            repo: "zccache".into(),
            tag: "v1".into(),
            asset: "zccache.tar.zst".into(),
            transport: AssetTransport::Multipart {
                parts: vec![Part {
                    number: 1,
                    size_bytes,
                    sha256: digest.clone(),
                    urls: vec![ORIGIN_URL.into()],
                }],
            },
            sha256: digest,
            size_bytes,
            min_client_version: None,
            source_path: None,
        };
        let target = TargetTriple::host().unwrap();
        for install_paths in [&paths, &scoped] {
            let binary = crate::fetch::archive::extract_catalogue_asset_with_pin(
                install_paths,
                "zccache",
                "1",
                &entry,
                &target,
                &["zccache"],
            )
            .await
            .unwrap();
            assert_eq!(fs::read(binary).unwrap(), contents);
        }
        assert_eq!(
            seen.lock()
                .unwrap_or_else(std::sync::PoisonError::into_inner)
                .len(),
            1
        );
        let stats: serde_json::Value =
            serde_json::from_slice(&fs::read(root.path().join("proxy/trees/stats.json")).unwrap())
                .unwrap();
        assert_eq!(stats["extract_misses"], 1);
        assert_eq!(stats["extract_hits"], 1);
    });
}
