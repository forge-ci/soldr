//! Authenticated downloads bypass the shared proxy cache (#4316).

use soldr_cli::core::CommandEnvExt as _;
use std::process::{Child, Command};

use kernal_api::rt::tokio::io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader};
use kernal_api::rt::tokio::net::{TcpListener, TcpStream};

const BODY: &str = "private-download-fixture";
const SECRET: &str = "proxy-test-credential";
const DIGEST: &str = "fd5db03916271302ff0b1cc52012cdd82b77f55103dd886d0a690ae277157dbe";
const PATH: &str = "/github.com/example/project/releases/download/v1/asset";

struct Proxy(Child);

impl Drop for Proxy {
    fn drop(&mut self) {
        let _ = self.0.kill();
        let _ = self.0.wait();
    }
}

async fn request(addr: &str, path: &str, extra: &str) -> String {
    let mut conn = TcpStream::connect(addr).await.unwrap();
    conn.write_all(
        format!("GET {path} HTTP/1.1\r\nHost: {addr}\r\nX-Soldr-Sha256: {DIGEST}\r\n{extra}\r\n")
            .as_bytes(),
    )
    .await
    .unwrap();
    let mut response = String::new();
    conn.read_to_string(&mut response).await.unwrap();
    response
}

async fn upstream(
    listener: TcpListener,
    seen: kernal_api::rt::tokio::sync::mpsc::UnboundedSender<String>,
) {
    while let Ok((conn, _)) = listener.accept().await {
        let mut conn = BufReader::new(conn);
        let mut head = String::new();
        while conn.read_line(&mut head).await.unwrap() > 0 && !head.ends_with("\r\n\r\n") {}
        let redirect = head.starts_with(&format!("GET {PATH}-redirect "));
        seen.send(head).unwrap();
        let response = if redirect {
            format!("HTTP/1.1 302 Found\r\nLocation: {PATH}?X-Amz-Signature={SECRET}\r\nContent-Length: 0\r\nConnection: close\r\n\r\n")
        } else {
            format!(
                "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{BODY}",
                BODY.len()
            )
        };
        conn.get_mut().write_all(response.as_bytes()).await.unwrap();
    }
}

fn cache_files(dir: &std::path::Path) -> Vec<std::path::PathBuf> {
    std::fs::read_dir(dir)
        .unwrap()
        .map(|entry| entry.unwrap().path())
        .flat_map(|path| {
            if path.is_dir() {
                cache_files(&path)
            } else {
                vec![path]
            }
        })
        .collect()
}

async fn start_proxy(
    origin: &str,
    store: &std::path::Path,
    log_path: &std::path::Path,
) -> (Proxy, String) {
    let log = std::fs::File::create(log_path).unwrap();
    let mut proxy = Proxy(
        Command::new(env!("CARGO_BIN_EXE_soldr"))
            .env_remove_key(soldr_cli::core::EnvKey::InSoldrPid)
            .args([
                "proxy",
                "serve",
                "--listen",
                "127.0.0.1:0",
                "--upstream",
                origin,
            ])
            .arg("--store")
            .arg(store)
            .stdout(log.try_clone().unwrap())
            .stderr(log)
            .spawn()
            .unwrap(),
    );
    let deadline = std::time::Instant::now() + std::time::Duration::from_secs(10);
    let addr = loop {
        assert!(
            std::time::Instant::now() < deadline,
            "proxy startup stalled"
        );
        let log = std::fs::read_to_string(log_path).unwrap();
        if let Some(addr) = log
            .lines()
            .find_map(|line| line.strip_prefix("soldr proxy listening at http://"))
        {
            break addr.to_owned();
        }
        assert!(proxy.0.try_wait().unwrap().is_none(), "{log}");
        kernal_api::rt::tokio::time::sleep(std::time::Duration::from_millis(20)).await;
    };
    (proxy, addr)
}

#[test]
fn authenticated_proxy_downloads_bypass_cache() {
    kernal_api::rt::tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .unwrap()
        .block_on(async {
            let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
            let origin = format!("http://{}", listener.local_addr().unwrap());
            let (seen, mut requests) = kernal_api::rt::tokio::sync::mpsc::unbounded_channel();
            kernal_api::rt::tokio::spawn(upstream(listener, seen));

            let temp = kernal_api::fs::TemporaryDirectory::new().unwrap();
            let store = temp.path().join("store");
            let log_path = temp.path().join("proxy.log");
            let (proxy, addr) = start_proxy(&origin, &store, &log_path).await;
            for (path, extra, marker) in [
                (
                    PATH.to_owned(),
                    format!("Authorization: Bearer {SECRET}\r\n"),
                    "authorization:",
                ),
                (
                    PATH.to_owned(),
                    format!("Cookie: session={SECRET}\r\n"),
                    "cookie:",
                ),
                (format!("{PATH}?sig={SECRET}"), String::new(), "sig="),
                (format!("{PATH}?token={SECRET}"), String::new(), "token="),
                (
                    format!("{PATH}?%74oken={SECRET}"),
                    String::new(),
                    "%74oken=",
                ),
                (
                    format!("{PATH}?X-Amz-Signature={SECRET}"),
                    String::new(),
                    "x-amz-signature=",
                ),
                (
                    format!("{PATH}-redirect"),
                    String::new(),
                    "x-amz-signature=",
                ),
            ] {
                for _ in 0..2 {
                    let response = request(&addr, &path, &extra).await;
                    if path.ends_with("-redirect") {
                        assert!(requests
                            .try_recv()
                            .unwrap()
                            .starts_with(&format!("GET {path} ")));
                    }
                    assert!(response.starts_with("HTTP/1.1 200 "), "{response}");
                    assert!(response.ends_with(BODY));
                    let head = requests.try_recv().unwrap().to_ascii_lowercase();
                    assert!(head.contains(marker) && head.contains(SECRET));
                }
                let files = cache_files(&store);
                assert!(
                    files.iter().all(|path| path.ends_with("quota.lock")),
                    "{files:?}"
                );
            }

            for _ in 0..2 {
                assert!(request(&addr, PATH, "").await.ends_with(BODY));
            }
            assert!(requests.try_recv().is_ok());
            assert!(requests.try_recv().is_err());
            assert!(!cache_files(&store.join("blobs")).is_empty());
            drop(proxy);
            let log = std::fs::read_to_string(log_path).unwrap();
            assert!(!log.contains(SECRET) && !log.contains(BODY), "{log}");
        });
}
