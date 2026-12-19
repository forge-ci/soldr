//! soldr#5176: a pinned nightly installs from the soldr-toolchain catalogue
//! with the dist server blocked.
//!
//! Two loopback servers. The "dist server" (`RUSTUP_DIST_SERVER`) refuses
//! and counts every request. The catalogue (`SOLDR_TOOLCHAIN_CATALOGUE_URL`)
//! mirrors the channel manifest, its `.sha256` and every archive under
//! `rust-dist/<date>/`, as soldr-toolchain publishes them. A real rustup
//! installs a fixture `nightly-2026-11-13` plus the MSVC standard library
//! into an empty home, and the dist server must see no request at all.

use crate::common::isolated_soldr_command;
use kernal_api::archive::streaming;
use kernal_api::rt::tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
use soldr_cli::core::CommandEnvExt as _;
use soldr_cli::fetch::proxy::store::sha256_hex;
use std::collections::HashMap;
use std::fs;
use std::io::Write;
use std::sync::{Arc, Mutex};

const HOST: &str = "x86_64-unknown-linux-gnu";
const MSVC: &str = "x86_64-pc-windows-msvc";
const DATE: &str = "2026-11-13";
const CHANNEL: &str = "nightly-2026-11-13";
const VERSION: &str = "1.100.0-nightly";

fn tar_gz(entries: &[(&str, &[u8])]) -> Vec<u8> {
    let mut archive = streaming::TarBuilder::new(Vec::new());
    for (path, bytes) in entries {
        let mut header = streaming::TarHeader::new_gnu();
        header.set_size(bytes.len() as u64);
        header.set_mode(0o755);
        header.set_cksum();
        archive.append_data(&mut header, path, *bytes).unwrap();
    }
    let mut gz = streaming::GzEncoder::new(Vec::new(), streaming::GzipCompression::fast());
    gz.write_all(&archive.into_inner().unwrap()).unwrap();
    gz.finish().unwrap()
}

fn component(name: &str, files: &[(String, &[u8])]) -> Vec<u8> {
    let manifest: String = files
        .iter()
        .map(|(file, _)| format!("file:{file}\n"))
        .collect();
    let paths: Vec<String> = files
        .iter()
        .map(|(file, _)| format!("fixture/{name}/{file}"))
        .collect();
    let components = format!("{name}\n");
    let manifest_path = format!("fixture/{name}/manifest.in");
    let mut entries: Vec<(&str, &[u8])> = vec![
        ("fixture/rust-installer-version", b"3\n"),
        ("fixture/components", components.as_bytes()),
        (&manifest_path, manifest.as_bytes()),
    ];
    for (path, (_, body)) in paths.iter().zip(files) {
        entries.push((path, body));
    }
    tar_gz(&entries)
}

/// The mirrored dist tree: request path (`/dist/...`) to bytes.
fn dist_tree() -> HashMap<String, Vec<u8>> {
    let mut tree = HashMap::new();
    let mut manifest = format!(
        "manifest-version = '2'\ndate = '{DATE}'\n\
         [profiles]\nminimal = ['rustc', 'cargo', 'rust-std']\n\
         [pkg.rust]\nversion = '{VERSION}'\n\
         [pkg.rust.target.{HOST}]\navailable = true\nurl = ''\nhash = ''\n\
         components = [{{pkg = 'rustc', target = '{HOST}'}}, \
         {{pkg = 'cargo', target = '{HOST}'}}, {{pkg = 'rust-std', target = '{HOST}'}}]\n\
         extensions = [{{pkg = 'rust-std', target = '{MSVC}'}}]\n"
    );
    for (package, targets) in [
        ("rustc", &[HOST][..]),
        ("cargo", &[HOST][..]),
        ("rust-std", &[HOST, MSVC][..]),
    ] {
        manifest.push_str(&format!("[pkg.{package}]\nversion = '{VERSION}'\n"));
        for target in targets {
            let bytes = match package {
                "rustc" | "cargo" => {
                    let script = format!("#!/bin/sh\necho '{package} {VERSION} (fixture)'\n");
                    component(package, &[(format!("bin/{package}"), script.as_bytes())])
                }
                _ => component(
                    &format!("rust-std-{target}"),
                    &[
                        (
                            format!("lib/rustlib/{target}/lib/libcore-fixture.rlib"),
                            b"core",
                        ),
                        (
                            format!("lib/rustlib/{target}/lib/libstd-fixture.rlib"),
                            b"std",
                        ),
                    ],
                ),
            };
            let path = format!("/dist/{DATE}/{package}-nightly-{target}.tar.gz");
            manifest.push_str(&format!(
                "[pkg.{package}.target.{target}]\navailable = true\n\
                 url = 'https://static.rust-lang.org{path}'\nhash = '{}'\n",
                sha256_hex(&bytes)
            ));
            tree.insert(path, bytes);
        }
    }
    let manifest_path = format!("/dist/{DATE}/channel-rust-nightly.toml");
    let manifest = manifest.into_bytes();
    tree.insert(
        format!("{manifest_path}.sha256"),
        format!("{}  channel-rust-nightly.toml\n", sha256_hex(&manifest)).into_bytes(),
    );
    tree.insert(manifest_path, manifest);
    tree
}

