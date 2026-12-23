use super::*;
use std::collections::HashMap;
use std::io::{Read, Write};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::Mutex;

use sha2::{Digest, Sha256};

const HOST: &str = "x86_64-unknown-linux-gnu";

fn sha256(bytes: &[u8]) -> Sha256Hex {
    let raw: [u8; 32] = Sha256::digest(bytes).into();
    Sha256Hex::from_bytes(raw)
}

fn sha256_hex(bytes: &[u8]) -> String {
    sha256(bytes).to_hex()
}

/// A loopback dist server: one thread, `Connection: close`, no
/// `accept-ranges` (so every download is a single stream). Counts the
/// requests it serves per path.
struct DistServer {
    root: String,
    hits: Arc<Mutex<HashMap<String, usize>>>,
    total: Arc<AtomicUsize>,
}

impl DistServer {
    fn start(files: HashMap<String, Vec<u8>>) -> Self {
        let listener = std::net::TcpListener::bind("127.0.0.1:0").expect("bind");
        let root = format!("http://{}", listener.local_addr().expect("addr"));
        let hits = Arc::new(Mutex::new(HashMap::new()));
        let total = Arc::new(AtomicUsize::new(0));
        let (thread_hits, thread_total) = (Arc::clone(&hits), Arc::clone(&total));
        std::thread::spawn(move || {
            for stream in listener.incoming() {
                let Ok(mut stream) = stream else { continue };
                let mut request = Vec::new();
                let mut byte = [0u8; 1];
                while !request.ends_with(b"\r\n\r\n") {
                    if stream.read(&mut byte).unwrap_or(0) == 0 {
                        break;
                    }
                    request.push(byte[0]);
                }
                let line = String::from_utf8_lossy(&request);
                let path = line.split_whitespace().nth(1).unwrap_or("").to_string();
                thread_total.fetch_add(1, Ordering::SeqCst);
                *thread_hits.lock().unwrap().entry(path.clone()).or_insert(0) += 1;
                let (status, body) = match files.get(&path) {
                    Some(body) => ("200 OK", body.as_slice()),
                    None => ("404 Not Found", &b"missing"[..]),
                };
                let head = format!(
                    "HTTP/1.1 {status}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                    body.len()
                );
                let _ = stream.write_all(head.as_bytes());
                let _ = stream.write_all(body);
            }
        });
        Self { root, hits, total }
    }

    fn hits(&self, path: &str) -> usize {
        self.hits.lock().unwrap().get(path).copied().unwrap_or(0)
    }
}

struct Fixture {
    files: HashMap<String, Vec<u8>>,
    rustc: Vec<u8>,
    std_lib: Vec<u8>,
}

/// A dated nightly with two archives, its manifest and the manifest's
/// sidecar. `served_rustc` is what the server returns for the rustc archive;
/// the manifest always carries the hash of the true bytes.
fn fixture(served_rustc: Option<&[u8]>) -> Fixture {
    let rustc = b"rustc archive bytes".repeat(4096);
    let std_lib = b"rust-std archive bytes".repeat(1024);
    // The manifest names the public server; the dist-server override
    // rewrites it, as rustup does.
    let base = "https://static.rust-lang.org/dist/2026-08-15";
    let manifest = format!(
        r#"
manifest-version = "2"
date = "2026-08-15"
[pkg.rustc.target.{HOST}]
available = true
xz_url = "{base}/rustc-nightly-{HOST}.tar.xz"
xz_hash = "{}"
[pkg.rust-std.target.{HOST}]
available = true
xz_url = "{base}/rust-std-nightly-{HOST}.tar.xz"
xz_hash = "{}"
[pkg.rust.target.{HOST}]
available = true
components = [
  {{ pkg = "rustc", target = "{HOST}" }},
  {{ pkg = "rust-std", target = "{HOST}" }},
]
[profiles]
minimal = ["rustc", "rust-std"]
"#,
        sha256_hex(&rustc),
        sha256_hex(&std_lib),
    );
    let dir = "/dist/2026-08-15";
    let mut files = HashMap::new();
    files.insert(
        format!("{dir}/channel-rust-nightly.toml.sha256"),
        format!(
            "{}  channel-rust-nightly.toml\n",
            sha256_hex(manifest.as_bytes())
        )
        .into_bytes(),
    );
    files.insert(
        format!("{dir}/channel-rust-nightly.toml"),
        manifest.into_bytes(),
    );
    files.insert(
        format!("{dir}/rustc-nightly-{HOST}.tar.xz"),
        served_rustc.map_or_else(|| rustc.clone(), <[u8]>::to_vec),
    );
    files.insert(
        format!("{dir}/rust-std-nightly-{HOST}.tar.xz"),
        std_lib.clone(),
    );
    Fixture {
        files,
        rustc,
        std_lib,
    }
}

