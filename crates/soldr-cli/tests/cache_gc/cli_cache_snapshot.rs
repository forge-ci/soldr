//! Integration tests for `soldr cache snapshot` (soldr#4707):
//! - Cross-worktree Plane 1 roundtrip E2E (`capture` -> `restore` -> 100% HIT,
//!   0 `context_not_found`, `.cowhash-*` sidecars survive daemon restart)
//! - Non-silent existing-store guard + `--replace-store`
//! - Concurrent 4-thread publish race regression (#4685) for both snapshot bases
//!   and cook unpacked bases

use soldr_cli::core::CommandEnvExt as _;
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Barrier};
use std::time::{Duration, Instant};

use kernal_api::archive::streaming;
use soldr_cli::cache_lib::cook_archive::{
    ensure_unpacked_cook_base, pack_cook_archive, unpacked_dir_for_sha,
};
use soldr_cli::cache_lib::reflink_tree::{publish_immutable_dir, PublishOutcome};

use crate::agent_worktree_share::git;
use crate::common::{self, unique_temp_dir};

struct SnapshotFixtureCleanup {
    workdir: PathBuf,
    home: PathBuf,
    roots: Vec<PathBuf>,
}

impl SnapshotFixtureCleanup {
    fn new(workdir: PathBuf, home: PathBuf, roots: Vec<PathBuf>) -> Self {
        Self {
            workdir,
            home,
            roots,
        }
    }

    fn stop_and_assert_exited(&self, root: &Path) {
        let pid = common::route_claim::route_claim_pid(root).expect("daemon PID publication");
        if soldr_platform::process::inspect::is_alive(pid) {
            let output = common::isolated_soldr_command()
                .args(["daemon", "stop"])
                .env_key(soldr_cli::core::EnvKey::SoldrCacheDir, root)
                .env_key(soldr_cli::core::EnvKey::Home, &self.home)
                .env_key(soldr_cli::core::EnvKey::Userprofile, &self.home)
                .output()
                .expect("run soldr daemon stop");
            assert!(
                output.status.success(),
                "soldr daemon stop failed: stdout={}; stderr={}",
                String::from_utf8_lossy(&output.stdout),
                String::from_utf8_lossy(&output.stderr),
            );
        }
        let deadline = Instant::now() + Duration::from_secs(5);
        while soldr_platform::process::inspect::is_alive(pid) && Instant::now() < deadline {
            std::thread::sleep(Duration::from_millis(25));
        }
        assert!(
            !soldr_platform::process::inspect::is_alive(pid),
            "soldr daemon PID {pid} survived a successful daemon stop"
        );
    }
}

impl Drop for SnapshotFixtureCleanup {
    fn drop(&mut self) {
        for root in &self.roots {
            if common::route_claim::route_claim_pid(root)
                .is_some_and(soldr_platform::process::inspect::is_alive)
            {
                common::stop_fixture_daemon_route(root, &self.home);
            }
        }
        if let Some(first) = self.roots.first() {
            common::stop_fixture_broker(first, &self.home);
        }
        for root in &self.roots {
            common::reap_fixture_daemon(root, &[root, &self.home]);
        }
        let _ = fs::remove_dir_all(&self.workdir);
    }
}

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

fn write_portable_fixture(repo: &Path, vendor: &Path, crate_name: &str) {
    let dep_dir = vendor.join(crate_name);
    fs::create_dir_all(dep_dir.join("src")).expect("mkdir dep src");
    fs::write(
        dep_dir.join("Cargo.toml"),
        format!("[package]\nname = \"{crate_name}\"\nversion = \"0.1.0\"\nedition = \"2021\"\n"),
    )
    .expect("write dep manifest");
    fs::write(
        dep_dir.join("src/lib.rs"),
        "pub fn answer() -> u32 { 42 }\n",
    )
    .expect("write dep lib");
    fs::write(dep_dir.join(".cargo-checksum.json"), CHECKSUM).expect("write dep checksum");

    fs::create_dir_all(repo.join("src")).expect("mkdir app src");
    fs::create_dir_all(repo.join(".cargo")).expect("mkdir .cargo");
    fs::write(
        repo.join("Cargo.toml"),
        format!(
            "[package]\nname = \"snap_app\"\nversion = \"0.1.0\"\nedition = \"2021\"\n\n\
             [profile.dev]\ndebug = false\nincremental = false\n\n\
             [dependencies]\n{crate_name} = \"0.1.0\"\n"
        ),
    )
    .expect("write app manifest");
    fs::write(
        repo.join("src/main.rs"),
        format!(
            "fn main() {{ println!(\"{{}}\", {}::answer()); }}\n",
            crate_name.replace('-', "_")
        ),
    )
    .expect("write app main");
    fs::write(
        repo.join(".cargo/config.toml"),
        format!(
            "[source.crates-io]\nreplace-with = \"fixture\"\n\n[source.fixture]\ndirectory = \"{}\"\n",
            common::toml_string(vendor)
        ),
    )
    .expect("write cargo config");
}

