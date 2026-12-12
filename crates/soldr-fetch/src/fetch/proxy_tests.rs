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
async fn spawn_upstream(body: impl Into<Arc<[u8]>>, delay: Duration) -> (String, Arc<AtomicUsize>) {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let base = format!("http://{}", listener.local_addr().unwrap());
    let count = Arc::new(AtomicUsize::new(0));
    let seen = Arc::clone(&count);
    let body = body.into();
    kernal_api::rt::tokio::spawn(async move {
        while let Ok((mut socket, _)) = listener.accept().await {
            seen.fetch_add(1, Ordering::SeqCst);
            let body = Arc::clone(&body);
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
                let _ = socket.write_all(&body).await;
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
    part_at(ORIGIN_URL)
}

fn part_at(url: &str) -> Part {
    Part {
        number: 1,
        size_bytes: BODY.len() as u64,
        sha256: sha256_hex(BODY),
        urls: vec![url.to_owned()],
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
    client_download_part(part()).await
}

async fn client_download_part(part: Part) -> Result<Vec<u8>, crate::core::SoldrError> {
    let cache = kernal_api::fs::TemporaryDirectory::new().unwrap();
    std::fs::create_dir_all(cache.path().join("parts")).unwrap();
    let asset = materialize_catalogue_part(cache.path(), &part).await?;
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
fn warm_proxy_keeps_second_slot_catalogue_store_payload_free() {
    use super::catalogue_model::{AssetTransport, ManifestEntry};
    use super::catalogue_transport::materialize_catalogue_entry;
    use crate::core::SoldrPaths;

    let _guard = TREE_ENV_LOCK
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    runtime().block_on(async {
        let _trees = TreeEnv::set("SOLDR_EXTRACT_CACHE_DIR", "off");
        let (upstream, count) = spawn_upstream(BODY, Duration::ZERO).await;
        let (mirror, stats, store) = start_proxy(&upstream).await;
        let _mirror = MirrorEnv::set(&mirror, true);
        let first = kernal_api::fs::TemporaryDirectory::new().unwrap();
        let second = kernal_api::fs::TemporaryDirectory::new().unwrap();
        let part = part();
        let entry = ManifestEntry {
            asset: "fixture.tar.zst".into(),
            sha256: part.sha256.clone(),
            size_bytes: part.size_bytes,
            transport: AssetTransport::Multipart { parts: vec![part] },
            owner: "forge-ci".into(),
            repo: "proxy-fixture".into(),
            tag: "v1".into(),
            min_client_version: None,
            source_path: None,
        };
        let first_paths = SoldrPaths::with_root(first.path().to_owned());
        let second_paths = SoldrPaths::with_root(second.path().to_owned());
        let _disabled = TreeEnv::set("SOLDR_STORE_READ_THROUGH", "0");
        let asset = materialize_catalogue_entry(&first_paths, &entry)
            .await
            .unwrap();
        assert_eq!(std::fs::read(asset.path()).unwrap(), BODY);
        assert!(first_paths
            .cache
            .join("catalogue-v2/assets")
            .join(&entry.sha256)
            .is_file());

        let _enabled = TreeEnv::set("SOLDR_STORE_READ_THROUGH", "1");
        let asset = materialize_catalogue_entry(&second_paths, &entry)
            .await
            .unwrap();
        assert_eq!(std::fs::read(asset.path()).unwrap(), BODY);
        let direct = ManifestEntry {
            transport: AssetTransport::Direct {
                urls: vec![ORIGIN_URL.into()],
            },
            ..entry.clone()
        };
        let asset = materialize_catalogue_entry(&second_paths, &direct)
            .await
            .unwrap();
        assert_eq!(std::fs::read(asset.path()).unwrap(), BODY);
        assert_eq!(count.load(Ordering::SeqCst), 1);
        assert_eq!(stats.hits.load(Ordering::SeqCst), 2);
        assert_eq!(stored_blobs(store.path()), 1);

        for kind in ["assets", "parts"] {
            assert!(
                !second_paths
                    .cache
                    .join("catalogue-v2")
                    .join(kind)
                    .join(&entry.sha256)
                    .exists(),
                "second slot persisted a private {kind} payload"
            );
        }
    });
}

#[test]
fn read_through_tree_materialization_leaves_shared_tree_and_metadata_untouched() {
    use super::catalogue_model::{AssetTransport, ManifestEntry};
    use crate::core::SoldrPaths;
    use crate::fetch::extract_cache::{self, Profile};

    let _guard = TREE_ENV_LOCK
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    runtime().block_on(async {
        let shared = kernal_api::fs::TemporaryDirectory::new().unwrap();
        let slot = kernal_api::fs::TemporaryDirectory::new().unwrap();
        let paths = SoldrPaths::with_root(slot.path().to_owned());
        let destination = kernal_api::fs::TemporaryDirectory::new().unwrap();
        let entry = ManifestEntry {
            owner: "forge-ci".into(),
            repo: "proxy-fixture".into(),
            tag: "v1".into(),
            asset: "bundle.tar.zst".into(),
            transport: AssetTransport::Direct { urls: Vec::new() },
            sha256: sha256_hex(BODY),
            size_bytes: BODY.len() as u64,
            min_client_version: None,
            source_path: None,
        };
        let extractor = "syslib-tar-zst/1";
        let options = extract_cache::tar_options();
        let profile = Profile::new(&entry.sha256, extractor, options);
        let published = shared.path().join("v1").join(profile.key());
        assert!(extract_cache::populate(shared.path(), profile, |tree| {
            std::fs::write(tree.join("payload"), BODY)?;
            Ok(())
        })
        .unwrap());
        let stamp = published.join("stamp.json");
        let before = std::fs::read(&stamp).unwrap();
        let counters = shared.path().join("stats.json");
        let before_counters = std::fs::read(&counters).ok();
        let _mirror = MirrorEnv::set("", false);
        let _tree = TreeEnv::set("SOLDR_EXTRACT_CACHE_DIR", shared.path());
        let _enabled = TreeEnv::set("SOLDR_STORE_READ_THROUGH", "1");

        extract_cache::catalogue(
            &paths,
            &entry,
            extractor,
            options,
            destination.path(),
            |_, _| panic!("a warm shared tree needs no download or extraction"),
        )
        .await
        .unwrap();
        let payload = destination.path().join("payload");
        assert_eq!(std::fs::read(&payload).unwrap(), BODY);
        assert!(!crate::platform::fs::identity::same_file(
            &payload,
            &published.join("tree/payload"),
        ));
        assert_eq!(std::fs::read(stamp).unwrap(), before);
        assert_eq!(std::fs::read(counters).ok(), before_counters);
        assert!(!paths.cache.join("catalogue-v2").exists());
        assert!(!paths.root.join("proxy").exists());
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
        let (upstream, count) =
            spawn_upstream(b"tampered bytes!\n".as_slice(), Duration::ZERO).await;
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

/// forge-ci/soldr#4808: the soldr-toolchain bundles live on
/// `media.githubusercontent.com`; the proxy serves, verifies and stores them.
const MEDIA_URL: &str = "https://media.githubusercontent.com/media/zackees/soldr-toolchain/assets/xwin-cache/1/bundle.tar.zst";

#[test]
fn media_githubusercontent_is_read_through_and_stored() {
    runtime().block_on(async {
        let (upstream, count) = spawn_upstream(BODY, Duration::ZERO).await;
        let (mirror, _stats, store) = start_proxy(&upstream).await;
        let _env = MirrorEnv::set(&mirror, true);
        let first = client_download_part(part_at(MEDIA_URL))
            .await
            .expect("first");
        let second = client_download_part(part_at(MEDIA_URL))
            .await
            .expect("second");
        assert_eq!(first, BODY);
        assert_eq!(first, second);
        assert_eq!(count.load(Ordering::SeqCst), 1, "one upstream fetch");
        assert_eq!(stored_blobs(store.path()), 1);
    });
}

#[test]
fn media_githubusercontent_bad_sha256_is_rejected() {
    runtime().block_on(async {
        let (upstream, _count) =
            spawn_upstream(b"tampered bytes!\n".as_slice(), Duration::ZERO).await;
        let (mirror, stats, store) = start_proxy(&upstream).await;
        let _env = MirrorEnv::set(&mirror, true);
        assert!(client_download_part(part_at(MEDIA_URL)).await.is_err());
        assert!(stats.verify_failed.load(Ordering::SeqCst) >= 1);
        assert_eq!(stored_blobs(store.path()), 0, "nothing stored");
    });
}

const TREE_URL: &str =
    "https://forge-ci.github.io/soldr-toolchain/assets/zstd/1/linux-x64-gnu/bundle.tar.zst";

fn tree_archive() -> &'static [u8] {
    use kernal_api::archive::streaming::{TarBuilder, TarHeader, ZstdEncoder};
    static ARCHIVE: std::sync::OnceLock<Vec<u8>> = std::sync::OnceLock::new();
    ARCHIVE.get_or_init(|| {
        let mut tar = TarBuilder::new(ZstdEncoder::new(Vec::new(), 1).unwrap());
        let mut header = TarHeader::new_gnu();
        header.set_size(BODY.len() as u64);
        header.set_mode(0o644);
        header.set_cksum();
        tar.append_data(&mut header, "payload", BODY).unwrap();
        tar.into_inner().unwrap().finish().unwrap()
    })
}

#[test]
fn extracted_tree_digest_matches_on_tmpfs_and_btrfs() {
    use crate::platform::host::facts::{os, HostOs};

    if os() != HostOs::Linux {
        eprintln!("skipped: btrfs/tmpfs comparison requires Linux");
        return;
    }
    let mounts = std::fs::read_to_string("/proc/self/mounts").unwrap();
    let mount_types: Vec<_> = mounts
        .lines()
        .filter_map(|line| {
            let mut fields = line.split_whitespace().skip(1);
            Some((std::path::Path::new(fields.next()?), fields.next()?))
        })
        .collect();
    let filesystem = |path: &std::path::Path| {
        mount_types
            .iter()
            .filter(|(mount, _)| path.starts_with(mount))
            .max_by_key(|(mount, _)| mount.components().count())
            .map(|(_, kind)| *kind)
    };
    let cwd = std::env::current_dir().unwrap();
    let btrfs = std::iter::once(cwd.as_path())
        .chain(mount_types.iter().map(|(mount, _)| *mount))
        .filter(|path| filesystem(path) == Some("btrfs"))
        .find_map(|path| kernal_api::fs::TemporaryDirectory::new_in(path).ok());
    let Some(btrfs) = btrfs else {
        eprintln!("skipped: no writable btrfs mount");
        return;
    };
    let shm = std::path::Path::new("/dev/shm");
    assert_eq!(filesystem(shm), Some("tmpfs"));
    let tmpfs = kernal_api::fs::TemporaryDirectory::new_in(shm).unwrap();
    assert_eq!(
        published_digest(tmpfs.path()),
        published_digest(btrfs.path())
    );
}

fn published_digest(root: &std::path::Path) -> String {
    use crate::fetch::{extract_cache, syslib_common};

    let archive = tree_archive();
    let profile = extract_cache::Profile::new(
        &sha256_hex(archive),
        "syslib-tar-zst/1",
        extract_cache::tar_options(),
    );
    let key = profile.key();
    assert!(extract_cache::populate(root, profile, |tree| {
        syslib_common::extract_tar_zst(archive, tree)
    })
    .unwrap());
    let stamp = std::fs::read(root.join("v1").join(key).join("stamp.json")).unwrap();
    let stamp: serde_json::Value = serde_json::from_slice(&stamp).unwrap();
    stamp["tree_sha256"].as_str().unwrap().to_owned()
}

async fn tree_request(mirror: &str, digest: Option<&str>) -> Vec<u8> {
    let addr = mirror.strip_prefix("http://").unwrap();
    let target = TREE_URL.strip_prefix("https:/").unwrap();
    let mut socket = kernal_api::rt::tokio::net::TcpStream::connect(addr)
        .await
        .unwrap();
    let header = digest.map_or_else(String::new, |digest| {
        format!("x-soldr-sha256: {digest}\r\n")
    });
    socket
        .write_all(format!("GET {target} HTTP/1.1\r\nHost: {addr}\r\n{header}\r\n").as_bytes())
        .await
        .unwrap();
    let mut response = Vec::new();
    socket.read_to_end(&mut response).await.unwrap();
    assert!(response.starts_with(b"HTTP/1.1 200 "));
    let end = response
        .windows(4)
        .position(|part| part == b"\r\n\r\n")
        .unwrap();
    response.split_off(end + 4)
}

async fn background_tree_case(archive: &'static [u8], requests: usize, succeeds: bool) {
    let digest = sha256_hex(archive);
    let catalogue = serde_json::json!({
        "entries": [{
            "owner": "forge-ci", "repo": "soldr-toolchain", "tag": "v1",
            "asset": "bundle.tar.zst", "url": TREE_URL, "sha256": digest,
        }]
    });
    let (catalogue_url, _) =
        spawn_upstream(catalogue.to_string().into_bytes(), Duration::ZERO).await;
    let _catalogue = TreeEnv::set("SOLDR_TOOLCHAIN_CATALOGUE_URL", &catalogue_url);
    let (upstream, count) = spawn_upstream(archive, Duration::ZERO).await;
    let (mirror, stats, store) = start_proxy(&upstream).await;
    let mut fetches = kernal_api::rt::tokio::task::JoinSet::new();
    for _ in 0..requests {
        let (mirror, digest) = (mirror.clone(), digest.clone());
        fetches.spawn(async move { tree_request(&mirror, Some(&digest)).await });
    }
    while let Some(bytes) = fetches.join_next().await {
        assert_eq!(bytes.unwrap(), archive);
    }
    assert_eq!(count.load(Ordering::SeqCst), 1);
    let counter = if succeeds {
        "tree_extracted"
    } else {
        "tree_extract_failed"
    };
    kernal_api::rt::tokio::time::timeout(Duration::from_secs(15), async {
        loop {
            let stats = std::fs::read(store.path().join("stats.json")).unwrap_or_default();
            let value: serde_json::Value = serde_json::from_slice(&stats).unwrap_or_default();
            if value[counter] == 1 {
                break;
            }
            kernal_api::rt::tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .expect("one background extraction outcome");
    if succeeds {
        assert_read_only_tree(&mirror, &stats, store.path()).await;
    } else {
        assert_eq!(tree_request(&mirror, Some(&digest)).await, archive);
        assert_eq!(count.load(Ordering::SeqCst), 1);
        assert_eq!(stats.tree_extract_failed.load(Ordering::Relaxed), 1);
    }
}

async fn assert_read_only_tree(mirror: &str, stats: &ProxyStats, store: &std::path::Path) {
    let trees = std::fs::read_dir(store.join("trees/v1")).unwrap();
    let trees: Vec<_> = trees.map(|entry| entry.unwrap().path()).collect();
    assert_eq!(trees.len(), 1);
    assert_eq!(stats.tree_extracted.load(Ordering::Relaxed), 1);
    assert_eq!(stats.tree_extract_failed.load(Ordering::Relaxed), 0);
    // Block write access at the lock path even when the test runs as root.
    let root = store.join("trees");
    let key = trees[0].file_name().unwrap().to_str().unwrap();
    let lock = root.join("locks").join(format!("{key}.lock"));
    std::fs::rename(&lock, root.join("original.lock")).unwrap();
    std::fs::create_dir_all(&lock).unwrap();
    let stamp_path = trees[0].join("stamp.json");
    let stamp = std::fs::read(&stamp_path).unwrap();
    let manifest: serde_json::Value = serde_json::from_slice(&stamp).unwrap();
    assert_eq!(
        manifest["tree_sha256"].as_str().map(str::len),
        Some(64),
        "published tree must carry its canonical digest"
    );
    let _mirror = MirrorEnv::set(mirror, true);
    let index = super::get_or_fetch().await;
    let dest = kernal_api::fs::TemporaryDirectory::new().unwrap();
    crate::fetch::extract_cache::catalogue_at(
        Some(&root),
        &crate::core::SoldrPaths::new().unwrap(),
        &index.entries[0],
        "syslib-tar-zst/1",
        crate::fetch::extract_cache::tar_options(),
        dest.path(),
        |_, _| panic!("a read-only hit must not decompress"),
    )
    .await
    .unwrap();
    assert_eq!(std::fs::read(dest.path().join("payload")).unwrap(), BODY);
    assert_eq!(std::fs::read(stamp_path).unwrap(), stamp);
    assert_eq!(stats.tree_hits.load(Ordering::Relaxed), 1);
    assert_eq!(tree_hit_status(mirror, "bogus", 0).await, 400);
    assert_eq!(tree_hit_status(mirror, key, 1024 * 1024).await, 400);
    assert_eq!(stats.tree_hits.load(Ordering::Relaxed), 1);
    kernal_api::rt::tokio::time::timeout(Duration::from_secs(5), async {
        loop {
            let counters = std::fs::read(store.join("stats.json")).unwrap_or_default();
            let counters: serde_json::Value = serde_json::from_slice(&counters).unwrap_or_default();
            if counters["tree_hits"] == 1 {
                break;
            }
            kernal_api::rt::tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .expect("tree_hits persisted to stats.json");
}

/// Serializes tests that temporarily override process-global
/// `SOLDR_TOOLCHAIN_CATALOGUE_URL` under plain multi-threaded `cargo test`
/// (soldr#4550).
static TREE_ENV_LOCK: std::sync::Mutex<()> = std::sync::Mutex::new(());

#[test]
fn background_tree_from_one_verified_fetch() {
    let _guard = TREE_ENV_LOCK
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    runtime().block_on(background_tree_case(tree_archive(), 1, true));
}

#[test]
fn background_tree_coalesces_concurrent_fetches() {
    let _guard = TREE_ENV_LOCK
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    runtime().block_on(background_tree_case(tree_archive(), 8, true));
}

#[test]
fn background_tree_failure_preserves_blob() {
    let _guard = TREE_ENV_LOCK
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    runtime().block_on(background_tree_case(BODY, 1, false));
}

#[test]
fn background_tree_ignores_stream_only_archives() {
    runtime().block_on(async {
        let (upstream, count) = spawn_upstream(tree_archive(), Duration::ZERO).await;
        let (mirror, stats, store) = start_proxy(&upstream).await;
        assert_eq!(tree_request(&mirror, None).await, tree_archive());
        assert_eq!(count.load(Ordering::Relaxed), 1);
        assert_eq!(stored_blobs(store.path()), 0);
        assert_eq!(stats.tree_extracted.load(Ordering::Relaxed), 0);
        assert!(!store.path().join("trees/v1").exists());
    });
}

// Nextest runs these tests in separate processes.
struct TreeEnv(&'static str, Option<std::ffi::OsString>);

impl TreeEnv {
    fn set(name: &'static str, value: impl AsRef<std::ffi::OsStr>) -> Self {
        let previous = std::env::var_os(name);
        std::env::set_var(name, value);
        Self(name, previous)
    }
}

impl Drop for TreeEnv {
    fn drop(&mut self) {
        if let Some(previous) = self.1.take() {
            std::env::set_var(self.0, previous);
        } else {
            std::env::remove_var(self.0);
        }
    }
}

async fn tree_hit_status(mirror: &str, key: &str, length: usize) -> u16 {
    let addr = mirror.strip_prefix("http://").unwrap();
    let mut socket = kernal_api::rt::tokio::net::TcpStream::connect(addr)
        .await
        .unwrap();
    socket
        .write_all(
            format!("POST /_soldr/tree-hit/{key} HTTP/1.1\r\nHost: {addr}\r\nContent-Length: {length}\r\n\r\n")
                .as_bytes(),
        )
        .await
        .unwrap();
    let mut response = String::new();
    socket.read_to_string(&mut response).await.unwrap();
    response.split_whitespace().nth(1).unwrap().parse().unwrap()
}