fn request() -> PlanRequest {
    PlanRequest {
        channel: "nightly-2026-08-15".to_string(),
        host: crate::core::TargetSpec::parse(HOST).unwrap(),
        profile: None,
        components: Vec::new(),
        targets: Vec::new(),
    }
}

fn run(server: &DistServer, home: &Path) -> Result<PreseedReport, SoldrError> {
    preseed_request_blocking(
        request(),
        Some(server.root.clone()),
        home.to_path_buf(),
        None,
        None,
    )
}

fn run_with_store(root: &str, home: &Path, store: &ArchiveStore) -> PreseedReport {
    preseed_request_blocking(
        request(),
        Some(root.to_string()),
        home.to_path_buf(),
        Some(store.clone()),
        None,
    )
    .unwrap()
}

/// soldr#4854: with a warm store, an install into a fresh home requests no
/// archive; the store survives the home's seeds being deleted; and with the
/// dist server unreachable the seeds are still restored, from the kept
/// manifest and archives.
#[test]
fn a_warm_store_seeds_a_fresh_home_without_requesting_an_archive() {
    let fixture = fixture(None);
    let server = DistServer::start(fixture.files.clone());
    let tmp = kernal_api::fs::TemporaryDirectory::new().unwrap();
    let store = ArchiveStore::new(tmp.path().join("store"), u64::MAX);
    let archives = [
        format!("/dist/2026-08-15/rustc-nightly-{HOST}.tar.xz"),
        format!("/dist/2026-08-15/rust-std-nightly-{HOST}.tar.xz"),
    ];
    let archive_hits =
        |server: &DistServer| -> usize { archives.iter().map(|path| server.hits(path)).sum() };

    let first = tmp.path().join("home-1");
    let cold = run_with_store(&server.root, &first, &store);
    assert_eq!((cold.seeded, cold.from_store), (2, 0));
    assert_eq!(archive_hits(&server), 2);
    // rustup empties downloads/ after its install.
    std::fs::remove_dir_all(first.join("downloads")).unwrap();

    let second = tmp.path().join("home-2");
    let warm = run_with_store(&server.root, &second, &store);
    assert_eq!((warm.seeded, warm.from_store, warm.failed.len()), (0, 2, 0));
    assert_eq!(
        archive_hits(&server),
        2,
        "no archive request with a warm store"
    );
    for bytes in [&fixture.rustc, &fixture.std_lib] {
        assert_eq!(
            &std::fs::read(seed_path(&second, &sha256(bytes))).unwrap(),
            bytes
        );
    }

    // Nothing listens here: the manifest and both archives come from the store.
    let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let dead = format!("http://{}", listener.local_addr().unwrap());
    drop(listener);
    let third = tmp.path().join("home-3");
    let offline = run_with_store(&dead, &third, &store);
    assert_eq!(
        (offline.seeded, offline.from_store, offline.failed.len()),
        (0, 2, 0)
    );
    assert!(seed_path(&third, &sha256(&fixture.rustc)).is_file());
}