fn run_soldr(worktree: &Path, soldr_root: &Path, home: &Path, args: &[&str]) -> (String, String) {
    let mut cmd = common::isolated_soldr_command();
    cmd.args(args)
        .current_dir(worktree)
        .env_key(soldr_cli::core::EnvKey::SoldrCacheDir, soldr_root)
        // Anchor toolchain_store under the fixture root so daemon maintenance
        // never scans or hardlinks the host's real RUSTUP_HOME (soldr#4663).
        .env_key(
            soldr_cli::core::EnvKey::SoldrToolchainStore,
            soldr_root.join("toolchain-store"),
        )
        .env_key(soldr_cli::core::EnvKey::SoldrAutoGcDisabled, "1")
        .env_key(soldr_cli::core::EnvKey::Home, home)
        .env_key(soldr_cli::core::EnvKey::Userprofile, home)
        .env_key(soldr_cli::core::EnvKey::RustupHome, caller_rustup_home())
        .env_key(soldr_cli::core::EnvKey::CargoHome, home.join("cargo"))
        .env_key(soldr_cli::core::EnvKey::SoldrAllowUnpinned, "1")
        .env_remove_key(soldr_cli::core::EnvKey::CargoTargetDir);
    let out = cmd.output().expect("spawn soldr");
    let stdout = String::from_utf8_lossy(&out.stdout).into_owned();
    let stderr = String::from_utf8_lossy(&out.stderr).into_owned();
    assert!(
        out.status.success(),
        "soldr {args:?} failed in {}\nstdout:\n{stdout}\nstderr:\n{stderr}",
        worktree.display()
    );
    (stdout, stderr)
}

fn strip_ansi(text: &str) -> String {
    let mut out = String::with_capacity(text.len());
    let mut chars = text.chars().peekable();
    while let Some(c) = chars.next() {
        if c == '\u{1b}' && chars.peek() == Some(&'[') {
            chars.next();
            for next in chars.by_ref() {
                if ('@'..='~').contains(&next) {
                    break;
                }
            }
            continue;
        }
        out.push(c);
    }
    out
}

fn crate_outcome(combined: &str, crate_name: &str) -> Option<&'static str> {
    let tag = format!("soldr[cache] {crate_name} [");
    let clean = strip_ansi(combined);
    clean.lines().find_map(|line| {
        let rest = &line[line.find(&tag)? + tag.len()..];
        if rest.starts_with("HIT") {
            Some("HIT")
        } else if rest.starts_with("MISS") {
            Some("MISS")
        } else {
            None
        }
    })
}

fn count_cowhash_files(root: &Path) -> usize {
    if !root.is_dir() {
        return 0;
    }
    let mut count = 0usize;
    let mut stack = vec![root.to_path_buf()];
    while let Some(dir) = stack.pop() {
        let Ok(entries) = fs::read_dir(&dir) else {
            continue;
        };
        for entry in entries.flatten() {
            let path = entry.path();
            if path.is_dir() {
                stack.push(path);
            } else if entry.file_name().to_string_lossy().starts_with(".cowhash-") {
                count += 1;
            }
        }
    }
    count
}

fn setup_three_worktrees(workdir: &Path) -> (PathBuf, PathBuf, PathBuf) {
    let vendor = workdir.join("vendor");
    let repo = workdir.join("repo");
    write_portable_fixture(&repo, &vendor, "portable-dep");
    git(&["init", "-q", "-b", "main"], &repo);
    git(
        &[
            "remote",
            "add",
            "origin",
            "https://github.com/forge-ci/soldr-snapshot-fixture.git",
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
            "initial",
        ],
        &repo,
    );
    let wt_a = workdir.join("wt-a");
    let wt_b = workdir.join("wt-b");
    let wt_c = workdir.join("wt-c");
    for wt in [&wt_a, &wt_b, &wt_c] {
        git(
            &[
                "worktree",
                "add",
                "-q",
                wt.to_str().expect("utf8 wt"),
                "HEAD",
            ],
            &repo,
        );
    }
    (wt_a, wt_b, wt_c)
}

