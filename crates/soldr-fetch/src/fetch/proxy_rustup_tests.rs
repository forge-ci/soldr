//! forge-ci/soldr#4316 acceptance 1: `rustup-init` installs a toolchain
//! through `soldr proxy` with the built-in routes, and a second install from
//! an empty `RUSTUP_HOME` takes every component from the store.
//!
//! Needs the network and ~100 MB, so it runs only with
//! `SOLDR_PROXY_NETWORK_TESTS=1`.

use kernal_api::rt::tokio;
use std::process::Command;
use std::sync::atomic::Ordering;

use crate::fetch::proxy::{routes::Routes, store, Proxy};

fn enabled() -> bool {
    std::env::var("SOLDR_PROXY_NETWORK_TESTS").is_ok_and(|value| value == "1")
}

fn install(base: &str, rustup_init: &std::path::Path) {
    let homes = kernal_api::fs::TemporaryDirectory::new().unwrap();
    // rustup is the test subject here, not a toolchain command soldr wraps.
    let status = Command::new(rustup_init)
        .args(["-y", "--no-modify-path", "--profile", "minimal"])
        .args(["--default-toolchain", "1.85.0"])
        .env("RUSTUP_HOME", homes.path().join("rustup"))
        .env("CARGO_HOME", homes.path().join("cargo"))
        .env("RUSTUP_DIST_SERVER", format!("{base}/static.rust-lang.org"))
        .env(
            "RUSTUP_UPDATE_ROOT",
            format!("{base}/static.rust-lang.org/rustup"),
        )
        .status()
        .expect("run rustup-init");
    assert!(status.success(), "rustup-init through the proxy");
    assert!(homes.path().join("cargo/bin").is_dir());
}

/// A blocking `GET <path>` against the proxy (plain http, `Connection: close`).
fn http_get(base: &str, path: &str) -> Vec<u8> {
    use std::io::{Read, Write};
    let addr = base.trim_start_matches("http://");
    let mut socket = std::net::TcpStream::connect(addr).unwrap();
    write!(socket, "GET {path} HTTP/1.1\r\nHost: {addr}\r\n\r\n").unwrap();
    let mut response = Vec::new();
    socket.read_to_end(&mut response).unwrap();
    let split = response
        .windows(4)
        .position(|window| window == b"\r\n\r\n")
        .expect("response head");
    assert!(
        response.starts_with(b"HTTP/1.1 200"),
        "rustup-init via proxy"
    );
    response.split_off(split + 4)
}

#[test]
fn rustup_installs_through_the_proxy() {
    if !enabled() {
        eprintln!("skipped: set SOLDR_PROXY_NETWORK_TESTS=1");
        return;
    }
    let runtime = tokio::runtime::Runtime::new().unwrap();
    let dir = kernal_api::fs::TemporaryDirectory::new().unwrap();
    let proxy = runtime
        .block_on(Proxy::bind_with_routes(
            "127.0.0.1:0".parse().unwrap(),
            dir.path().to_path_buf(),
            None,
            Routes::builtin(),
        ))
        .unwrap();
    let base = format!("http://{}", proxy.local_addr().unwrap());
    let stats = proxy.stats();
    runtime.spawn(proxy.serve());

    let init = dir
        .path()
        .join(format!("rustup-init{}", std::env::consts::EXE_SUFFIX));
    let bytes = http_get(
        &base,
        &format!(
            "/static.rust-lang.org/rustup/dist/{}/rustup-init{}",
            crate::fetch::rustup_init::rustup_init_host_triple().unwrap(),
            std::env::consts::EXE_SUFFIX
        ),
    );
    std::fs::write(&init, bytes).unwrap();
    crate::platform::fs::permissions::make_executable(&init).unwrap();

    install(&base, &init);
    let first = store::stats(dir.path());
    assert!(first.blobs >= 2, "components stored: {first:?}");
    let fetches = stats.upstream_fetches.load(Ordering::SeqCst);
    let hits = stats.hits.load(Ordering::SeqCst) + stats.index_hits.load(Ordering::SeqCst);

    install(&base, &init);
    let second = store::stats(dir.path());
    assert_eq!(
        second.blobs, first.blobs,
        "no new blobs on the second install"
    );
    assert!(
        stats.index_hits.load(Ordering::SeqCst) + stats.hits.load(Ordering::SeqCst)
            >= hits + first.blobs as u64,
        "components served from the store"
    );
    // Only mutable manifests may go upstream again.
    let refetched = stats.upstream_fetches.load(Ordering::SeqCst) - fetches;
    assert!(
        refetched <= 4,
        "second install refetched {refetched} objects"
    );
}
