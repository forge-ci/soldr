use super::{private_root_is_clean, reap_cgroup_holders, reap_private_root, reap_tmpdir_holders};
use soldr_core::core::CommandEnvExt as _;
use soldr_platform::process::test_child;
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};

#[test]
fn reaps_a_detached_process_that_kept_the_private_tmpdir() {
    if !crate::memory::is_linux() {
        return;
    }
    let dir = kernal_api::fs::TemporaryDirectory::new().unwrap();
    let tmpdir = dir.path().as_os_str();
    // Double-fork through `sh` + `setsid`, like a daemon: the survivor is
    // neither our child nor in our process group.
    let status = Command::new("sh")
        .args(["-c", "setsid sleep 300 >/dev/null 2>&1 &"])
        .env_key(soldr_core::core::EnvKey::Tmpdir, dir.path())
        .stdin(Stdio::null())
        .status()
        .expect("spawn detached sleep");
    assert!(status.success());
    let deadline = Instant::now() + Duration::from_secs(5);
    let mut leaked = Vec::new();
    while Instant::now() < deadline {
        // Wait until the survivor has exec'd `sleep`: mid-exec, `environ`
        // is briefly unreadable and the transient `sh` fork also matches.
        leaked = test_child::pids_with_env("TMPDIR", tmpdir);
        let settled = leaked.len() == 1
            && std::fs::read_to_string(format!("/proc/{}/comm", leaked[0]))
                .is_ok_and(|comm| comm.trim() == "sleep");
        if settled {
            break;
        }
        std::thread::sleep(Duration::from_millis(10));
    }
    assert_eq!(
        leaked.len(),
        1,
        "expected one detached sleep, found {leaked:?}"
    );

    assert_eq!(reap_tmpdir_holders(tmpdir), 1);
    assert!(
        test_child::pids_with_env("TMPDIR", tmpdir).is_empty(),
        "leaked process {leaked:?} survived the reap"
    );
}

#[test]
fn leaves_processes_with_another_tmpdir_alone() {
    if !crate::memory::is_linux() {
        return;
    }
    let mine = kernal_api::fs::TemporaryDirectory::new().unwrap();
    let other = kernal_api::fs::TemporaryDirectory::new().unwrap();
    let mut child = Command::new("sleep")
        .arg("300")
        .env_key(soldr_core::core::EnvKey::Tmpdir, other.path())
        .spawn()
        .expect("spawn sleep");

    assert_eq!(reap_tmpdir_holders(mine.path().as_os_str()), 0);
    assert!(test_child::pid_alive(child.id()));
    let _ = child.kill();
    let _ = child.wait();
}

#[test]
fn private_root_is_clean_detects_soldr_runtime_and_tmpdir_artifacts() {
    let dir = kernal_api::fs::TemporaryDirectory::new().expect("tmp");
    let root = dir.path();
    let soldr_dir = root.join("h").join(".soldr");
    let runtime_dir = root.join("r");
    std::fs::create_dir_all(&soldr_dir).expect("h/.soldr");
    std::fs::create_dir_all(&runtime_dir).expect("r");
    assert!(private_root_is_clean(root));

    let soldr_marker = soldr_dir.join("daemon.lock");
    std::fs::write(&soldr_marker, b"1").expect("write .soldr marker");
    assert!(!private_root_is_clean(root));
    std::fs::remove_file(&soldr_marker).expect("remove .soldr marker");
    assert!(private_root_is_clean(root));

    let runtime_marker = runtime_dir.join("broker.sock");
    std::fs::write(&runtime_marker, b"").expect("write r marker");
    assert!(!private_root_is_clean(root));
    std::fs::remove_file(&runtime_marker).expect("remove r marker");
    assert!(private_root_is_clean(root));

    let extra_tmp = root.join("sdrc-fixture");
    std::fs::create_dir_all(&extra_tmp).expect("create extra tmpdir entry");
    assert!(!private_root_is_clean(root));
    std::fs::remove_dir(&extra_tmp).expect("remove extra tmpdir entry");
    assert!(private_root_is_clean(root));
}

#[test]
fn reap_private_root_skips_scan_when_clean_and_reaps_when_dirty() {
    if !crate::memory::is_linux() {
        return;
    }
    let dir = kernal_api::fs::TemporaryDirectory::new().expect("tmp");
    let root = dir.path();
    let soldr_dir = root.join("h").join(".soldr");
    let runtime_dir = root.join("r");
    std::fs::create_dir_all(&soldr_dir).expect("h/.soldr");
    std::fs::create_dir_all(&runtime_dir).expect("r");

    // Clean root fast path skips `/proc` scan and returns 0 immediately.
    assert_eq!(reap_private_root(root, None), 0);

    // A detached daemon that writes into `h/.soldr` marks the root dirty and
    // is still reaped 100%.
    std::fs::write(soldr_dir.join("daemon.lock"), b"running").expect("daemon.lock");
    let status = Command::new("sh")
        .args(["-c", "setsid sleep 300 >/dev/null 2>&1 &"])
        .env_key(soldr_core::core::EnvKey::Tmpdir, root)
        .stdin(Stdio::null())
        .status()
        .expect("spawn detached sleep");
    assert!(status.success());
    let deadline = Instant::now() + Duration::from_secs(5);
    let mut leaked = Vec::new();
    while Instant::now() < deadline {
        leaked = test_child::pids_with_env("TMPDIR", root.as_os_str());
        let settled = leaked.len() == 1
            && std::fs::read_to_string(format!("/proc/{}/comm", leaked[0]))
                .is_ok_and(|comm| comm.trim() == "sleep");
        if settled {
            break;
        }
        std::thread::sleep(Duration::from_millis(10));
    }
    assert_eq!(leaked.len(), 1, "expected leaked sleep, got {leaked:?}");
    assert_eq!(reap_private_root(root, None), 1);
    assert!(test_child::pids_with_env("TMPDIR", root.as_os_str()).is_empty());
}

#[test]
fn reap_cgroup_holders_terminates_survivors_without_proc_scan() {
    if !crate::memory::is_linux() {
        return;
    }
    let cg = kernal_api::fs::TemporaryDirectory::new().expect("cg");
    std::fs::write(cg.path().join("cgroup.procs"), "").expect("empty procs");
    assert_eq!(reap_cgroup_holders(cg.path()), 0);

    let mut child = Command::new("sleep")
        .arg("300")
        .spawn()
        .expect("spawn sleep");
    let pid = child.id();
    std::fs::write(cg.path().join("cgroup.procs"), format!("{pid}\n")).expect("write procs");
    assert_eq!(reap_cgroup_holders(cg.path()), 1);
    let _ = child.wait();
    assert!(!test_child::pid_alive(pid));
}