fn assert_pax_archive_entry1_is_manifest(archive_path: &Path) {
    let f = fs::File::open(archive_path).expect("open archive");
    let dec = streaming::ZstdDecoder::new(f).expect("zstd");
    let mut tar = streaming::TarArchive::new(dec);
    let first = tar
        .entries()
        .expect("entries")
        .next()
        .expect("first")
        .expect("entry");
    assert_eq!(
        first.path().expect("path").as_ref(),
        Path::new("snapshot-manifest.json")
    );
}

fn assert_list_and_gc_surfaces(wt: &Path, root: &Path, home: &Path) {
    let (list_out, _) = run_soldr(wt, root, home, &["cache", "snapshot", "list", "--json"]);
    let list_json: serde_json::Value = serde_json::from_str(&list_out).expect("list json");
    assert_eq!(list_json["count"], 1);

    let (gc_dry_out, _) = run_soldr(
        wt,
        root,
        home,
        &[
            "cache",
            "snapshot",
            "gc",
            "--max-count",
            "0",
            "--dry-run",
            "--json",
        ],
    );
    let gc_dry_json: serde_json::Value = serde_json::from_str(&gc_dry_out).expect("gc dry json");
    assert_eq!(gc_dry_json["removed_count"], 1);
    assert_eq!(gc_dry_json["dry_run"], true);

    let (gc_out, _) = run_soldr(
        wt,
        root,
        home,
        &["cache", "snapshot", "gc", "--max-count", "0", "--json"],
    );
    let gc_json: serde_json::Value = serde_json::from_str(&gc_out).expect("gc json");
    assert_eq!(gc_json["removed_count"], 1);
    assert_eq!(gc_json["kept_count"], 0);
}

fn run_snapshot_capture(ws: &Path, root: &Path, home: &Path, archive: &Path, json: bool) -> String {
    let mut args = vec![
        "cache",
        "snapshot",
        "capture",
        "--workspace",
        ws.to_str().expect("utf8"),
        "--out",
        archive.to_str().expect("utf8"),
        "--zstd-level",
        "1",
    ];
    if json {
        args.push("--json");
    }
    run_soldr(ws, root, home, &args).0
}

fn run_snapshot_restore(
    ws: &Path,
    root: &Path,
    home: &Path,
    archive: &Path,
    replace_store: bool,
) -> serde_json::Value {
    let mut args = vec![
        "cache",
        "snapshot",
        "restore",
        "--workspace",
        ws.to_str().expect("utf8"),
        "--archive",
        archive.to_str().expect("utf8"),
    ];
    if replace_store {
        args.push("--replace-store");
    }
    args.push("--json");
    let (out, _) = run_soldr(ws, root, home, &args);
    serde_json::from_str(&out).expect("restore json")
}

