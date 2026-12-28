//! soldr#4309: the spawn helper launches, kills and dies with its owner.
//!
//! The libtest binary re-enters itself to become the helper (and, for the
//! owner-death test, an owner process) through the `*_entry_point` tests.

use crate::bootstrap_env::EnvKey;
use std::path::PathBuf;
use std::process::Command;
use std::time::{Duration, Instant};

use std::io;

use kernal_api::spawn_helper::{enable_with_command, helper_pid, run_if_requested};
use kernal_api::{run_bounded_command, BoundedProcessError, SpawnSpec};

const OWNER_ENV: EnvKey = EnvKey::KernalApiSpawnHelperTestOwner;
const HELPER_DEATH_ENV: EnvKey = EnvKey::KernalApiSpawnHelperTestHelperDeath;

fn reentry(test: &str) -> Command {
    let mut command = Command::new(std::env::current_exe().expect("test exe"));
    command.args([test, "--exact", "--nocapture", "--test-threads=1"]);
    command
}

fn helper_command() -> Command {
    reentry("platform_linux::process::spawn_helper::tests::helper_entry_point")
}

#[test]
fn helper_entry_point() {
    run_if_requested();
}

#[test]
fn owner_entry_point() {
    let Some(dir) = OWNER_ENV.get_os() else {
        return;
    };
    let dir = PathBuf::from(dir);
    enable_with_command(helper_command()).expect("enable helper");
    let helper = helper_pid().expect("helper running");
    std::fs::write(dir.join("helper.pid"), helper.to_string()).expect("write helper pid");
    let script = format!("echo $$ > {}/child.pid; exec sleep 600", dir.display());
    let spec = SpawnSpec::new("sh")
        .args(["-c", &script])
        .kill_when_owner_dies(true);
    let _ = run_bounded_command(spec, Duration::from_secs(600), 1024);
}

fn enable() {
    enable_with_command(helper_command()).expect("enable helper");
    assert!(helper_pid().is_some(), "spawn helper should be running");
}

fn gone(pid: u32) -> bool {
    match std::fs::read_to_string(format!("/proc/{pid}/stat")) {
        Err(_) => true,
        Ok(stat) => stat
            .rsplit(')')
            .next()
            .is_some_and(|rest| rest.trim_start().starts_with('Z')),
    }
}

fn wait_gone(pid: u32, within: Duration) -> bool {
    let deadline = Instant::now() + within;
    while Instant::now() < deadline {
        if gone(pid) {
            return true;
        }
        std::thread::sleep(Duration::from_millis(20));
    }
    gone(pid)
}

fn read_pid(path: &std::path::Path, within: Duration) -> u32 {
    let deadline = Instant::now() + within;
    loop {
        if let Some(pid) = std::fs::read_to_string(path)
            .ok()
            .and_then(|text| text.trim().parse().ok())
        {
            return pid;
        }
        assert!(
            Instant::now() < deadline,
            "{} never appeared",
            path.display()
        );
        std::thread::sleep(Duration::from_millis(20));
    }
}

#[test]
fn spawns_through_the_helper_and_reports_exit_and_output() {
    enable();
    let helper = helper_pid().expect("helper");
    let spec = SpawnSpec::new("sh").args([
        "-c",
        "test \"$KSH_TEST\" = 1 || exit 9; echo out; echo err >&2; echo \"$PPID\" >&2; exit 7",
    ]);
    let spec = EnvKey::KshTest.set_on_spec(spec, "1");
    let output = run_bounded_command(spec, Duration::from_secs(30), 4096).expect("run");
    assert_eq!(output.exit.raw_code(), 7);
    assert_eq!(output.stdout, b"out\n");
    let stderr = String::from_utf8(output.stderr).expect("utf8");
    let mut lines = stderr.lines();
    assert_eq!(lines.next(), Some("err"));
    // The helper, not this process, is the child's parent.
    assert_eq!(lines.next(), Some(helper.to_string().as_str()));
}

#[test]
fn missing_program_is_a_spawn_error() {
    enable();
    let error = run_bounded_command(
        SpawnSpec::new("/nonexistent/kernal-spawn-helper-test"),
        Duration::from_secs(30),
        1024,
    )
    .expect_err("must fail");
    assert!(
        matches!(error, BoundedProcessError::Spawn(ref e) if e.kind() == io::ErrorKind::NotFound),
        "{error:?}"
    );
}

