//! Snapshot-scale integration tests (soldr#4708):
//! 1. `zccache-artifact/src/layout.rs:405` reflink export + `#1947` `.cowhash-*`
//!    sidecar verification across `export_store_snapshot` -> `import_snapshot`.
//! 2. EROFS + OverlayFS host-helper transcoder probe, mount argv contract, and
//!    PAX `.tar.zst` transcoding (runs live `mkfs.erofs` when available on Linux;
//!    verifies clean `Unsupported` fallback when absent).
//! 3. Remote archive publish/fetch roundtrip against BOTH a local HTTP mirror
//!    (`kernal_api::http_server::Server`) AND a `file://` mirror.

use soldr_cli::core::CommandEnvExt as _;
use std::collections::HashMap;
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use kernal_api::http_server::{Limits, Request, Response, Server as HttpServer};
use soldr_cli::cache::snapshot_erofs::{
    overlayfs_mount_argv, probe_erofs_support, transcode_pax_tar_zst_to_erofs, ErofsCapability,
    OverlayMountSpec,
};
use soldr_cli::cache::snapshot_remote::{fetch_latest_snapshot_archive, publish_snapshot_archive};
use soldr_platform::sync::Mutex;
use zccache::artifact::snapshot::{export_store_snapshot, import_snapshot};
use zccache::artifact::{ArtifactIndex, ArtifactStore};

use crate::agent_worktree_share::{git, FixtureGuard};
use crate::common;

const CHECKSUM: &str =
    r#"{"files":{},"package":"0000000000000000000000000000000000000000000000000000000000000000"}"#;

fn caller_rustup_home() -> PathBuf {
    if let Some(value) = soldr_cli::core::EnvKey::RustupHome
        .get_os()
        .filter(|v| !v.is_empty())
    {
        return PathBuf::from(value);
    }
    let real_home = soldr_cli::core::EnvKey::Home
        .get_os()
        .or_else(|| soldr_cli::core::EnvKey::Userprofile.get_os())
        .expect("home dir");
    PathBuf::from(real_home).join(".rustup")
}

fn count_cowhash_sidecars(root: &Path) -> usize {
    let mut count = 0usize;
    for entry in kernal_api::fs::DirectoryWalk::new(root.to_path_buf())
        .parallelism(kernal_api::fs::DirectoryWalkParallelism::Sequential)
        .walk()
    {
        let entry = entry.expect("walk snapshot tree");
        if entry.is_file() && entry.file_name().to_string_lossy().starts_with(".cowhash-") {
            count += 1;
        }
    }
    count
}

// soldr#4991 (same defect class as soldr#2760): the default walk parallelism is
// SharedPool (1s busy timeout returning ResourceBusy). Combining the default
// pool with `.flatten()` silently returns 0 sidecars under CI load.
#[test]
fn directory_walks_in_snapshot_scale_tests_avoid_shared_pool_and_flatten() {
    let code: String = include_str!("cli_cache_snapshot_scale.rs")
        .lines()
        .filter(|line| !line.trim_start().starts_with("//"))
        .collect::<Vec<_>>()
        .join("\n");
    let walkers = code.matches(concat!("DirectoryWalk", "::new")).count();
    let explicit_parallelism = code
        .matches(concat!(
            ".parallelism(",
            "kernal_api::fs::DirectoryWalkParallelism::"
        ))
        .count();
    assert!(
        walkers > 0,
        "expected at least one DirectoryWalk in cli_cache_snapshot_scale.rs"
    );
    assert_eq!(
        walkers, explicit_parallelism,
        "every DirectoryWalk in cli_cache_snapshot_scale.rs must select explicit parallelism \
         (found {walkers} walkers, {explicit_parallelism} explicit parallelism calls)"
    );
    let compact: String = code.chars().filter(|c| !c.is_whitespace()).collect();
    assert!(
        !compact.contains(concat!(".walk()", ".flatten()")),
        "cli_cache_snapshot_scale.rs must not silence DirectoryWalk errors with flatten"
    );
}