#[test]
fn cross_worktree_plane1_snapshot_roundtrip_hits_and_survives_restart() {
    let workdir = unique_temp_dir("plane1-snapshot-e2e");
    let root_a = workdir.join("soldr-root-a");
    let root_b = workdir.join("soldr-root-b");
    let home = workdir.join("home");
    fs::create_dir_all(&home).expect("mkdir home");

    let cleanup = SnapshotFixtureCleanup::new(
        workdir.clone(),
        home.clone(),
        vec![root_a.clone(), root_b.clone()],
    );
    let (wt_a, wt_b, wt_c) = setup_three_worktrees(&workdir);

    let (out_a, err_a) = run_soldr(
        &wt_a,
        &root_a,
        &home,
        &["cargo", "check", "--offline", "-p", "portable-dep"],
    );
    assert_eq!(
        crate_outcome(&format!("{out_a}\n{err_a}"), "portable_dep"),
        Some("MISS")
    );

    let archive_path = workdir.join("snap.tar.zst");
    let cap_out = run_snapshot_capture(&wt_a, &root_a, &home, &archive_path, true);
    let cap_json: serde_json::Value = serde_json::from_str(&cap_out).expect("capture json");
    assert_eq!(cap_json["schema_version"], 1);
    assert_eq!(cap_json["action"], "capture");
    assert!(cap_json["zccache_entries"].as_u64().unwrap_or(0) >= 1);
    assert_pax_archive_entry1_is_manifest(&archive_path);

    let res_json = std::thread::scope(|scope| {
        let stop_a = scope.spawn(|| cleanup.stop_and_assert_exited(&root_a));
        let res = run_snapshot_restore(&wt_b, &root_b, &home, &archive_path, false);
        stop_a.join().expect("stop root_a daemon panicked");
        res
    });
    assert_eq!(res_json["zccache_seed"], "seeded");
    assert_eq!(res_json["match_kind"], "explicit_archive");
    assert!(res_json["files_materialized"].as_u64().unwrap_or(0) > 0);

    let (out_b, err_b) = run_soldr(
        &wt_b,
        &root_b,
        &home,
        &["cargo", "check", "--offline", "-p", "portable-dep"],
    );
    let combined_b = format!("{out_b}\n{err_b}");
    assert_eq!(
        crate_outcome(&combined_b, "portable_dep"),
        Some("HIT"),
        "{combined_b}"
    );
    assert!(!combined_b.contains("context_not_found"), "{combined_b}");

    let _ = run_soldr(&wt_b, &root_b, &home, &["daemon", "stop"]);
    let paths_b = soldr_cli::core::SoldrPaths::with_root(root_b.clone());
    let embedded_b = soldr_cli::zccache_embedded::embedded_version_root(&paths_b);
    let cowhash_before = count_cowhash_files(&embedded_b);

    let (out_c, err_c) = run_soldr(
        &wt_c,
        &root_b,
        &home,
        &["cargo", "check", "--offline", "-p", "portable-dep"],
    );
    let combined_c = format!("{out_c}\n{err_c}");
    assert_eq!(
        crate_outcome(&combined_c, "portable_dep"),
        Some("HIT"),
        "{combined_c}"
    );
    assert!(count_cowhash_files(&embedded_b) >= cowhash_before);

    std::thread::scope(|scope| {
        let stop_b = scope.spawn(|| cleanup.stop_and_assert_exited(&root_b));
        assert_list_and_gc_surfaces(&wt_b, &root_b, &home);
        stop_b.join().expect("stop root_b daemon panicked");
    });
}

#[test]
fn restore_guards_existing_store_and_replaces_only_with_flag() {
    let workdir = unique_temp_dir("plane1-replace-store");
    let root_a = workdir.join("soldr-root-a");
    let root_b = workdir.join("soldr-root-b");
    let home = workdir.join("home");
    fs::create_dir_all(&home).expect("mkdir home");

    let cleanup = SnapshotFixtureCleanup::new(
        workdir.clone(),
        home.clone(),
        vec![root_a.clone(), root_b.clone()],
    );

    let vendor_a = workdir.join("vendor-a");
    let repo_a = workdir.join("repo-a");
    write_portable_fixture(&repo_a, &vendor_a, "alpha-dep");

    let vendor_b = workdir.join("vendor-b");
    let repo_b = workdir.join("repo-b");
    write_portable_fixture(&repo_b, &vendor_b, "beta-dep");

    // Populate SOLDR_ROOT_A (alpha-dep + capture) and SOLDR_ROOT_B (beta-dep)
    // concurrently — they target disjoint workspaces and daemon roots.
    let archive_path = workdir.join("alpha.tar.zst");
    std::thread::scope(|scope| {
        let a_handle = scope.spawn(|| {
            run_soldr(
                &repo_a,
                &root_a,
                &home,
                &["cargo", "check", "--offline", "-p", "alpha-dep"],
            );
            run_snapshot_capture(&repo_a, &root_a, &home, &archive_path, false);
            cleanup.stop_and_assert_exited(&root_a);
        });
        let b_handle = scope.spawn(|| {
            run_soldr(
                &repo_b,
                &root_b,
                &home,
                &["cargo", "check", "--offline", "-p", "beta-dep"],
            );
        });
        a_handle.join().expect("root_a build+capture panicked");
        b_handle.join().expect("root_b build panicked");
    });

    // Restore WITHOUT `--replace-store` -> loud `skipped_existing_store`.
    let skip_json = run_snapshot_restore(&repo_a, &root_b, &home, &archive_path, false);
    assert_eq!(skip_json["zccache_seed"], "skipped_existing_store");
    assert_eq!(skip_json["files_materialized"], 0);

    // Restore WITH `--replace-store` -> quiesces daemon, swaps store, alpha-dep hits!
    let rep_json = run_snapshot_restore(&repo_a, &root_b, &home, &archive_path, true);
    assert_eq!(rep_json["zccache_seed"], "replaced_store");
    assert!(rep_json["files_materialized"].as_u64().unwrap_or(0) > 0);

    // Clean target in repo_a and build under SOLDR_ROOT_B -> HIT!
    fs::remove_dir_all(repo_a.join("target")).expect("clean target");
    let (hit_out, hit_err) = run_soldr(
        &repo_a,
        &root_b,
        &home,
        &["cargo", "check", "--offline", "-p", "alpha-dep"],
    );
    let combined = format!("{hit_out}\n{hit_err}");
    assert_eq!(
        crate_outcome(&combined, "alpha_dep"),
        Some("HIT"),
        "replaced store must serve alpha_dep HIT: {combined}"
    );

    cleanup.stop_and_assert_exited(&root_b);
}

