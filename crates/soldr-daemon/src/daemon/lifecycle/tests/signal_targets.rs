//! soldr#5309: a number read from a route claim may only be signalled when it
//! is a process, and one that can have written the claim.
//!
//! Every scenario runs in child copies of this test binary, hard-linked as
//! `soldr` so they pass the executable-image check, and a wrong signal ends a
//! child instead of the test runner. A child takes its role from a file in its
//! working directory.

mod signal_targets_tests {
    use crate::daemon::lifecycle::*;
    use running_process::SpawnedChild;
    use soldr_core::core::{CommandEnvExt as _, SoldrPaths};
    use std::path::{Path, PathBuf};
    use std::process::Command;
    use std::time::{Duration, Instant};

    const ROLE_FILE: &str = "soldr5309-role";
    const TID_FILE: &str = "tid";
    const ENTRY: &str =
        "daemon::lifecycle::tests::signal_targets::signal_targets_tests::child_entry";

    fn helper_thread_id() -> u32 {
        let (sender, receiver) = std::sync::mpsc::channel();
        std::thread::spawn(move || {
            let link = std::fs::read_link("/proc/thread-self").expect("thread-self");
            let tid: u32 = link
                .file_name()
                .and_then(|name| name.to_str())
                .and_then(|name| name.parse().ok())
                .expect("tid");
            sender.send(tid).expect("send tid");
            std::thread::sleep(Duration::from_secs(60));
        });
        receiver.recv().expect("helper thread")
    }

    fn write_claim(paths: &SoldrPaths, pid: u32, exe: &Path, claimed_at_unix_ms: u64) {
        use prost::Message as _;
        let mut daemon =
            crate::daemon::backend_handle_adoption::current_daemon_process(paths, Some(30))
                .expect("daemon identity");
        daemon.pid = pid;
        daemon.exe_path = exe.to_path_buf();
        daemon.started_at_unix_ms = claimed_at_unix_ms;
        let claim = crate::daemon::backend_handle_adoption::broker_route_claim_path(paths);
        std::fs::create_dir_all(claim.parent().expect("claim dir")).expect("claim dir");
        let mut encoded = Vec::new();
        daemon.to_proto().encode(&mut encoded).expect("encode");
        std::fs::write(claim, encoded).expect("write claim");
    }

    fn unix_now_ms() -> u64 {
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .expect("clock after 1970")
            .as_millis() as u64
    }

    /// Role lines: the action, then the target pid or thread id (0 means "a
    /// helper thread of this process"), then the claim time.
    #[test]
    fn child_entry() {
        let Ok(role) = std::fs::read_to_string(ROLE_FILE) else {
            return;
        };
        let mut lines = role.lines();
        let action = lines.next().expect("action");
        if action == "victim" {
            let tid = helper_thread_id();
            std::fs::write("tid.tmp", tid.to_string()).expect("tid");
            std::fs::rename("tid.tmp", TID_FILE).expect("publish tid");
            std::thread::sleep(Duration::from_secs(60));
            return;
        }
        let mut target: u32 = lines.next().expect("target").parse().expect("number");
        if target == 0 {
            target = helper_thread_id();
        }
        let claimed_at: u64 = lines.next().expect("time").parse().expect("number");
        let claimed_at = if claimed_at == 0 {
            unix_now_ms()
        } else {
            claimed_at
        };
        if action == "signal" {
            assert!(
                crate::platform::process::terminate::signal_pid(target, false).is_err(),
                "a thread id is not a process"
            );
        } else {
            let paths = SoldrPaths::with_root(PathBuf::from("root"));
            let exe = std::env::current_exe().expect("exe");
            write_claim(&paths, target, &exe, claimed_at);
            preflight_displace_stale_daemon(&paths);
        }
        // Give a wrongly sent signal time to land before reporting success.
        std::thread::sleep(Duration::from_millis(200));
        std::fs::write("survived", "").expect("marker");
    }

    /// Thread ids that answer `kill` are a Linux trait.
    fn not_linux() -> bool {
        crate::platform::host::facts::os() != crate::platform::host::facts::HostOs::Linux
    }

    struct Harness {
        temp: kernal_api::fs::TemporaryDirectory,
    }