#[test]
fn zccache_export_store_snapshot_uses_reflink_or_fallback_and_preserves_cowhash_sidecars() {
    let dir = kernal_api::fs::TemporaryDirectory::new().expect("tempdir");
    let src_root = dir.path().join("source");
    let key = "a".repeat(64);
    let compat = "b".repeat(64);

    // Seed a staged-v2 generation with two outputs via real zccache layout fixture.
    let gen_dir = src_root.join("artifacts/.staged-v2").join(&key).join("g0");
    fs::create_dir_all(&gen_dir).expect("mkdir gen");
    let out0 = vec![0x5Au8; 32 * 1024];
    let out1 = vec![0xA5u8; 16 * 1024];
    fs::write(gen_dir.join("output-0"), &out0).expect("write out0");
    fs::write(gen_dir.join("output-1"), &out1).expect("write out1");

    // Seed via real `export_store_snapshot` from a legacy flat-v1 or staged store.
    let flat_root = dir.path().join("flat-source");
    fs::create_dir_all(flat_root.join("artifacts")).expect("mkdir flat");
    fs::write(flat_root.join("artifacts").join(format!("{key}_0")), &out0).expect("flat 0");
    fs::write(flat_root.join("artifacts").join(format!("{key}_1")), &out1).expect("flat 1");
    let store = ArtifactStore::open_empty(&flat_root.join("index.bin"));
    store.insert(
        &key,
        &ArtifactIndex::new(
            vec!["unit.rlib".into(), "unit.rmeta".into()],
            vec![out0.len() as u64, out1.len() as u64],
            vec![],
            vec![],
            0,
        ),
    );
    store.flush().expect("flush source index");

    // Export 1 (normalizes into staged-v2), then Export 2 (exercises staged-v2 `copy_snapshot_file` reflink path!).
    let snap1 = dir.path().join("snap1");
    let r1 = export_store_snapshot(&flat_root, &compat, &snap1).expect("export 1");
    assert_eq!(r1.entries, 1);
    assert_eq!(r1.outputs, 2);

    let snap2 = dir.path().join("snap2");
    let r2 = export_store_snapshot(&snap1, &compat, &snap2).expect("export 2 via staged-v2");
    assert_eq!(r2.entries, 1);
    assert_eq!(r2.outputs, 2);
    assert_eq!(
        count_cowhash_sidecars(&snap2),
        2,
        "every exported output must carry a .cowhash-* sidecar (#1947)"
    );

    let imported = dir.path().join("imported");
    let r3 = import_snapshot(&snap2, &compat, &imported).expect("import");
    assert_eq!(r3.entries, 1);
    assert_eq!(r3.outputs, 2);
    assert_eq!(count_cowhash_sidecars(&imported), 2);
    assert!(ArtifactStore::open(&imported.join("index.bin"))
        .expect("reopen imported")
        .get(&key)
        .is_some());
}

