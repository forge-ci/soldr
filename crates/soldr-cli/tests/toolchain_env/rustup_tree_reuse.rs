//! Counting-mirror coverage for Rustup-managed scoped installs.

use crate::common::isolated_soldr_command;
use kernal_api::archive::streaming;
use kernal_api::rt::tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
use soldr_cli::core::CommandEnvExt as _;
use soldr_cli::fetch::proxy::store::sha256_hex;
use std::collections::HashMap;
use std::fs;
use std::io::Write;
use std::path::Path;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::Arc;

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
    runtime: &kernal_api::rt::tokio::runtime::Runtime,
    archives: Arc<AtomicUsize>,
    corrupt_response: Arc<AtomicBool>,
) -> String {
    runtime.block_on(async {
        let listener = kernal_api::rt::tokio::net::TcpListener::bind("127.0.0.1:0")
            .await
            .unwrap();
        let address = listener.local_addr().unwrap();
        let origin = Arc::new(rustup_origin());
        kernal_api::rt::tokio::spawn(async move {
            while let Ok((socket, _)) = listener.accept().await {
                let origin = Arc::clone(&origin);
                let archives = Arc::clone(&archives);
                let corrupt_response = Arc::clone(&corrupt_response);
                kernal_api::rt::tokio::spawn(async move {
                    let mut socket = BufReader::new(socket);
                    let mut line = String::new();
                    if socket.read_line(&mut line).await.is_err() {
                        return;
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
                });
            }
        });
        format!("http://{address}")
    })
}

fn copy_dir_writable(src: &Path, dst: &Path) {
    fs::create_dir_all(dst).unwrap();
    for entry in fs::read_dir(src).unwrap() {
        let entry = entry.unwrap();
        let from = entry.path();
        let to = dst.join(entry.file_name());
        let file_type = entry.file_type().unwrap();
        if file_type.is_dir() {
            copy_dir_writable(&from, &to);
        } else {
            fs::copy(&from, &to).unwrap();
        }
    }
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

struct InstallCtx<'a> {
    base: &'a Path,
    workspace: &'a Path,
    rustup: &'a Path,
}

impl InstallCtx<'_> {
    fn run(
        &self,
        scope: &str,
        expect_success: bool,
        tree_cache: &Path,
        server: &str,
    ) -> std::path::PathBuf {
        let destination = self.base.join("scopes").join(scope).join("rustup");
        let output = soldr_platform::wait::output_for(
            isolated_soldr_command()
                .args(["toolchain", "prepare"])
                .current_dir(self.workspace)
                .env_key(soldr_cli::core::EnvKey::SoldrCacheDir, self.base)
                .env_key(soldr_cli::core::EnvKey::SoldrExtractCacheDir, tree_cache)
                .env_key(soldr_cli::core::EnvKey::SoldrScope, scope)
                .env_key(soldr_cli::core::EnvKey::SoldrTestRustupBin, self.rustup)
                .env_key(soldr_cli::core::EnvKey::RustupHome, &destination)
                .env_key(soldr_cli::core::EnvKey::RustupDistServer, server)
                .env_key(soldr_cli::core::EnvKey::SoldrDownloadMirror, server)
                .env_key(soldr_cli::core::EnvKey::SoldrBrokerAutospawn, "0")
                .env_key(soldr_cli::core::EnvKey::ZccacheDisable, "1")
                .env_key(soldr_cli::core::EnvKey::SoldrAutoGcDisabled, "1")
                .env_remove_key(soldr_cli::core::EnvKey::SoldrToolchainLower)
                .env_remove_key(soldr_cli::core::EnvKey::SoldrTestForbidToolchainInstall)
                .env_remove_key(soldr_cli::core::EnvKey::RustupToolchain),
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
    }
}

fn damage_cached_rustfmt(path: &Path) {
    let mode = path.metadata().unwrap().permissions();
    let file = fs::File::open(path).unwrap();
    soldr_platform::fs::permissions::make_writable_like(&file, &mode).unwrap();
    let mut damaged = RUSTC.to_vec();
    damaged[0] ^= 1;
    fs::write(path, damaged).unwrap();
    fs::set_permissions(path, mode).unwrap();
}

fn cached_rustfmt_path(entry: &Path) -> std::path::PathBuf {
    entry
        .join("tree/toolchains")
        .join(format!("{VERSION}-{HOST}"))
        .join("bin/rustfmt")
}

fn prepare_recovery_caches(
    fixture_dir: &Path,
    cache: &Path,
    entry: &Path,
) -> (
    std::path::PathBuf,
    std::path::PathBuf,
    std::path::PathBuf,
    std::path::PathBuf,
) {
    let cache_missing = fixture_dir.join("trees-missing");
    copy_dir_writable(cache, &cache_missing);
    let missing_rustfmt =
        cached_rustfmt_path(&cache_missing.join("v1").join(entry.file_name().unwrap()));
    fs::remove_file(&missing_rustfmt).unwrap();

    let rustfmt = cached_rustfmt_path(entry);
    damage_cached_rustfmt(&rustfmt);

    // Give the failed-checksum install its own copy of the damaged cache so
    // `failed`, `repair`, and `missing` can run concurrently.
    let cache_failed = fixture_dir.join("trees-failed");
    copy_dir_writable(cache, &cache_failed);
    (rustfmt, cache_missing, missing_rustfmt, cache_failed)
}

#[test]
fn warm_scope_reuses_registered_rustfmt_and_target_without_archives() {
    if !soldr_cli::fetch::rustup_init::rustup_init_host_triple().is_ok_and(|triple| triple == HOST)
    {
        return;
    }
    let rustup = soldr_cli::fetch::discover_rustup(&soldr_cli::core::SoldrPaths::new().unwrap())
        .expect("the Rust test toolchain needs rustup");
    let fixture = kernal_api::fs::TemporaryDirectory::new().unwrap();
    let (base, cache, workspace) = (
        fixture.path().join("soldr"),
        fixture.path().join("trees"),
        fixture.path().join("workspace"),
    );
    fs::create_dir_all(&workspace).unwrap();
    fs::write(
        workspace.join("rust-toolchain.toml"),
        format!(
            "[toolchain]\nchannel = '{VERSION}'\ncomponents = ['rustfmt']\ntargets = ['{MSVC}']\n"
        ),
    )
    .unwrap();

    let runtime = kernal_api::rt::tokio::runtime::Runtime::new().unwrap();
    let (archives, corrupt_archives, clean_archives) = (
        Arc::new(AtomicUsize::new(0)),
        Arc::new(AtomicUsize::new(0)),
        Arc::new(AtomicUsize::new(0)),
    );
    let mirror = counting_mirror(
        &runtime,
        Arc::clone(&archives),
        Arc::new(AtomicBool::new(false)),
    );
    let corrupt_mirror = counting_mirror(
        &runtime,
        Arc::clone(&corrupt_archives),
        Arc::new(AtomicBool::new(true)),
    );
    let clean_mirror = counting_mirror(
        &runtime,
        Arc::clone(&clean_archives),
        Arc::new(AtomicBool::new(false)),
    );
    let ctx = InstallCtx {
        base: &base,
        workspace: &workspace,
        rustup: &rustup,
    };

    let (previous, rustfmt, cache_missing, missing_rustfmt, cache_failed, after_warm) =
        std::thread::scope(|scope| {
            let cross_device_handle = scope.spawn(|| {
                assert_cross_device_cache_fallback(fixture.path(), |cd_cache| {
                    let before = clean_archives.load(Ordering::Relaxed);
                    ctx.run("cross-device", true, cd_cache, &clean_mirror);
                    assert_eq!(clean_archives.load(Ordering::Relaxed) - before, 5);
                });
            });

            let previous = ctx.run("cold", true, &cache, &mirror);
            let cold = archives.load(Ordering::Relaxed);
            assert_eq!(cold, 5, "one request per component on a cold install");
            ctx.run("warm", true, &cache, &mirror);
            assert_eq!(archives.load(Ordering::Relaxed), cold);

            let entry = assert_warm_cache(&cache);
            assert_cached_lower(&entry, &cache, &base, &workspace);
            assert_eq!(archives.load(Ordering::Relaxed), cold);

            let (rustfmt, cache_missing, missing_rustfmt, cache_failed) =
                prepare_recovery_caches(fixture.path(), &cache, &entry);
            let after_warm = archives.load(Ordering::Relaxed);
            cross_device_handle
                .join()
                .expect("cross-device fallback panicked");
            (
                previous,
                rustfmt,
                cache_missing,
                missing_rustfmt,
                cache_failed,
                after_warm,
            )
        });

    std::thread::scope(|scope| {
        let failed_handle = scope.spawn(|| {
            ctx.run("failed", false, &cache_failed, &corrupt_mirror);
            assert_eq!(fs::read(previous.join("bin/rustfmt")).unwrap(), RUSTC);
        });
        let repair_handle = scope.spawn(|| ctx.run("repair", true, &cache, &mirror));
        let missing_handle = scope.spawn(|| ctx.run("missing", true, &cache_missing, &mirror));
        failed_handle.join().expect("failed install panicked");
        repair_handle.join().expect("repair install panicked");
        missing_handle.join().expect("missing install panicked");
    });
    assert_eq!(archives.load(Ordering::Relaxed) - after_warm, 10);
    assert_eq!(fs::read(&rustfmt).unwrap(), RUSTC);
    assert_eq!(fs::read(&missing_rustfmt).unwrap(), RUSTC);
}

fn assert_cached_lower(entry: &Path, cache: &Path, base: &Path, workspace: &Path) {
    let stamp = fs::read(entry.join("stamp.json")).unwrap();
    let lower = entry.join("tree");
    let private_home = base.join("unused-home");
    let output = soldr_platform::wait::output_for(
        isolated_soldr_command()
            .args(["toolchain", "install"])
            .current_dir(workspace)
            .env_key(soldr_cli::core::EnvKey::SoldrCacheDir, base)
            .env_key(soldr_cli::core::EnvKey::SoldrScope, "lower")
            .env_key(soldr_cli::core::EnvKey::SoldrToolchainLower, &lower)
            .env_key(
                soldr_cli::core::EnvKey::SoldrTestForbidToolchainInstall,
                "1",
            )
            .env_key(soldr_cli::core::EnvKey::RustupHome, &private_home)
            .env_key(soldr_cli::core::EnvKey::SoldrBrokerAutospawn, "0")
            .env_key(soldr_cli::core::EnvKey::ZccacheDisable, "1")
            .env_key(soldr_cli::core::EnvKey::SoldrAutoGcDisabled, "1")
            .env_remove_key(soldr_cli::core::EnvKey::SoldrTestRustupBin)
            .env_remove_key(soldr_cli::core::EnvKey::RustupToolchain),
        std::time::Duration::from_secs(60),
    )
    .unwrap();
    assert!(
        output.status.success(),
        "{}",
        String::from_utf8_lossy(&output.stderr)
    );
    assert!(!private_home.join("toolchains").exists());
    assert_eq!(fs::read(entry.join("stamp.json")).unwrap(), stamp);
    assert!(soldr_cli::fetch::extract_cache::verify(cache)
        .unwrap()
        .is_empty());
}

fn assert_cross_device_cache_fallback(fixture: &Path, install: impl FnOnce(&Path)) {
    if let Ok(staging) = kernal_api::fs::TemporaryDirectory::new_in("/dev/shm") {
        let probe = kernal_api::fs::TemporaryFile::new_in(staging.path()).unwrap();
        let link = fs::hard_link(probe.path(), fixture.join("probe"));
        if link.is_err_and(|error| error.kind() == std::io::ErrorKind::CrossesDevices) {
            let cross_device_cache = fixture.join("cross-device");
            fs::create_dir_all(&cross_device_cache).unwrap();
            soldr_platform::fs::links::create(
                staging.path().to_str().unwrap(),
                &cross_device_cache.join("tmp"),
                true,
            )
            .unwrap();
            install(&cross_device_cache);
            assert_eq!(
                fs::read_dir(cross_device_cache.join("v1")).unwrap().count(),
                0
            );
        }
    }
}

fn assert_warm_cache(cache: &Path) -> std::path::PathBuf {
    let stats: serde_json::Value =
        serde_json::from_slice(&fs::read(cache.join("stats.json")).unwrap()).unwrap();
    assert_eq!(stats["extract_misses"], 1);
    assert_eq!(stats["extract_hits"], 1);

    fs::read_dir(cache.join("v1"))
        .unwrap()
        .next()
        .unwrap()
        .unwrap()
        .path()
}
