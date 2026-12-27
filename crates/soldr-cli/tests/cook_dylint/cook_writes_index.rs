//! Integration tests for `soldr cook`'s cross-repo shared-artifact indexing
//! (#577).
//!
//! Spawns `soldr-daemon` against a sandboxed `~/.soldr/` and drives the
//! indexing flow end-to-end via the public packer (`cache_lib::cook_archive`)
//! and client IPC helpers (`daemon::client::cook_record` / `cook_lookup`).
//!
//! Docker harness gate: every test short-circuits unless
//! `SOLDR_COOK_DOCKER_HARNESS=1` is set. The supported runner is
//! `bench/cook_in_docker.sh`. Bare-host `cargo test` runs skip
//! everything so the host developer's soldr singleton stays
//! untouched (see meta #579 + `docs/CONTRIBUTING_COOK.md`).

use std::fs::File;
use std::io::Write;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::time::Duration;

use soldr_cli::cache_lib::cook_archive::{
    artifact_path_for_sha, cook_cache_dir, pack_cook_archive,
};
use soldr_cli::core::git::{
    cargo_lock_is_gitignored, cargo_lock_is_tracked, find_git_worktree_root, normalize_origin_url,
    origin_url,
};
use soldr_cli::daemon::client::{self, cook_lookup, cook_record, CookLookupOutcome};

use crate::common;

const HARNESS_ENV: &str = "SOLDR_COOK_DOCKER_HARNESS";

fn harness_enabled() -> bool {
    matches!(
        soldr_cli::core::EnvKey::SoldrCookDockerHarness
            .var()
            .ok()
            .as_deref(),
        Some("1") | Some("true") | Some("yes")
    )
}

fn skip_unless_in_container(test_name: &str) -> bool {
    if harness_enabled() {
        return false;
    }
    println!("{test_name}: skipped — {HARNESS_ENV} not set. Run via bench/cook_in_docker.sh.");
    true
}

fn unique_temp_dir(label: &str) -> kernal_api::fs::TemporaryDirectory {
    kernal_api::fs::TemporaryDirectory::in_directory(
        std::env::temp_dir(),
        &format!("soldr-cook-{label}-"),
    )
    .expect("create cook test directory")
}

fn write_file(p: &Path, bytes: &[u8]) {
    if let Some(parent) = p.parent() {
        std::fs::create_dir_all(parent).expect("mkdir");
    }
    let mut f = File::create(p).expect("create");
    f.write_all(bytes).expect("write");
}

fn soldr_daemon_bin() -> PathBuf {
    let soldr = common::soldr_bin();
    let parent = soldr.parent().expect("CARGO_BIN_EXE_soldr has a parent");
    let stem = if matches!(
        soldr_platform::host::facts::os(),
        soldr_platform::host::facts::HostOs::Windows
    ) {
        "soldr-daemon.exe"
    } else {
        "soldr-daemon"
    };

    parent.join(stem)
}

fn direct_sock(root: &Path) -> PathBuf {
    common::isolated_daemon::isolated_daemon_control_endpoint(&soldr_daemon_bin(), root)
}

struct DaemonProc {
    _daemon: common::isolated_daemon::IsolatedDaemon,
    cache_root: PathBuf,
}

impl DaemonProc {
    fn spawn(cache_root: &Path, home_root: &Path) -> Self {
        let daemon = common::isolated_daemon::IsolatedDaemon::spawn_with_readiness_timeout(
            &soldr_daemon_bin(),
            cache_root,
            home_root,
            Duration::from_secs(40),
        );
        Self {
            _daemon: daemon,
            cache_root: cache_root.to_path_buf(),
        }
    }

    fn sock_path(&self) -> PathBuf {
        direct_sock(&self.cache_root)
    }
}

/// Synthetic minimal `target/release/` tree mimicking what
/// `cargo chef cook` produces post-trim.
fn write_synthetic_target_release(root: &Path) {
    write_file(&root.join("deps").join("libfoo-abc.rlib"), b"rlib foo\n");
    write_file(&root.join("deps").join("libbar-def.rmeta"), b"rmeta bar\n");
    write_file(&root.join("deps").join("libbaz-ghi.rlib"), b"rlib baz\n");
}

fn run_git_in(dir: &Path, args: &[&str]) {
    let status = Command::new("git")
        .arg("-C")
        .arg(dir)
        .args(args)
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status()
        .expect("git");
    assert!(status.success(), "git {args:?} failed in {}", dir.display());
}