#[kernal_api::rt::tokio::test(crate = "kernal_api::rt::tokio")]
async fn erofs_overlayfs_contract_and_fallback_parity() {
    let spec = OverlayMountSpec {
        lower_erofs_dir: PathBuf::from("/mnt/erofs/snap1/deps-target"),
        upper_dir: PathBuf::from("/slots/s1/upper"),
        work_dir: PathBuf::from("/slots/s1/work"),
        merged_target_dir: PathBuf::from("/slots/s1/target"),
    };
    let argv = overlayfs_mount_argv(&spec);
    assert_eq!(argv[0], "mount");
    assert_eq!(argv[1], "-t");
    assert_eq!(argv[2], "overlay");
    assert!(argv[5].contains("lowerdir=/mnt/erofs/snap1/deps-target"));
    assert!(argv[5].contains("upperdir=/slots/s1/upper"));
    assert!(argv[5].contains("workdir=/slots/s1/work"));

    let dir = kernal_api::fs::TemporaryDirectory::new().expect("tempdir");
    let archive = dir.path().join("sample.tar.zst");
    let out_img = dir.path().join("sample.erofs");
    {
        let f = fs::File::create(&archive).expect("create");
        let mut enc = kernal_api::archive::streaming::ZstdEncoder::new(f, 3).expect("zstd");
        {
            let mut tar = kernal_api::archive::streaming::TarBuilder::new(&mut enc);
            let payload = b"{\"schema_version\":1}";
            let mut hdr = kernal_api::archive::streaming::TarHeader::new_gnu();
            hdr.set_entry_type(kernal_api::archive::streaming::TarEntryType::Regular);
            hdr.set_size(payload.len() as u64);
            hdr.set_mode(0o644);
            hdr.set_cksum();
            tar.append_data(&mut hdr, "snapshot-manifest.json", &payload[..])
                .expect("append");
            tar.finish().expect("finish");
        }
        enc.finish().expect("finish zstd");
    }

    match probe_erofs_support().await {
        ErofsCapability::Available { .. } => {
            let receipt = transcode_pax_tar_zst_to_erofs(&archive, &out_img, 3)
                .await
                .expect("transcode PAX tar.zst -> EROFS");
            assert!(receipt.image_bytes > 0);
            assert!(out_img.is_file());
        }
        ErofsCapability::Unavailable { .. } => {
            let err = transcode_pax_tar_zst_to_erofs(&archive, &out_img, 3)
                .await
                .expect_err("unavailable mkfs.erofs must return Unsupported");
            assert_eq!(err.kind(), std::io::ErrorKind::Unsupported);
        }
    }
}

#[kernal_api::rt::tokio::test(crate = "kernal_api::rt::tokio")]
async fn remote_http_and_file_mirror_publish_fetch_roundtrip() {
    let dir = kernal_api::fs::TemporaryDirectory::new().expect("tempdir");
    let archive = dir.path().join("snap.tar.zst");
    fs::write(&archive, b"synthetic-pax-zstd-payload-for-remote-test").expect("write");

    // 1. file:// mirror roundtrip
    let file_mirror = dir.path().join("file-mirror");
    let file_url = format!("file://{}", file_mirror.display());
    let pub_file = publish_snapshot_archive(
        &file_url,
        &archive,
        "key-file-01",
        "https://github.com/forge-ci/soldr",
        "compat-abc",
        1_700_000_000_000,
    )
    .await
    .expect("publish file mirror");
    assert_eq!(pub_file.archive_bytes, 42);

    let dl_file_dir = dir.path().join("dl-file");
    let (ptr_file, dl_file_path) = fetch_latest_snapshot_archive(
        &file_url,
        "https://github.com/forge-ci/soldr",
        "compat-abc",
        &dl_file_dir,
    )
    .await
    .expect("fetch file")
    .expect("hit file");
    assert_eq!(ptr_file.key_id, "key-file-01");
    assert_eq!(
        fs::read(&dl_file_path).expect("read"),
        b"synthetic-pax-zstd-payload-for-remote-test"
    );

    // 2. Local HTTP mirror roundtrip via kernal_api::http_server::Server
    let objects: Arc<Mutex<HashMap<String, Vec<u8>>>> = Arc::new(Mutex::new(HashMap::new()));
    let server = HttpServer::bind("127.0.0.1:0".parse().expect("addr"), Limits::default())
        .await
        .expect("bind http mirror");
    let addr = server.local_addr().expect("local_addr");
    let objects_srv = Arc::clone(&objects);
    let task = kernal_api::rt::tokio::spawn(server.serve(move |req: Request| {
        let store = Arc::clone(&objects_srv);
        async move {
            let path = req.path().to_string();
            match req.method() {
                "POST" => {
                    store.lock().insert(path, req.body().to_vec());
                    Response::new(201, Vec::new()).expect("201 response")
                }
                "GET" => match store.lock().get(&path).cloned() {
                    Some(bytes) => Response::new(200, bytes).expect("200 response"),
                    None => Response::new(404, Vec::new()).expect("404 response"),
                },
                _ => Response::new(405, Vec::new()).expect("405 response"),
            }
        }
    }));

    let http_url = format!("http://{addr}");
    let pub_http = publish_snapshot_archive(
        &http_url,
        &archive,
        "key-http-01",
        "https://github.com/forge-ci/soldr",
        "compat-xyz",
        1_700_000_000_000,
    )
    .await
    .expect("publish http");
    assert_eq!(pub_http.archive_bytes, 42);

    let dl_http_dir = dir.path().join("dl-http");
    let (ptr_http, dl_http_path) = fetch_latest_snapshot_archive(
        &http_url,
        "https://github.com/forge-ci/soldr",
        "compat-xyz",
        &dl_http_dir,
    )
    .await
    .expect("fetch http")
    .expect("hit http");
    assert_eq!(ptr_http.key_id, "key-http-01");
    assert_eq!(
        fs::read(&dl_http_path).expect("read"),
        b"synthetic-pax-zstd-payload-for-remote-test"
    );

    // Unknown compat_key returns Ok(None) (404).
    assert!(fetch_latest_snapshot_archive(
        &http_url,
        "https://github.com/forge-ci/soldr",
        "missing-compat",
        &dl_http_dir,
    )
    .await
    .expect("miss ok")
    .is_none());

    task.abort();
}