/// The whole plan is in `downloads/`, under the names rustup looks for and
/// with the planned content, before rustup would start. A second pass
/// downloads no archive.
#[test]
fn the_whole_plan_is_seeded_and_a_second_pass_fetches_no_archive() {
    let fixture = fixture(None);
    let server = DistServer::start(fixture.files.clone());
    let home = kernal_api::fs::TemporaryDirectory::new().unwrap();

    let report = run(&server, home.path()).unwrap();
    assert_eq!(report.failed, Vec::new());
    assert_eq!((report.seeded, report.already_present), (2, 0));
    assert_eq!(
        report.seeded_bytes,
        (fixture.rustc.len() + fixture.std_lib.len()) as u64
    );
    for bytes in [&fixture.rustc, &fixture.std_lib] {
        let seed = seed_path(home.path(), &sha256(bytes));
        assert_eq!(&std::fs::read(&seed).unwrap(), bytes);
    }
    let leftovers: Vec<_> = std::fs::read_dir(home.path().join("downloads"))
        .unwrap()
        .filter_map(Result::ok)
        .filter(|entry| entry.path().extension().is_some())
        .collect();
    assert!(leftovers.is_empty(), "no .partial is left behind");

    let rustc_path = format!("/dist/2026-08-15/rustc-nightly-{HOST}.tar.xz");
    assert_eq!(server.hits(&rustc_path), 1);
    let again = run(&server, home.path()).unwrap();
    assert_eq!((again.seeded, again.already_present), (0, 2));
    assert_eq!(
        server.hits(&rustc_path),
        1,
        "a present seed is not fetched again"
    );
}

/// A body that does not hash to the manifest's value is never promoted; the
/// other archive is still seeded and the pass does not fail.
#[test]
fn a_corrupted_body_promotes_no_seed() {
    let fixture = fixture(Some(b"tampered"));
    let server = DistServer::start(fixture.files.clone());
    let home = kernal_api::fs::TemporaryDirectory::new().unwrap();

    let report = run(&server, home.path()).unwrap();
    assert_eq!(report.seeded, 1);
    assert_eq!(report.failed.len(), 1);
    let (name, reason) = &report.failed[0];
    assert_eq!(name, &format!("rustc-nightly-{HOST}.tar.xz"));
    assert!(reason.contains("does not match"), "{reason}");
    assert!(!seed_path(home.path(), &sha256(&fixture.rustc)).exists());
    assert!(!seed_path(home.path(), &sha256(b"tampered")).exists());
    assert!(seed_path(home.path(), &sha256(&fixture.std_lib)).is_file());
}

/// A missing archive is reported, not fatal. A manifest that does not match
/// its sidecar yields no plan, and nothing is downloaded.
#[test]
fn a_missing_archive_is_reported_and_a_bad_manifest_seeds_nothing() {
    let mut fixture = fixture(None);
    fixture
        .files
        .remove(&format!("/dist/2026-08-15/rust-std-nightly-{HOST}.tar.xz"));
    let server = DistServer::start(fixture.files.clone());
    let home = kernal_api::fs::TemporaryDirectory::new().unwrap();
    let report = run(&server, home.path()).unwrap();
    assert_eq!(report.seeded, 1);
    assert_eq!(report.failed.len(), 1);

    let mut files = fixture.files;
    files.insert(
        "/dist/2026-08-15/channel-rust-nightly.toml.sha256".to_string(),
        format!("{}  channel-rust-nightly.toml\n", "0".repeat(64)).into_bytes(),
    );
    let server = DistServer::start(files);
    let home = kernal_api::fs::TemporaryDirectory::new().unwrap();
    let error = run(&server, home.path()).unwrap_err().to_string();
    assert!(error.contains("sidecar"), "{error}");
    assert!(!home.path().join("downloads").exists());
    assert_eq!(
        server.total.load(Ordering::SeqCst),
        2,
        "manifest and sidecar only"
    );
}
