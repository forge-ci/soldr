//! Counting-mirror coverage for Rustup-managed scoped installs.

use crate::common::isolated_soldr_command;
use kernal_api::archive::streaming;
use soldr_cli::fetch::proxy::store::sha256_hex;
use std::collections::HashMap;
use std::fs;
use std::io::Write;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::Arc;
use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};

const HOST: &str = "x86_64-unknown-linux-gnu";
const MSVC: &str = "x86_64-pc-windows-msvc";
const VERSION: &str = "1.98.1";
const DATE: &str = "2026-09-03";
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
         extensions = [{{pkg = 'rust-std', target = '{MSVC}'}}, {{pkg = 'rustfmt', target = '{HOST}'}}]\n"
    );
    for package in ["rustc", "cargo", "rust-std", "rustfmt"] {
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
                "rustfmt" => "bin/rustfmt".to_owned(),
                _ => format!("lib/rustlib/{target}/lib/libstd.rlib"),
            };
            let bytes = component(&name, &file);
            let path = format!("/dist/{DATE}/{package}-{VERSION}-{target}.tar.gz");
            manifest.push_str(&format!(
                "[pkg.{package}.target.{target}]\navailable = true\n\
                 url = 'https://static.rust-lang.org{path}'\nhash = '{}'\n",
                sha256_hex(&bytes)
            ));
            insert_with_sidecar(&mut origin, &path, bytes);
        }
    }
    insert_with_sidecar(
        &mut origin,
        &format!("/dist/channel-rust-{VERSION}.toml"),
        manifest.into_bytes(),
    );
    origin
}

fn counting_mirror(
    runtime: &tokio::runtime::Runtime,
    archives: Arc<AtomicUsize>,
    corrupt_response: Arc<AtomicBool>,
) -> String {
    runtime.block_on(async {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        let origin = rustup_origin();
        tokio::spawn(async move {
            while let Ok((socket, _)) = listener.accept().await {
                let mut socket = BufReader::new(socket);
                let mut line = String::new();
                if socket.read_line(&mut line).await.is_err() {
                    continue;
                }
                let path = line.split_whitespace().nth(1).unwrap_or_default();
                if path.ends_with(".tar.gz") {
                    archives.fetch_add(1, Ordering::Relaxed);
                }
                let (status, body) = origin
                    .get(path)
                    .map_or(("404 Not Found", b"".as_slice()), |body| {
                        ("200 OK", body.as_slice())
                    });
                let mut body = body.to_vec();
                if path.contains("/rustfmt-")
                    && path.ends_with(".tar.gz")
                    && corrupt_response.load(Ordering::Relaxed)
                {
                    body[0] ^= 1;
                }
                loop {
                    line.clear();
                    if socket.read_line(&mut line).await.unwrap_or(0) == 0 || line == "\r\n" {
                        break;
                    }
                }
                let header = format!(
                    "HTTP/1.1 {status}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                    body.len()
                );
                let _ = socket.get_mut().write_all(header.as_bytes()).await;
                let _ = socket.get_mut().write_all(&body).await;
            }
        });
        format!("http://{address}")
    })
}

fn assert_installed(prefix: &std::path::Path) {
    assert_eq!(fs::read(prefix.join("bin/rustfmt")).unwrap(), RUSTC);
    assert!(prefix
        .join(format!("lib/rustlib/{MSVC}/lib/libstd.rlib"))
        .is_file());
    let components = fs::read_to_string(prefix.join("lib/rustlib/components")).unwrap();
    assert!(components
        .lines()
        .any(|component| component == "rustfmt" || component.starts_with("rustfmt-")));
    let target_component = format!("rust-std-{MSVC}");
    assert!(components
        .lines()
        .any(|component| component == target_component));
}

