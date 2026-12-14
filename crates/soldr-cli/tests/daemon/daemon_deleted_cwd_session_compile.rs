//! End-to-end RED -> GREEN regression tests for soldr#4763:
//!
//! A long-lived broker + daemon spawned from an ephemeral caller workspace
//! (e.g. a CI job `_work/` checkout or `cargo-chef` temp directory) must detach
//! its working directory to a durable path. Previously, neither `soldr-broker`
//! nor `soldr-daemon` called `set_current_dir`, so once the caller's workspace
//! was removed, `std::env::current_dir()` returned `ENOENT` forever. On the
//! next Rust `SESSION` compile, `library_metadata::set_durable_dir` opened
//! `FjallMetadataStore`, which triggered `lsm_tree::Config::default()` ->
//! `std::path::absolute(".lsm.data").expect("should be absolute path")` and
//! panicked every Tokio worker thread, dropping the `SESSION` relay before
//! `Exit` (`soldr: SESSION relay closed before Exit`).

use crate::common;
use soldr_cli::core::CommandEnvExt as _;

use std::fs;
use std::path::{Path, PathBuf};
use std::process::Command;

struct BrokerDaemonCleanup {
    home: PathBuf,
    cache_root: PathBuf,
}

impl Drop for BrokerDaemonCleanup {
    fn drop(&mut self) {
        let _ = soldr_cmd(&self.home, &self.cache_root)
            .args(["daemon", "stop"])
            .output();
        let _ = soldr_cmd(&self.home, &self.cache_root)
            .args(["broker", "stop"])
            .output();
    }
}

fn soldr_cmd(home: &Path, cache_root: &Path) -> Command {
    let mut cmd = common::isolated_soldr_command();
    cmd.env_key(soldr_cli::core::EnvKey::Home, home)
        .env_key(soldr_cli::core::EnvKey::Userprofile, home)
        .env_key(soldr_cli::core::EnvKey::XdgConfigHome, home.join(".config"))
        .env_key(
            soldr_cli::core::EnvKey::XdgRuntimeDir,
            home.join(".runtime"),
        )
        .env_key(soldr_cli::core::EnvKey::SoldrCacheDir, cache_root)
        .env_key(soldr_cli::core::EnvKey::SoldrDaemonOwnScope, "off")
        .env_remove_key(soldr_cli::core::EnvKey::SoldrBrokerAutospawn);
    cmd
}

fn resolve_rustc() -> PathBuf {
    let rustc = soldr_cli::core::EnvKey::Rustc
        .get_os()
        .map(PathBuf::from)
        .unwrap_or_else(|| PathBuf::from("rustc"));
    if rustc.is_absolute() {
        return rustc;
    }
    let output = Command::new("rustup")
        .args(["which", "rustc"])
        .output()
        .ok();
    if let Some(out) = output {
        if out.status.success() {
            let text = String::from_utf8_lossy(&out.stdout).trim().to_string();
            if !text.is_empty() {
                return PathBuf::from(text);
            }
        }
    }
    rustc
}

fn query_daemon_pid(home: &Path, cache_root: &Path, cwd: &Path) -> u64 {
    let status = soldr_cmd(home, cache_root)
        .args(["daemon", "status", "--json"])
        .current_dir(cwd)
        .output()
        .expect("query daemon status");
    assert!(
        status.status.success(),
        "daemon status failed: {}",
        String::from_utf8_lossy(&status.stderr)
    );
    let parsed: serde_json::Value =
        serde_json::from_slice(&status.stdout).expect("parse daemon status json");
    parsed["pid"]
        .as_u64()
        .unwrap_or_else(|| panic!("expected numeric pid in daemon status: {parsed}"))
}

fn assert_daemon_cwd_detached(pid: u64, ephemeral_ws: &Path) {
    let cwd_link = fs::read_link(format!("/proc/{pid}/cwd")).expect("read daemon /proc/<pid>/cwd");
    let cwd_str = cwd_link.to_string_lossy();
    assert!(
        !cwd_str.contains("(deleted)") && cwd_link != ephemeral_ws,
        "soldr-daemon (pid {pid}) retained ephemeral/deleted cwd: {cwd_str}"
    );
}

fn prepare_extern_dep_fixture(rustc: &Path, job2_ws: &Path, out_dir: &Path) -> (PathBuf, PathBuf) {
    let dep_rs = job2_ws.join("dep_crate.rs");
    let app_rs = job2_ws.join("app_crate.rs");
    fs::write(&dep_rs, "pub fn answer() -> u32 { 42 }\n").expect("write dep_crate.rs");
    fs::write(
        &app_rs,
        "pub fn main_val() -> u32 { dep_crate::answer() + 1 }\n",
    )
    .expect("write app_crate.rs");

    let dep_compile = Command::new(rustc)
        .args([
            "--crate-name",
            "dep_crate",
            "--crate-type",
            "rlib",
            "--edition",
            "2021",
        ])
        .arg(&dep_rs)
        .arg("--out-dir")
        .arg(out_dir)
        .current_dir(job2_ws)
        .output()
        .expect("compile dep_crate directly");
    assert!(
        dep_compile.status.success(),
        "direct rustc dep compile failed: {}",
        String::from_utf8_lossy(&dep_compile.stderr)
    );
    let dep_rlib = out_dir.join("libdep_crate.rlib");
    assert!(dep_rlib.exists(), "expected {}", dep_rlib.display());
    (app_rs, dep_rlib)
}

