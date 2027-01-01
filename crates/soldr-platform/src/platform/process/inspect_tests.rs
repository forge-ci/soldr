//! Facade tests for the working-directory and child-enumeration probes.

use super::{child_pids, is_running_instance, working_directory};
use crate::host::facts::{os, HostOs};
use kernal_api::platform::process::{capture_identity, ProcessIdentityCapture};

fn identity_of(pid: u32) -> kernal_api::platform::process::ProcessIdentity {
    let ProcessIdentityCapture::Found(identity) = capture_identity(pid) else {
        panic!("no identity for pid {pid}");
    };
    identity
}

/// An exited process is not running, even while its parent still holds the
/// handle: `soldr broker stop` waited out its deadline on such a broker on
/// Windows and then failed to kill it with "Access is denied".
#[test]
fn an_exited_process_whose_handle_is_held_is_not_running() {
    assert!(is_running_instance(identity_of(std::process::id())));

    let windows = os() == HostOs::Windows;
    let mut command = std::process::Command::new(if windows { "cmd" } else { "true" });
    if windows {
        command.args(["/c", "exit"]);
    }
    let stdio = running_process::SpawnStdio {
        stdin: running_process::StdioSource::Null,
        stdout: running_process::StdioSource::Null,
        stderr: running_process::StdioSource::Null,
        drain_timeout: None,
        show_console: false,
    };
    let mut child = running_process::spawn(&mut command, stdio).expect("spawn child");
    // Before the wait: an unreaped child still has its identity on every host.
    let identity = identity_of(child.id());
    child.wait().expect("wait for child");
    let running = is_running_instance(identity);
    drop(child);
    assert!(!running, "an exited process was reported as running");
}

/// Where a host answers these probes at all, it must answer them about
/// the live process asked for: its own working directory, and a child it
/// just spawned — from a non-main thread, which is the case a reader of
/// the main task's procfs file alone would miss.
#[test]
fn working_directory_and_children_describe_the_live_process() {
    if let Some(cwd) = working_directory(std::process::id()) {
        assert_eq!(
            std::fs::canonicalize(cwd).expect("canonical cwd"),
            std::fs::canonicalize(std::env::current_dir().expect("cwd")).expect("canonical")
        );
    }
    if child_pids(std::process::id()).is_none() {
        return;
    }
    // The spawning thread stays alive until the probe has run: a child
    // whose parent thread exits is re-parented to a surviving thread.
    let (pid_tx, pid_rx) = std::sync::mpsc::channel();
    let (done_tx, done_rx) = std::sync::mpsc::channel::<()>();
    let spawner = std::thread::spawn(move || {
        let mut child = std::process::Command::new("sleep")
            .arg("30")
            .stdin(std::process::Stdio::null())
            .stdout(std::process::Stdio::null())
            .stderr(std::process::Stdio::null())
            .spawn()
            .expect("spawn child from a worker thread");
        pid_tx.send(child.id()).expect("send pid");
        let _ = done_rx.recv();
        let _ = child.kill();
        let _ = child.wait();
    });
    let pid = pid_rx.recv().expect("child pid");
    let found = child_pids(std::process::id()).expect("children of a live process");
    done_tx.send(()).expect("release spawner");
    spawner.join().expect("spawner thread");
    assert!(found.contains(&pid), "{found:?} lacks {pid}");
}