#[test]
fn bounded_timeout_kills_the_child_and_its_group() {
    enable();
    let dir = kernal_api::fs::TemporaryDirectory::new().expect("tempdir");
    let pidfile_tmp = dir.path().join("grandchild.pid.tmp");
    let pidfile = dir.path().join("grandchild.pid");
    let started = Instant::now();
    let error = run_bounded_command(
        SpawnSpec::new("sh")
            .arg("-c")
            .arg("sleep 600 & printf '%s\\n' \"$!\" > \"$1\" && mv \"$1\" \"$2\"; wait")
            .arg("_")
            .arg(&pidfile_tmp)
            .arg(&pidfile),
        // Generous timeout so loaded ARM64 runners always fork the grandchild
        // and publish its PID atomically before the deadline fires (soldr#5711).
        Duration::from_millis(1500),
        1024,
    )
    .expect_err("must time out");
    assert!(matches!(error, BoundedProcessError::TimedOut), "{error:?}");
    assert!(started.elapsed() < Duration::from_secs(15));
    let grandchild = read_pid(&pidfile, Duration::from_secs(5));
    if !wait_gone(grandchild, Duration::from_secs(5)) {
        // SAFETY: clean up leaked grandchild before failing the assertion.
        unsafe { libc::kill(grandchild as libc::pid_t, libc::SIGKILL) };
        panic!("group member {grandchild} survived");
    }
}

#[test]
fn concurrent_bounded_timeouts_kill_all_group_members() {
    // Regression for soldr#5711: simultaneous timeouts through the shared
    // spawn helper must never race leader reaping against `killpg` and strand
    // grandchildren.
    enable();
    let dir = kernal_api::fs::TemporaryDirectory::new().expect("tempdir");
    let handles: Vec<_> = (0..8)
        .map(|worker| {
            let base = dir.path().to_path_buf();
            std::thread::spawn(move || {
                for round in 0..2 {
                    let tmp = base.join(format!("gc-{worker}-{round}.pid.tmp"));
                    let pidfile = base.join(format!("gc-{worker}-{round}.pid"));
                    let error = run_bounded_command(
                        SpawnSpec::new("sh")
                            .arg("-c")
                            .arg(
                                "sleep 600 & printf '%s\\n' \"$!\" > \"$1\" && mv \"$1\" \"$2\"; wait",
                            )
                            .arg("_")
                            .arg(&tmp)
                            .arg(&pidfile),
                        Duration::from_millis(750),
                        1024,
                    )
                    .expect_err("must time out");
                    assert!(matches!(error, BoundedProcessError::TimedOut), "{error:?}");
                    let grandchild = read_pid(&pidfile, Duration::from_secs(5));
                    if !wait_gone(grandchild, Duration::from_secs(5)) {
                        // SAFETY: clean up leaked grandchild before failing.
                        unsafe { libc::kill(grandchild as libc::pid_t, libc::SIGKILL) };
                        panic!("worker {worker} round {round}: group member {grandchild} survived");
                    }
                }
            })
        })
        .collect();
    for handle in handles {
        handle.join().expect("worker thread panicked");
    }
}

#[test]
fn output_limit_kills_the_child() {
    enable();
    let error = run_bounded_command(
        SpawnSpec::new("sh").args(["-c", "yes; sleep 600"]),
        Duration::from_secs(30),
        4096,
    )
    .expect_err("must overflow");
    assert!(
        matches!(
            error,
            BoundedProcessError::OutputLimitExceeded { limit: 4096 }
        ),
        "{error:?}"
    );
}

#[test]
fn killing_the_owner_kills_the_helper_and_its_children() {
    let dir = kernal_api::fs::TemporaryDirectory::new().expect("tempdir");
    let mut owner = OWNER_ENV
        .set_on(
            &mut reentry("platform_linux::process::spawn_helper::tests::owner_entry_point"),
            dir.path(),
        )
        .stdout(std::process::Stdio::null())
        .spawn()
        .expect("spawn owner");
    let helper = read_pid(&dir.path().join("helper.pid"), Duration::from_secs(30));
    let child = read_pid(&dir.path().join("child.pid"), Duration::from_secs(30));
    assert!(!gone(helper) && !gone(child));
    owner.kill().expect("kill owner");
    let _ = owner.wait();
    assert!(
        wait_gone(helper, Duration::from_secs(10)),
        "helper {helper} survived its owner"
    );
    assert!(
        wait_gone(child, Duration::from_secs(10)),
        "child {child} survived its owner"
    );
}

