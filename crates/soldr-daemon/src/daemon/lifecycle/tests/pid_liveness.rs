#[cfg(test)]
mod pid_liveness_tests {
    use crate::daemon::lifecycle::*;
    use std::time::{Duration, Instant};

    // An exited-but-unreaped child must read as stopped.
    //
    // `kill(pid, 0)` succeeds for a zombie on every unix, so without a
    // per-platform state probe `wait_for_shutdown_responder` never observes
    // `Exited` and burns its whole timeout. This regression is silent on Linux
    // (which has `/proc/<pid>/stat`) and fatal on macOS, which is exactly how
    // it reached CI.
    #[test]
    fn exited_unreaped_child_is_not_alive() {
        if crate::platform::host::facts::os() == crate::platform::host::facts::HostOs::Windows {
            return;
        }
        let mut command = std::process::Command::new("/bin/sh");
        command.args(["-c", "exit 0"]);
        let stdio = running_process::SpawnStdio {
            stdin: running_process::StdioSource::Null,
            stdout: running_process::StdioSource::Null,
            stderr: running_process::StdioSource::Null,
            drain_timeout: None,
            show_console: false,
        };
        let mut child = running_process::spawn(&mut command, stdio).expect("spawn probe child");
        let pid = child.id();

        // Deliberately do NOT reap before probing — a reaped pid disappears
        // from the process table and would pass for the wrong reason.
        let deadline = Instant::now() + Duration::from_secs(10);
        let mut observed_stopped = false;
        while Instant::now() < deadline {
            if !pid_is_alive(pid) {
                observed_stopped = true;
                break;
            }
            std::thread::sleep(Duration::from_millis(25));
        }

        // Reap only after the assertion input is captured.
        let _ = child.wait();
        assert!(
            observed_stopped,
            "an exited, unreaped child must not report as alive; \
             pid {pid} still looked live after 10s"
        );
    }

    #[test]
    fn current_process_pid_is_never_displaced_or_signaled() {
        use crate::daemon::verified_process::{
            ExecutablePath, GenerationSlot, ProcessId, UnverifiedClaimOwner,
        };
        let self_pid = std::process::id();
        assert!(
            !pid_is_soldr_daemon(self_pid),
            "current process pid {self_pid} must never match pid_is_soldr_daemon"
        );
        // Self PID cannot even produce a VerifiedKillableDaemon token to pass
        // to `terminate_verified_daemon`.
        let claim = UnverifiedClaimOwner::from_route_claim(
            GenerationSlot::Legacy,
            ProcessId::current(),
            ExecutablePath::try_new(std::path::PathBuf::from("/bin/soldr-daemon"))
                .expect("non-empty exe"),
        );
        assert!(
            claim.verify_killable().is_none(),
            "current process pid {self_pid} must never verify as killable"
        );
    }
}