#[test]
fn concurrent_four_thread_publish_race_for_snapshot_and_cook_bases() {
    let root = unique_temp_dir("publish-race-4685");
    let snap_bases = root.join("snapshots/bases");
    let barrier = Arc::new(Barrier::new(4));
    let mut snap_threads = Vec::new();
    for _ in 0..4 {
        let bases = snap_bases.clone();
        let b = Arc::clone(&barrier);
        snap_threads.push(std::thread::spawn(move || {
            b.wait();
            publish_immutable_dir(&bases, "race-key-0001", |staging| {
                fs::create_dir_all(staging.join("zccache"))?;
                fs::write(
                    staging.join("snapshot-manifest.json"),
                    b"{\"schema_version\":1}",
                )?;
                fs::write(staging.join("zccache/snapshot.json"), b"{\"schema\":1}")?;
                Ok(())
            })
        }));
    }
    let mut published = 0usize;
    for t in snap_threads {
        let (_, outcome) = t.join().expect("join").expect("publish ok");
        if outcome == PublishOutcome::Published {
            published += 1;
        }
    }
    assert_eq!(published, 1);
    let leftover: Vec<_> = fs::read_dir(&snap_bases)
        .expect("read_dir")
        .filter_map(Result::ok)
        .filter(|e| e.file_name().to_string_lossy().starts_with(".staging-"))
        .collect();
    assert!(leftover.is_empty(), "zero leftover .staging-* dirs allowed");

    // Same 4-thread race for `cook/unpacked/<sha>/`.
    let src_debug = root.join("src-target/debug");
    fs::create_dir_all(src_debug.join("deps")).expect("mkdir");
    fs::write(src_debug.join("deps/libdemo.rlib"), b"demo rlib bytes").expect("write");
    let cook_dir = root.join("cook");
    let packed = pack_cook_archive(&src_debug, &cook_dir).expect("pack");

    let cook_barrier = Arc::new(Barrier::new(4));
    let mut cook_threads = Vec::new();
    for _ in 0..4 {
        let archive = packed.path.clone();
        let cdir = cook_dir.clone();
        let sha = packed.sha256;
        let b = Arc::clone(&cook_barrier);
        cook_threads.push(std::thread::spawn(move || {
            b.wait();
            ensure_unpacked_cook_base(&archive, &cdir, &sha)
        }));
    }
    let mut cook_published = 0usize;
    for t in cook_threads {
        let (dir, outcome) = t.join().expect("join").expect("ensure unpacked ok");
        assert_eq!(dir, unpacked_dir_for_sha(&cook_dir, &packed.sha256));
        if outcome == PublishOutcome::Published {
            cook_published += 1;
        }
    }
    assert_eq!(cook_published, 1);
    let cook_leftover: Vec<_> = fs::read_dir(cook_dir.join("unpacked"))
        .expect("read_dir unpacked")
        .filter_map(Result::ok)
        .filter(|e| e.file_name().to_string_lossy().starts_with(".staging-"))
        .collect();
    assert!(
        cook_leftover.is_empty(),
        "zero leftover cook .staging-* dirs allowed"
    );
}