/// A one-shot HTTP/1.1 server. `answer` maps a request path to a body, or
/// `None` for 404. Every request path is recorded.
fn serve(
    runtime: &kernal_api::rt::tokio::runtime::Runtime,
    seen: Arc<Mutex<Vec<String>>>,
    answer: impl Fn(&str, &str) -> Option<Vec<u8>> + Send + Sync + 'static,
) -> String {
    let answer = Arc::new(answer);
    runtime.block_on(async {
        let listener = kernal_api::rt::tokio::net::TcpListener::bind("127.0.0.1:0")
            .await
            .unwrap();
        let address = listener.local_addr().unwrap();
        let origin = format!("http://{address}");
        let base = origin.clone();
        kernal_api::rt::tokio::spawn(async move {
            while let Ok((socket, _)) = listener.accept().await {
                let mut socket = BufReader::new(socket);
                let mut line = String::new();
                if socket.read_line(&mut line).await.is_err() {
                    continue;
                }
                let path = line
                    .split_whitespace()
                    .nth(1)
                    .unwrap_or_default()
                    .to_string();
                seen.lock().unwrap().push(path.clone());
                loop {
                    line.clear();
                    if socket.read_line(&mut line).await.unwrap_or(0) == 0 || line == "\r\n" {
                        break;
                    }
                }
                let (status, body) = match answer(&base, &path) {
                    Some(body) => ("200 OK", body),
                    None => ("404 Not Found", Vec::new()),
                };
                let header = format!(
                    "HTTP/1.1 {status}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                    body.len()
                );
                let _ = socket.get_mut().write_all(header.as_bytes()).await;
                let _ = socket.get_mut().write_all(&body).await;
            }
        });
        origin
    })
}

#[test]
fn a_pinned_nightly_and_its_target_install_from_the_catalogue_alone() {
    if !soldr_cli::fetch::rustup_init::rustup_init_host_triple().is_ok_and(|triple| triple == HOST)
    {
        return;
    }
    let rustup = soldr_cli::fetch::discover_rustup(&soldr_cli::core::SoldrPaths::new().unwrap())
        .expect("the Rust test toolchain needs rustup");
    let fixture = kernal_api::fs::TemporaryDirectory::new().unwrap();
    let base = fixture.path().join("soldr");
    let home = fixture.path().join("rustup");
    let workspace = fixture.path().join("workspace");
    fs::create_dir_all(&workspace).unwrap();

    let runtime = kernal_api::rt::tokio::runtime::Runtime::new().unwrap();
    let upstream_seen = Arc::new(Mutex::new(Vec::new()));
    let upstream = serve(&runtime, Arc::clone(&upstream_seen), |_, _| None);

    let tree = Arc::new(dist_tree());
    let catalogue_seen = Arc::new(Mutex::new(Vec::new()));
    let catalogue = serve(&runtime, Arc::clone(&catalogue_seen), {
        let tree = Arc::clone(&tree);
        move |origin, path| {
            if path == "/catalogue.v1.json" {
                let entries: Vec<_> = tree
                    .iter()
                    .map(|(dist, bytes)| {
                        let source = format!("rust-dist{}", dist.strip_prefix("/dist").unwrap());
                        serde_json::json!({
                            "owner": "zackees",
                            "repo": "soldr-toolchain",
                            "tag": "assets",
                            "asset": source.rsplit('/').next().unwrap(),
                            "url": format!("{origin}/assets/{source}"),
                            "sha256": sha256_hex(bytes),
                        })
                    })
                    .collect();
                return Some(
                    serde_json::to_vec(&serde_json::json!({ "entries": entries })).unwrap(),
                );
            }
            let dist = path.strip_prefix("/assets/rust-dist")?;
            tree.get(&format!("/dist{dist}")).cloned()
        }
    });

    let output = soldr_platform::wait::output_for(
        isolated_soldr_command()
            .args([
                "toolchain",
                "ensure",
                "--channel",
                CHANNEL,
                "--rust-target",
                MSVC,
            ])
            .current_dir(&workspace)
            .env_key(soldr_cli::core::EnvKey::SoldrCacheDir, &base)
            .env_key(soldr_cli::core::EnvKey::SoldrTestRustupBin, &rustup)
            .env_key(soldr_cli::core::EnvKey::RustupHome, &home)
            .env_key(soldr_cli::core::EnvKey::RustupDistServer, &upstream)
            .env_key(
                soldr_cli::core::EnvKey::SoldrToolchainCatalogueUrl,
                format!("{catalogue}/catalogue.v1.json"),
            )
            .env_remove_key(soldr_cli::core::EnvKey::SoldrManifestDisable)
            .env_remove_key(soldr_cli::core::EnvKey::SoldrToolchainLower)
            .env_remove_key(soldr_cli::core::EnvKey::SoldrTestForbidToolchainInstall)
            .env_remove_key(soldr_cli::core::EnvKey::RustupToolchain),
        std::time::Duration::from_secs(120),
    )
    .unwrap();
    let stderr = String::from_utf8_lossy(&output.stderr);

    let upstream_requests = upstream_seen.lock().unwrap().clone();
    assert!(
        upstream_requests.is_empty(),
        "the dist server was asked for {upstream_requests:?}\n{stderr}"
    );
    assert!(
        output.status.success(),
        "{}\n{stderr}",
        String::from_utf8_lossy(&output.stdout)
    );
    let prefix = home.join("toolchains").join(format!("{CHANNEL}-{HOST}"));
    for file in [
        "bin/rustc".to_string(),
        "bin/cargo".to_string(),
        format!("lib/rustlib/{HOST}/lib/libstd-fixture.rlib"),
        format!("lib/rustlib/{MSVC}/lib/libstd-fixture.rlib"),
    ] {
        assert!(prefix.join(&file).is_file(), "{file} missing\n{stderr}");
    }
    let served = catalogue_seen.lock().unwrap().clone();
    assert!(
        served
            .iter()
            .any(|path| path.ends_with("/channel-rust-nightly.toml")),
        "the channel manifest came from the catalogue: {served:?}"
    );
}