fn setup_remote_mirror_worktrees(workdir: &Path) -> (PathBuf, PathBuf) {
    let vendor = workdir.join("vendor");
    let dep = vendor.join("remote-dep");
    fs::create_dir_all(dep.join("src")).expect("mkdir");
    fs::write(
        dep.join("Cargo.toml"),
        "[package]\nname = \"remote-dep\"\nversion = \"0.1.0\"\nedition = \"2021\"\n",
    )
    .expect("write");
    fs::write(dep.join("src/lib.rs"), "pub fn val() -> u32 { 7 }\n").expect("write");
    fs::write(dep.join(".cargo-checksum.json"), CHECKSUM).expect("write");

    let repo = workdir.join("repo");
    fs::create_dir_all(repo.join("src")).expect("mkdir");
    fs::create_dir_all(repo.join(".cargo")).expect("mkdir");
    fs::write(
        repo.join("Cargo.toml"),
        "[package]\nname = \"rem_app\"\nversion = \"0.1.0\"\nedition = \"2021\"\n\n\
         [profile.dev]\ndebug = false\nincremental = false\n\n\
         [dependencies]\nremote-dep = \"0.1.0\"\n",
    )
    .expect("write");
    fs::write(
        repo.join("src/main.rs"),
        "fn main() { println!(\"{}\", remote_dep::val()); }\n",
    )
    .expect("write");
    fs::write(
        repo.join(".cargo/config.toml"),
        format!(
            "[source.crates-io]\nreplace-with = \"fixture\"\n\n[source.fixture]\ndirectory = \"{}\"\n",
            common::toml_string(&vendor)
        ),
    )
    .expect("write");
    git(&["init", "-q", "-b", "main"], &repo);
    git(
        &[
            "remote",
            "add",
            "origin",
            "https://github.com/forge-ci/soldr-remote-mirror-fixture.git",
        ],
        &repo,
    );
    git(&["add", "."], &repo);
    git(
        &[
            "-c",
            "user.email=test@soldr.invalid",
            "-c",
            "user.name=test",
            "commit",
            "-q",
            "-m",
            "init",
        ],
        &repo,
    );

    let wt_a = workdir.join("wt-a");
    let wt_b = workdir.join("wt-b");
    git(
        &["worktree", "add", "-q", wt_a.to_str().unwrap(), "HEAD"],
        &repo,
    );
    git(
        &["worktree", "add", "-q", wt_b.to_str().unwrap(), "HEAD"],
        &repo,
    );
    (wt_a, wt_b)
}