#[test]
fn issue_4763_deleted_caller_cwd_does_not_panic_daemon_session_compile() {
    let base = common::unique_temp_dir("issue-4763-deleted-cwd");
    let home = base.join("home");
    let cache_root = base.join("persistent-root");
    let ephemeral_ws = base.join("job1-ephemeral-work");
    let job2_ws = base.join("job2-work");
    let out_dir = job2_ws.join("out");
    fs::create_dir_all(home.join(".config")).expect("mkdir .config");
    fs::create_dir_all(home.join(".runtime")).expect("mkdir .runtime");
    fs::create_dir_all(&cache_root).expect("mkdir cache_root");
    fs::create_dir_all(&ephemeral_ws).expect("mkdir ephemeral_ws");
    fs::create_dir_all(&out_dir).expect("mkdir out_dir");

    let _cleanup = BrokerDaemonCleanup {
        home: home.clone(),
        cache_root: cache_root.clone(),
    };

    // Job #1 spawns the persistent broker and daemon while sitting inside an
    // ephemeral workspace directory.
    let start = soldr_cmd(&home, &cache_root)
        .args(["daemon", "start"])
        .current_dir(&ephemeral_ws)
        .output()
        .expect("run soldr daemon start");
    assert!(
        start.status.success(),
        "soldr daemon start failed: stdout={} stderr={}",
        String::from_utf8_lossy(&start.stdout),
        String::from_utf8_lossy(&start.stderr)
    );

    // Job #1 finishes and the runner wipes its workspace directory while the
    // persistent broker and daemon remain alive. On Windows this also proves
    // neither long-lived process holds an open handle to `ephemeral_ws`.
    fs::remove_dir_all(&ephemeral_ws)
        .expect("ephemeral caller workspace must be removable while broker and daemon stay alive");

    let daemon_pid = matches!(
        soldr_platform::host::facts::os(),
        soldr_platform::host::facts::HostOs::Linux
    )
    .then(|| query_daemon_pid(&home, &cache_root, &job2_ws));

    // Build a real `--extern` dependency crate so `library_inputs` enters
    // `library_metadata::set_durable_dir` -> `FjallMetadataStore::open_default`.
    let rustc = resolve_rustc();
    let (app_rs, dep_rlib) = prepare_extern_dep_fixture(&rustc, &job2_ws, &out_dir);

    // Job #2 runs a real SESSION compile through the persistent broker/daemon.
    let extern_arg = format!("dep_crate={}", dep_rlib.display());
    let app_compile = soldr_cmd(&home, &cache_root)
        .arg(&rustc)
        .args([
            "--crate-name",
            "app_crate",
            "--crate-type",
            "rlib",
            "--edition",
            "2021",
            "--extern",
            &extern_arg,
            "-L",
            &format!("dependency={}", out_dir.display()),
        ])
        .arg(&app_rs)
        .arg("--out-dir")
        .arg(&out_dir)
        .current_dir(&job2_ws)
        .output()
        .expect("run soldr wrapper compile");

    let daemon_log = fs::read_to_string(cache_root.join("daemon-spawn.log")).unwrap_or_default();
    let stderr = String::from_utf8_lossy(&app_compile.stderr);
    assert!(
        app_compile.status.success(),
        "soldr SESSION compile failed after caller cwd deletion (soldr#4763):\n\
         stderr:\n{stderr}\n\
         daemon-spawn.log:\n{daemon_log}"
    );
    assert!(
        !stderr.contains("SESSION relay closed before Exit"),
        "unexpected SESSION relay drop: {stderr}"
    );
    assert!(
        !daemon_log.contains("should be absolute path") && !daemon_log.contains("panicked at"),
        "daemon panicked while handling SESSION compile:\n{daemon_log}"
    );
    if let Some(pid) = daemon_pid {
        assert_daemon_cwd_detached(pid, &ephemeral_ws);
    }
}

#[test]
fn issue_4763_fjall_metadata_store_open_returns_error_when_cwd_is_deleted() {
    // Deleting a process's active cwd while keeping the process alive is a
    // Unix-only filesystem semantic; Windows forbids deleting an active cwd.
    if matches!(
        soldr_platform::host::facts::os(),
        soldr_platform::host::facts::HostOs::Windows
    ) {
        return;
    }
    const CHILD_ENV: soldr_cli::core::EnvKey =
        soldr_cli::core::EnvKey::SoldrTestIssue4763DeletedCwdChild;
    if CHILD_ENV.get_os().is_some() {
        let base = common::unique_temp_dir("issue-4763-kv-child");
        let doomed = base.join("doomed-cwd");
        let kv_dir = base.join("kv");
        fs::create_dir_all(&doomed).expect("mkdir doomed");
        std::env::set_current_dir(&doomed).expect("chdir doomed");
        fs::remove_dir_all(&doomed).expect("unlink doomed cwd");

        let result = zccache::core::kv_store::FjallMetadataStore::open_default(&kv_dir);
        assert!(
            result.is_err(),
            "FjallMetadataStore::open_default must return Err instead of panicking when cwd is deleted"
        );
        let err = result.err().expect("error");
        assert_eq!(err.kind(), std::io::ErrorKind::NotFound);
        return;
    }

    let exe = std::env::current_exe().expect("current test binary");
    let output = Command::new(exe)
        .args([
            "--exact",
            "daemon_deleted_cwd_session_compile::issue_4763_fjall_metadata_store_open_returns_error_when_cwd_is_deleted",
            "--nocapture",
        ])
        .env_key(CHILD_ENV, "1")
        .output()
        .expect("spawn isolated child test");
    assert!(
        output.status.success(),
        "isolated deleted-cwd FjallMetadataStore test failed (likely panicked in lsm-tree):\n\
         stdout:\n{}\n\
         stderr:\n{}",
        String::from_utf8_lossy(&output.stdout),
        String::from_utf8_lossy(&output.stderr)
    );
}
