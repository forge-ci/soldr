//! forge-ci/soldr#4316 acceptance 1: `rustup-init` installs a toolchain
//! through `soldr proxy` with the built-in routes, and a second install from
//! an empty `RUSTUP_HOME` takes every component from the store.
//!
//! Needs the network and ~100 MB, so it runs only with
//! `SOLDR_PROXY_NETWORK_TESTS=1`.

use kernal_api::rt::tokio;
use soldr_core::core::CommandEnvExt as _;
use std::process::Command;
use std::sync::atomic::Ordering;

use crate::fetch::proxy::{routes::Routes, store, Proxy};

fn enabled() -> bool {
    soldr_core::core::EnvKey::SoldrProxyNetworkTests
        .var()
        .is_ok_and(|value| value == "1")
}

fn install(base: &str, rustup_init: &std::path::Path) {
    let homes = kernal_api::fs::TemporaryDirectory::new().unwrap();
    // rustup is the test subject here, not a toolchain command soldr wraps.
    let status = Command::new(rustup_init)
        .args(["-y", "--no-modify-path", "--profile", "minimal"])
        .args(["--default-toolchain", "1.85.0"])
        .env_key(
            soldr_core::core::EnvKey::RustupHome,
            homes.path().join("rustup"),
        )
        .env_key(
            soldr_core::core::EnvKey::CargoHome,
            homes.path().join("cargo"),
        )
        .env_key(
            soldr_core::core::EnvKey::RustupDistServer,
            format!("{base}/static.rust-lang.org"),
        )
        .env_key(
            soldr_core::core::EnvKey::RustupUpdateRoot,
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

mod offline {
    use super::super::proxy_ops_tests::spawn_upstream;
    use super::*;
    use crate::fetch::proxy::store::sha256_hex;
    use kernal_api::archive::streaming;
    use std::collections::HashMap;
    use std::io::Write;
    use std::path::Path;
    use std::sync::Arc;
    use std::time::Duration;

    const HOST: &str = "x86_64-unknown-linux-gnu";
    const MSVC: &str = "x86_64-pc-windows-msvc";
    const VERSION: &str = "1.98.1";
    const DATE: &str = "2026-09-03";
    const XWIN: &str =
        "/github.com/forge-ci/soldr-toolchain/releases/download/fixture/xwin-cache.tar.zst";
    const RUSTC: &[u8] = b"#!/bin/sh\necho 'rustc 1.98.1 (fixture)'\n";

    fn tar(entries: &[(&str, &[u8])]) -> Vec<u8> {
        let mut archive = streaming::TarBuilder::new(Vec::new());
        for (path, bytes) in entries {
            let mut header = streaming::TarHeader::new_gnu();
            header.set_size(bytes.len() as u64);
            header.set_mode(0o755);
            header.set_cksum();
            archive.append_data(&mut header, path, *bytes).unwrap();
        }
        archive.into_inner().unwrap()
    }

    fn component(name: &str, file: &str) -> Vec<u8> {
        let bytes = tar(&[
            ("fixture/rust-installer-version", b"3\n"),
            ("fixture/components", format!("{name}\n").as_bytes()),
            (
                &format!("fixture/{name}/manifest.in"),
                format!("file:{file}\n").as_bytes(),
            ),
            (&format!("fixture/{name}/{file}"), RUSTC),
        ]);
        let mut gz = streaming::GzEncoder::new(Vec::new(), streaming::GzipCompression::fast());
        gz.write_all(&bytes).unwrap();
        gz.finish().unwrap()
    }

    fn insert_with_sidecar(origin: &mut HashMap<String, Vec<u8>>, path: &str, bytes: Vec<u8>) {
        origin.insert(format!("{path}.sha256"), sha256_hex(&bytes).into_bytes());
        origin.insert(path.to_owned(), bytes);
    }

    fn rustup_origin() -> HashMap<String, Vec<u8>> {
        let mut origin = HashMap::new();
        let mut manifest = format!(
            "manifest-version = '2'\ndate = '{DATE}'\n\
             [profiles]\nminimal = ['rustc', 'cargo', 'rust-std']\n\
             [pkg.rust]\nversion = '{VERSION}'\n\
             [pkg.rust.target.{HOST}]\navailable = true\nurl = ''\nhash = ''\n\
             components = [{{pkg = 'rustc', target = '{HOST}'}}, \
             {{pkg = 'cargo', target = '{HOST}'}}, {{pkg = 'rust-std', target = '{HOST}'}}]\n\
             extensions = [{{pkg = 'rust-std', target = '{MSVC}'}}]\n"
        );
        for package in ["rustc", "cargo", "rust-std"] {
            manifest.push_str(&format!("[pkg.{package}]\nversion = '{VERSION}'\n"));
            let targets = if package == "rust-std" {
                &[HOST, MSVC][..]
            } else {
                &[HOST][..]
            };
            for target in targets {
                let name = if package == "rust-std" {
                    format!("{package}-{target}")
                } else {
                    package.to_owned()
                };
                let file = match package {
                    "rustc" => "bin/rustc".to_owned(),
                    "cargo" => "bin/cargo".to_owned(),
                    _ => format!("lib/rustlib/{target}/lib/libstd.rlib"),
                };
                let bytes = component(&name, &file);
                let path = format!("/dist/{DATE}/{package}-{VERSION}-{target}.tar.gz");
                manifest.push_str(&format!(
                    "[pkg.{package}.target.{target}]\navailable = true\n\
                     url = 'https://static.rust-lang.org{path}'\nhash = '{}'\n",
                    sha256_hex(&bytes)
                ));
                insert_with_sidecar(&mut origin, &format!("/static.rust-lang.org{path}"), bytes);
            }
        }
        insert_with_sidecar(
            &mut origin,
            &format!("/static.rust-lang.org/dist/channel-rust-{VERSION}.toml"),
            manifest.into_bytes(),
        );
        origin
    }

    fn install_fixture(rustup: &Path, base: &str, home: &Path) {
        for args in [
            &[
                "toolchain",
                "install",
                VERSION,
                "--profile",
                "minimal",
                "--no-self-update",
            ][..],
            &["target", "add", MSVC, "--toolchain", VERSION],
        ] {
            let mut command = Command::new(rustup);
            command
                .args(args)
                .current_dir(home)
                .env_remove_key(soldr_core::core::EnvKey::RustupToolchain)
                .env_key(soldr_core::core::EnvKey::RustupHome, home.join("rustup"))
                .env_key(soldr_core::core::EnvKey::CargoHome, home.join("cargo"))
                .env_key(
                    soldr_core::core::EnvKey::RustupDistServer,
                    format!("{base}/rustup"),
                )
                .env_key(
                    soldr_core::core::EnvKey::RustupUpdateRoot,
                    format!("{base}/rustup/rustup"),
                );
            let output = crate::platform::wait::output_for(&mut command, Duration::from_secs(30))
                .expect("run the rustup fixture install");
            assert!(
                output.status.success(),
                "{args:?}: {}",
                String::from_utf8_lossy(&output.stderr)
            );
        }
        let toolchain = home.join(format!("rustup/toolchains/{VERSION}-{HOST}"));
        assert!(toolchain.join("bin/rustc").is_file());
        assert!(toolchain.join("bin/cargo").is_file());
        for target in [HOST, MSVC] {
            assert!(toolchain
                .join(format!("lib/rustlib/{target}/lib/libstd.rlib"))
                .is_file());
        }
    }

    #[test]
    fn warm_rustup_1_98_1_and_msvc_install_uses_no_origin_requests() {
        if !crate::fetch::rustup_init::rustup_init_host_triple().is_ok_and(|triple| triple == HOST)
        {
            return;
        }
        let rustup =
            crate::fetch::rustup_init::discover_rustup(&crate::core::SoldrPaths::new().unwrap())
                .expect("the Rust test toolchain needs rustup");
        let mut archive = streaming::ZstdEncoder::new(Vec::new(), 1).unwrap();
        archive
            .write_all(&tar(&[("xwin/sdk/include/fixture.h", b"fixture")]))
            .unwrap();
        let xwin = archive.finish().unwrap();
        let checksum = sha256_hex(&xwin);
        let mut origin = rustup_origin();
        origin.insert(XWIN.to_owned(), xwin);
        let runtime = tokio::runtime::Runtime::new().unwrap();
        let dir = kernal_api::fs::TemporaryDirectory::new().unwrap();
        let (proxy, counts) = runtime.block_on(async {
            let (upstream, counts) = spawn_upstream(Arc::new(move |path, _| {
                origin
                    .get(path)
                    .map_or_else(|| (404, vec![], vec![]), |body| (200, vec![], body.clone()))
            }))
            .await;
            let proxy = Proxy::bind_with_routes(
                "127.0.0.1:0".parse().unwrap(),
                dir.path().to_path_buf(),
                Some(upstream),
                Routes::builtin(),
            )
            .await
            .unwrap();
            let addr = proxy.local_addr().unwrap();
            tokio::spawn(proxy.serve());
            (addr.to_string(), counts)
        });
        let install_both = || {
            let home = kernal_api::fs::TemporaryDirectory::new().unwrap();
            install_fixture(&rustup, &format!("http://{proxy}"), home.path());
            // Catalogue downloads supply their pinned digest to the mirror.
            let (status, _, body) = runtime.block_on(super::super::proxy_eco_tests::fetch_with(
                &proxy,
                XWIN,
                &format!("x-soldr-sha256: {checksum}\r\n"),
            ));
            assert_eq!(status, 200);
            let decoded = streaming::ZstdDecoder::new(body.as_slice()).unwrap();
            streaming::TarArchive::new(decoded)
                .unpack(home.path())
                .unwrap();
            assert_eq!(
                std::fs::read(home.path().join("xwin/sdk/include/fixture.h")).unwrap(),
                b"fixture"
            );
        };
        install_both();
        let cold = counts.lock().unwrap().clone();
        assert_eq!(cold.get(XWIN), Some(&1));
        assert_eq!(
            cold.keys().filter(|path| path.ends_with(".tar.gz")).count(),
            4
        );
        install_both();
        assert_eq!(
            *counts.lock().unwrap(),
            cold,
            "warm install reached the origin"
        );
    }
}