#[test]
fn cli_snapshot_capture_and_restore_via_file_remote_mirror_e2e() {
    let workdir_guard = kernal_api::fs::TemporaryDirectory::new().expect("tempdir");
    let workdir = workdir_guard.path().to_path_buf();
    let root_a = workdir.join("root-a");
    let root_b = workdir.join("root-b");
    let home = workdir.join("home");
    fs::create_dir_all(&home).expect("mkdir");

    // Share one isolated broker across both roots; declared before the daemon
    // guards so it drops after them (and before `workdir_guard` removes disk).
    let _broker = common::BrokerHomeGuard::new(&root_a, &home);
    let guard_a = FixtureGuard::new(root_a.clone(), root_a.clone()).with_home(home.clone());
    let guard_b = FixtureGuard::new(root_b.clone(), root_b.clone()).with_home(home.clone());
    let (wt_a, wt_b) = setup_remote_mirror_worktrees(&workdir);

    let run = |wt: &Path, root: &Path, args: &[&str]| {
        let out = common::isolated_soldr_command()
            .args(args)
            .current_dir(wt)
            .env_key(soldr_cli::core::EnvKey::SoldrCacheDir, root)
            // Anchor toolchain_store under the fixture root so daemon
            // maintenance never scans/hardlinks host RUSTUP_HOME (soldr#4663).
            .env_key(
                soldr_cli::core::EnvKey::SoldrToolchainStore,
                root.join("toolchain-store"),
            )
            .env_key(soldr_cli::core::EnvKey::SoldrAutoGcDisabled, "1")
            .env_key(soldr_cli::core::EnvKey::Home, &home)
            .env_key(soldr_cli::core::EnvKey::Userprofile, &home)
            .env_key(soldr_cli::core::EnvKey::RustupHome, caller_rustup_home())
            .env_key(soldr_cli::core::EnvKey::CargoHome, home.join("cargo"))
            .env_key(soldr_cli::core::EnvKey::SoldrAllowUnpinned, "1")
            .env_remove_key(soldr_cli::core::EnvKey::CargoTargetDir)
            .output()
            .expect("soldr");
        let stdout = String::from_utf8_lossy(&out.stdout).into_owned();
        let stderr = String::from_utf8_lossy(&out.stderr).into_owned();
        assert!(out.status.success(), "{args:?} failed:\n{stdout}\n{stderr}");
        (stdout, stderr)
    };

    let mirror_dir = workdir.join("mirror");
    fs::create_dir_all(&mirror_dir).expect("mkdir mirror");
    let mirror_url = format!("file://{}", mirror_dir.display());

    run(
        &wt_a,
        &root_a,
        &["cargo", "check", "--offline", "-p", "remote-dep"],
    );
    let (cap_out, _) = run(
        &wt_a,
        &root_a,
        &[
            "cache",
            "snapshot",
            "capture",
            "--workspace",
            wt_a.to_str().unwrap(),
            "--remote",
            &mirror_url,
            "--zstd-level",
            "1",
            "--json",
        ],
    );
    let cap_json: serde_json::Value = serde_json::from_str(&cap_out).expect("json");
    assert!(cap_json["remote_url"].as_str().is_some(), "{cap_json}");

    let (res_out, _) = std::thread::scope(|scope| {
        let stop_a = scope.spawn(|| guard_a.stop_and_assert_exited());
        let res = run(
            &wt_b,
            &root_b,
            &[
                "cache",
                "snapshot",
                "restore",
                "--workspace",
                wt_b.to_str().unwrap(),
                "--remote",
                &mirror_url,
                "--json",
            ],
        );
        stop_a.join().expect("stop root_a daemon panicked");
        res
    });
    let res_json: serde_json::Value = serde_json::from_str(&res_out).expect("json");
    assert_eq!(res_json["zccache_seed"], "seeded");
    assert!(res_json["files_materialized"].as_u64().unwrap_or(0) > 0);

    let (out_b, err_b) = run(
        &wt_b,
        &root_b,
        &["cargo", "check", "--offline", "-p", "remote-dep"],
    );
    let combined = format!("{out_b}\n{err_b}");
    assert!(
        combined.contains("remote_dep") && combined.contains("HIT"),
        "expected remote_dep HIT after remote restore:\n{combined}"
    );

    guard_b.stop_and_assert_exited();
}