/// Initialize a real git repo with `Cargo.lock` committed and an
/// `origin` remote pointed at `origin_url`.
fn init_git_repo_with_origin(repo: &Path, origin: &str) {
    std::fs::create_dir_all(repo).unwrap();
    run_git_in(repo, &["init", "-q", "-b", "main"]);
    run_git_in(repo, &["config", "user.email", "cook@example.com"]);
    run_git_in(repo, &["config", "user.name", "cook test"]);
    run_git_in(repo, &["remote", "add", "origin", origin]);
    write_file(
        &repo.join("Cargo.toml"),
        b"[package]\nname='ci'\nversion='0'\n",
    );
    write_file(&repo.join("Cargo.lock"), b"# lockfile\n");
    run_git_in(repo, &["add", "Cargo.toml", "Cargo.lock"]);
    run_git_in(repo, &["commit", "-q", "-m", "init"]);
}

#[test]
fn end_to_end_pack_then_record_then_lookup_hits() {
    if skip_unless_in_container("end_to_end_pack_then_record_then_lookup_hits") {
        return;
    }
    let cache_root_dir = unique_temp_dir("e2e-cache");
    let cache_root = cache_root_dir.path().to_path_buf();
    let home_root_dir = unique_temp_dir("e2e-home");
    let home_root = home_root_dir.path().to_path_buf();
    // soldr#3193: stop the broker this HOME spawns when the test ends.
    let _broker = crate::common::BrokerHomeGuard::new(&cache_root, &home_root);
    let daemon = DaemonProc::spawn(&cache_root, &home_root);
    let sock = daemon.sock_path();

    // Pack a synthetic target/release tree into ~/.soldr/cache/cook/.
    let project_target_dir = unique_temp_dir("e2e-project");
    let project_target = project_target_dir.path().join("target");
    let release_dir = project_target.join("release");
    write_synthetic_target_release(&release_dir);
    let paths = soldr_cli::core::SoldrPaths::with_root(cache_root.clone());
    let cook_dir = cook_cache_dir(&paths);
    std::fs::create_dir_all(&cook_dir).unwrap();
    let packed = pack_cook_archive(&release_dir, &cook_dir).expect("pack");
    assert_eq!(
        packed.path,
        artifact_path_for_sha(&cook_dir, &packed.sha256)
    );
    assert!(packed.path.is_file());

    // Register with the daemon.
    cook_record(
        &sock,
        [0xA1u8; 32],
        "x86_64-unknown-linux-gnu".to_string(),
        "release".to_string(),
        "1.94.1".to_string(),
        "rustc 1.94.1 (test)".to_string(),
        packed.sha256,
        packed.size_bytes,
        Some("https://github.com/zackees/soldr".to_string()),
        "cook --release".to_string(),
    )
    .expect("cook_record");

    // Subsequent lookup hits.
    let outcome = cook_lookup(
        &sock,
        [0xA1u8; 32],
        "x86_64-unknown-linux-gnu".to_string(),
        "release".to_string(),
        "1.94.1".to_string(),
        "rustc 1.94.1 (test)".to_string(),
        Some("https://github.com/zackees/soldr".to_string()),
    )
    .expect("cook_lookup");

    match outcome {
        CookLookupOutcome::Hit {
            sha256,
            path,
            size_bytes,
            origin_url_normalized,
            ..
        } => {
            assert_eq!(sha256, packed.sha256);
            assert_eq!(size_bytes, packed.size_bytes);
            assert_eq!(
                origin_url_normalized.as_deref(),
                Some("https://github.com/zackees/soldr"),
            );
            assert!(
                path.ends_with(".tar.zst"),
                "expected <sha256>.tar.zst path, got {path}"
            );
            // The daemon's reported path matches what the packer
            // produced.
            assert_eq!(PathBuf::from(&path), packed.path);
        }
        CookLookupOutcome::Miss { .. } => panic!("expected CookHit"),
    }

    // Daemon Status reflects the indexed row.
    let status = client::status(&sock).expect("status");
    let cook = status.cook_stats_or_zero();
    assert_eq!(cook.entries, 1);
    assert_eq!(cook.total_bytes, packed.size_bytes);
}

fn block_on_single_thread<F: std::future::Future>(future: F) -> F::Output {
    let rt = kernal_api::rt::tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .expect("single-thread tokio runtime");
    rt.block_on(future)
}

#[test]
fn origin_url_helper_extracts_and_normalizes() {
    if skip_unless_in_container("origin_url_helper_extracts_and_normalizes") {
        return;
    }
    block_on_single_thread(async {
        let repo_dir = unique_temp_dir("origin-repo");
        let repo = repo_dir.path().to_path_buf();
        init_git_repo_with_origin(&repo, "https://User:PASS@GitHub.com/Owner/Repo.git");
        let out = origin_url(&repo).await.expect("origin_url");
        assert_eq!(out, "https://github.com/Owner/Repo");

        // find_git_worktree_root walks up.
        let nested = repo.join("a").join("b");
        std::fs::create_dir_all(&nested).unwrap();
        let resolved = find_git_worktree_root(&nested).expect("worktree root");
        // Compare canonical paths on Windows where temp paths sometimes
        // surface with a short-name prefix.
        let resolved = std::fs::canonicalize(&resolved).unwrap_or(resolved);
        let repo_canon = std::fs::canonicalize(&repo).unwrap_or(repo);
        assert_eq!(resolved, repo_canon);
    });
}