fn block_on<F: std::future::Future>(future: F) -> F::Output {
    kernal_api::rt::tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .expect("runtime")
        .block_on(future)
}

#[test]
fn sessions_run_under_the_helper_and_stream_output() {
    enable();
    let helper = helper_pid().expect("helper");
    block_on(async {
        let session = SpawnSpec::new("sh")
            .args(["-c", "read line; echo \"$line $PPID\"; exit 3"])
            .stdin(kernal_api::StreamMode::Piped)
            .stdout(kernal_api::StreamMode::Piped)
            .stderr(kernal_api::StreamMode::Piped)
            .kill_when_owner_dies(true)
            .spawn_session(kernal_api::ProcessSessionOptions::default())
            .await
            .expect("session");
        session.write_stdin(b"hello\n").await.expect("stdin");
        session.close_stdin().await.expect("close");
        let mut stdout = Vec::new();
        while let Some(event) = session.next_output().await {
            if let kernal_api::ProcessOutputEvent::Chunk(kernal_api::ProcessOutputChunk::Stdout(
                bytes,
            )) = event
            {
                stdout.extend(bytes);
            }
        }
        assert_eq!(
            String::from_utf8(stdout).expect("utf8"),
            format!("hello {helper}\n")
        );
        let exit = session.wait().await.expect("wait");
        assert_eq!(exit.exit_code(), Some(3));
    });
}

#[test]
fn session_kill_reaps_the_child() {
    enable();
    block_on(async {
        let session = SpawnSpec::new("sleep")
            .arg("600")
            .spawn_session(kernal_api::ProcessSessionOptions::default())
            .await
            .expect("session");
        let pid = session.id();
        assert!(session.poll().await.expect("poll").is_none());
        session.kill().await.expect("kill");
        assert!(session.poll().await.expect("poll").is_some());
        assert!(wait_gone(pid, Duration::from_secs(5)));
    });
}

#[test]
fn helper_death_entry_point() {
    if HELPER_DEATH_ENV.get_os().is_none() {
        return;
    }
    enable();
    let helper = helper_pid().expect("helper");
    let marker_dir = kernal_api::fs::TemporaryDirectory::new().expect("marker dir");
    let marker = marker_dir.path().join("started");
    let killer_marker = marker.clone();
    let killer = std::thread::spawn(move || {
        // Wait until the child is actually running inside the helper so heavy
        // CI load cannot kill the helper before dispatch (which would fall back
        // to in-process `sleep 600` for the full 120s deadline).
        let wait_deadline = Instant::now() + Duration::from_secs(15);
        while !killer_marker.exists() && Instant::now() < wait_deadline {
            std::thread::sleep(Duration::from_millis(10));
        }
        // SAFETY: plain kill of the helper this process started.
        unsafe { libc::kill(helper as libc::pid_t, libc::SIGKILL) };
    });
    let started = Instant::now();
    let result = run_bounded_command(
        SpawnSpec::new("sh")
            .arg("-c")
            .arg("touch \"$1\"; exec sleep 600")
            .arg("_")
            .arg(&marker)
            .kill_when_owner_dies(true),
        Duration::from_secs(120),
        1024,
    );
    killer.join().expect("killer");
    assert!(
        result.is_err(),
        "a run must fail when its helper dies: {result:?}"
    );
    assert!(
        started.elapsed() < Duration::from_secs(20),
        "took {:?}",
        started.elapsed()
    );
    // Later runs fall back to the in-process spawn.
    let output = run_bounded_command(SpawnSpec::new("true"), Duration::from_secs(30), 1024)
        .expect("fallback run");
    assert_eq!(output.exit.raw_code(), 0);
}

#[test]
fn a_dead_helper_fails_in_flight_runs_promptly_and_later_runs_fall_back() {
    let status = HELPER_DEATH_ENV
        .set_on(
            &mut reentry("platform_linux::process::spawn_helper::tests::helper_death_entry_point"),
            "1",
        )
        .status()
        .expect("run helper-death scenario");
    assert!(status.success(), "helper-death scenario failed: {status:?}");
}