#[test]
fn warm_scope_reuses_registered_rustfmt_and_target_without_archives() {
    if !soldr_cli::fetch::rustup_init::rustup_init_host_triple().is_ok_and(|triple| triple == HOST)
    {
        return;
    }
    let rustup = soldr_cli::fetch::discover_rustup(&soldr_cli::core::SoldrPaths::new().unwrap())
        .expect("the Rust test toolchain needs rustup");
    let fixture = tempfile::tempdir().unwrap();
    let base = fixture.path().join("soldr");
    let cache = fixture.path().join("trees");
    let workspace = fixture.path().join("workspace");
    fs::create_dir(&workspace).unwrap();
    fs::write(
        workspace.join("rust-toolchain.toml"),
        format!(
            "[toolchain]\nchannel = '{VERSION}'\ncomponents = ['rustfmt']\ntargets = ['{MSVC}']\n"
        ),
    )
    .unwrap();

    let runtime = tokio::runtime::Runtime::new().unwrap();
    let archives = Arc::new(AtomicUsize::new(0));
    let corrupt_response = Arc::new(AtomicBool::new(false));
    let mirror = counting_mirror(
        &runtime,
        Arc::clone(&archives),
        Arc::clone(&corrupt_response),
    );

    let install = |scope: &str, expect_success: bool| {
        let destination = base.join("scopes").join(scope).join("rustup");
        let output = soldr_platform::wait::output_for(
            isolated_soldr_command()
                .args(["toolchain", "prepare"])
                .current_dir(&workspace)
                .env("SOLDR_CACHE_DIR", &base)
                .env("SOLDR_EXTRACT_CACHE_DIR", &cache)
                .env("SOLDR_SCOPE", scope)
                .env("SOLDR_TEST_RUSTUP_BIN", &rustup)
                .env("RUSTUP_HOME", &destination)
                .env("RUSTUP_DIST_SERVER", &mirror)
                .env("SOLDR_DOWNLOAD_MIRROR", &mirror)
                .env_remove("SOLDR_TOOLCHAIN_LOWER")
                .env_remove("SOLDR_TEST_FORBID_TOOLCHAIN_INSTALL")
                .env_remove("RUSTUP_TOOLCHAIN"),
            std::time::Duration::from_secs(60),
        )
        .unwrap();
        assert_eq!(
            output.status.success(),
            expect_success,
            "{}",
            String::from_utf8_lossy(&output.stderr)
        );
        let prefix = destination
            .join("toolchains")
            .join(format!("{VERSION}-{HOST}"));
        if expect_success {
            assert_installed(&prefix);
        } else {
            assert!(!prefix.exists(), "failed install published a toolchain");
            assert!(String::from_utf8_lossy(&output.stderr).contains("checksum"));
        }
        prefix
    };

    let previous = install("cold", true);
    let cold = archives.load(Ordering::Relaxed);
    assert_eq!(cold, 5, "one request per component on a cold install");
    install("warm", true);
    assert_eq!(
        archives.load(Ordering::Relaxed),
        cold,
        "warm component archive requests"
    );

    let cached = fs::read_dir(cache.join("v1"))
        .unwrap()
        .next()
        .unwrap()
        .unwrap()
        .path()
        .join("tree/toolchains")
        .join(format!("{VERSION}-{HOST}"));
    let rustfmt = cached.join("bin/rustfmt");
    let mode = rustfmt.metadata().unwrap().permissions();
    let file = fs::File::open(&rustfmt).unwrap();
    soldr_platform::fs::permissions::make_writable_like(&file, &mode).unwrap();
    let mut damaged = RUSTC.to_vec();
    damaged[0] ^= 1;
    fs::write(&rustfmt, damaged).unwrap();
    fs::set_permissions(&rustfmt, mode).unwrap();

    corrupt_response.store(true, Ordering::Relaxed);
    install("failed", false);
    assert_eq!(fs::read(previous.join("bin/rustfmt")).unwrap(), RUSTC);

    corrupt_response.store(false, Ordering::Relaxed);
    let failed = archives.load(Ordering::Relaxed);
    install("repair", true);
    assert_eq!(archives.load(Ordering::Relaxed) - failed, 5);
    assert_eq!(fs::read(&rustfmt).unwrap(), RUSTC);

    fs::remove_file(&rustfmt).unwrap();
    let before_missing = archives.load(Ordering::Relaxed);
    install("missing", true);
    assert_eq!(archives.load(Ordering::Relaxed) - before_missing, 5);
    assert_eq!(fs::read(&rustfmt).unwrap(), RUSTC);
}