#[test]
fn cargo_lock_tracked_returns_true_after_commit() {
    if skip_unless_in_container("cargo_lock_tracked_returns_true_after_commit") {
        return;
    }
    block_on_single_thread(async {
        let repo_dir = unique_temp_dir("tracked-repo");
        let repo = repo_dir.path().to_path_buf();
        init_git_repo_with_origin(&repo, "git@github.com:zackees/soldr.git");
        assert!(cargo_lock_is_tracked(&repo).await);
        assert!(!cargo_lock_is_gitignored(&repo).await);
    });
}

#[test]
fn cargo_lock_tracked_returns_false_when_lock_is_untracked() {
    if skip_unless_in_container("cargo_lock_tracked_returns_false_when_lock_is_untracked") {
        return;
    }
    block_on_single_thread(async {
        let repo_dir = unique_temp_dir("untracked-repo");
        let repo = repo_dir.path().to_path_buf();
        std::fs::create_dir_all(&repo).unwrap();
        run_git_in(&repo, &["init", "-q", "-b", "main"]);
        run_git_in(&repo, &["config", "user.email", "u@example.com"]);
        run_git_in(&repo, &["config", "user.name", "u"]);
        write_file(
            &repo.join("Cargo.toml"),
            b"[package]\nname='x'\nversion='0'\n",
        );
        write_file(&repo.join("Cargo.lock"), b"# lock\n");
        run_git_in(&repo, &["add", "Cargo.toml"]);
        run_git_in(&repo, &["commit", "-q", "-m", "no lock"]);
        // Cargo.lock exists on disk but is NOT in git.
        assert!(!cargo_lock_is_tracked(&repo).await);
    });
}

#[test]
fn cargo_lock_gitignored_returns_true_when_pattern_matches() {
    if skip_unless_in_container("cargo_lock_gitignored_returns_true_when_pattern_matches") {
        return;
    }
    block_on_single_thread(async {
        let repo_dir = unique_temp_dir("gitignored-repo");
        let repo = repo_dir.path().to_path_buf();
        std::fs::create_dir_all(&repo).unwrap();
        run_git_in(&repo, &["init", "-q", "-b", "main"]);
        run_git_in(&repo, &["config", "user.email", "u@example.com"]);
        run_git_in(&repo, &["config", "user.name", "u"]);
        write_file(&repo.join(".gitignore"), b"Cargo.lock\n");
        write_file(
            &repo.join("Cargo.toml"),
            b"[package]\nname='x'\nversion='0'\n",
        );
        write_file(&repo.join("Cargo.lock"), b"# ignored lock\n");
        run_git_in(&repo, &["add", "Cargo.toml", ".gitignore"]);
        run_git_in(&repo, &["commit", "-q", "-m", "gitignore"]);
        assert!(cargo_lock_is_gitignored(&repo).await);
        assert!(!cargo_lock_is_tracked(&repo).await);
    });
}

#[test]
fn no_git_workspace_reports_no_origin_and_no_worktree() {
    if skip_unless_in_container("no_git_workspace_reports_no_origin_and_no_worktree") {
        return;
    }
    block_on_single_thread(async {
        let dir_dir = unique_temp_dir("no-git");
        let dir = dir_dir.path().to_path_buf();
        write_file(
            &dir.join("Cargo.toml"),
            b"[package]\nname='nogit'\nversion='0'\n",
        );
        write_file(&dir.join("Cargo.lock"), b"# lock\n");
        assert!(find_git_worktree_root(&dir).is_none());
        assert!(origin_url(&dir).await.is_none());
        assert!(!cargo_lock_is_tracked(&dir).await);
        assert!(!cargo_lock_is_gitignored(&dir).await);
    });
}

// Pure unit-style coverage of normalize_origin_url that's safe to run
// outside the harness too — exercised via the wrapper functions above
// in the harness path but useful as a smoke check anywhere.
#[test]
fn normalize_origin_url_matches_design_examples() {
    assert_eq!(
        normalize_origin_url("https://USER:PASS@GitHub.com:443/Owner/Repo.git"),
        "https://github.com/Owner/Repo"
    );
    assert_eq!(
        normalize_origin_url("git@github.com:Owner/Repo.git"),
        "https://github.com/Owner/Repo"
    );
}