    impl Harness {
        fn new() -> Self {
            // Beside the test binary, so the `soldr` copy is a hard link.
            let image = std::env::current_exe().expect("exe");
            let temp = kernal_api::fs::TemporaryDirectory::new_in(image.parent().expect("dir"))
                .expect("tempdir");
            std::fs::hard_link(&image, temp.path().join("soldr")).expect("hard link");
            Self { temp }
        }

        fn spawn(&self, name: &str, role: &str) -> (SpawnedChild, PathBuf) {
            let dir = self.temp.path().join(name);
            std::fs::create_dir_all(&dir).expect("role dir");
            std::fs::write(dir.join(ROLE_FILE), role).expect("role");
            let mut command = Command::new(self.temp.path().join("soldr"));
            command
                .args([ENTRY, "--exact", "--test-threads=1"])
                .current_dir(&dir)
                .env_key(soldr_core::core::EnvKey::SoldrAllowEphemeralDisplace, "1")
                .env_remove_key(soldr_core::core::EnvKey::SoldrBrokerService);
            let stdio = running_process::SpawnStdio {
                stdin: running_process::StdioSource::Null,
                stdout: running_process::StdioSource::Null,
                stderr: running_process::StdioSource::Parent,
                drain_timeout: None,
                show_console: false,
            };
            let child = running_process::spawn(&mut command, stdio).expect("spawn child");
            (child, dir)
        }

        /// Run one caller to completion; it must not have been signalled.
        fn run_caller(&self, role: &str) {
            let (mut caller, dir) = self.spawn("caller", role);
            let status = caller.wait().expect("caller");
            assert_eq!(status, 0, "the caller was signalled: exit {status}");
            assert!(dir.join("survived").exists(), "the child entry did not run");
        }

        fn victim(&self) -> (Victim, u32) {
            let (child, dir) = self.spawn("victim", "victim");
            let victim = Victim(child);
            let deadline = Instant::now() + Duration::from_secs(30);
            loop {
                if let Ok(tid) = std::fs::read_to_string(dir.join(TID_FILE)) {
                    return (victim, tid.parse().expect("tid"));
                }
                assert!(Instant::now() < deadline, "victim did not start");
                std::thread::sleep(Duration::from_millis(10));
            }
        }
    }

    struct Victim(SpawnedChild);

    impl Victim {
        fn assert_alive(&mut self) {
            let status = self.0.try_wait().expect("poll victim");
            assert!(status.is_none(), "the victim was signalled: {status:?}");
        }
    }

    impl Drop for Victim {
        fn drop(&mut self) {
            let _ = self.0.kill();
            let _ = self.0.wait();
        }
    }

    #[test]
    fn a_claim_naming_the_callers_own_thread_is_never_signalled() {
        if not_linux() {
            return;
        }
        Harness::new().run_caller("preflight\n0\n0");
    }

    #[test]
    fn signal_pid_refuses_a_thread_id() {
        if not_linux() {
            return;
        }
        Harness::new().run_caller("signal\n0\n0");
    }

    #[test]
    fn a_claim_naming_another_processs_thread_is_never_signalled() {
        if not_linux() {
            return;
        }
        let harness = Harness::new();
        let (mut victim, tid) = harness.victim();
        harness.run_caller(&format!("preflight\n{tid}\n0"));
        victim.assert_alive();
    }

    /// The claim is dated 1970, so the process now holding its PID cannot have
    /// written it.
    #[test]
    fn a_process_started_after_the_claim_is_never_signalled() {
        if not_linux() {
            return;
        }
        let harness = Harness::new();
        let (mut victim, _) = harness.victim();
        harness.run_caller(&format!("preflight\n{}\n1", victim.0.id()));
        victim.assert_alive();
    }

    /// The guard rails must not disarm displacement of a real stale daemon.
    #[test]
    fn a_live_claimed_daemon_is_still_displaced() {
        if not_linux() {
            return;
        }
        let harness = Harness::new();
        let (mut victim, _) = harness.victim();
        let pid = victim.0.id();
        harness.run_caller(&format!("preflight\n{pid}\n0"));
        let status = victim.0.try_wait().expect("poll victim");
        assert!(status.is_some(), "the stale daemon was left running");
    }
}
