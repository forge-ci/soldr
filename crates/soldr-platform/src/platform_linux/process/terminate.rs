//! Linux process termination.

use std::io;
use std::os::fd::{AsRawFd as _, FromRawFd as _, OwnedFd};
use std::process::Child;
use std::time::Duration;

/// How a tree kill was carried out.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TreeKill {
    /// The whole tree was killed (`taskkill /T /F` or the signal group).
    TreeKilled,
    /// The tree kill failed; the direct child was killed instead.
    ProcessKilled,
}

/// Kill `child`'s whole process group (SIGTERM, then SIGKILL after a short
/// grace), falling back to killing the child itself.
pub fn terminate_tree(child: &mut Child) -> io::Result<TreeKill> {
    let pgid = child.id() as libc::pid_t;
    let term_result = signal_process_group(pgid, libc::SIGTERM);
    std::thread::sleep(Duration::from_millis(100));
    let kill_result = signal_process_group(pgid, libc::SIGKILL);
    if term_result.is_ok() || kill_result.is_ok() {
        return Ok(TreeKill::TreeKilled);
    }
    child.kill()?;
    Ok(TreeKill::ProcessKilled)
}

/// Immediately send `SIGKILL` to `pid`'s process group without blocking.
///
/// Safe to invoke from synchronous `Drop` guards when an async future owning a
/// process-group leader is dropped before completion. Out-of-range PIDs are
/// ignored rather than converted into negative group/broadcast signals.
pub fn kill_process_group_now(pid: u32) {
    if let Some(pgid) = libc::pid_t::try_from(pid).ok().filter(|p| *p > 0) {
        let _ = signal_process_group(pgid, libc::SIGKILL);
    }
}

/// Asynchronously terminate `child`'s owned process group and reap `child`
/// within `cleanup_budget` without blocking the executor thread.
pub async fn terminate_child_tree_async(
    child: &mut kernal_api::rt::tokio::process::Child,
    cleanup_budget: Duration,
) -> io::Result<TreeKill> {
    let started = std::time::Instant::now();
    let Some(pid) = child.id() else {
        return Ok(TreeKill::TreeKilled);
    };
    let Some(pgid) = libc::pid_t::try_from(pid).ok().filter(|p| *p > 0) else {
        return Err(not_a_process(pid));
    };
    let term_result = signal_process_group(pgid, libc::SIGTERM);
    let grace = cleanup_budget.min(Duration::from_millis(100));
    let mut reaped = false;
    if !grace.is_zero() {
        if let Ok(Ok(_)) = kernal_api::rt::tokio::time::timeout(grace, child.wait()).await {
            reaped = true;
        }
    }
    // Always follow with SIGKILL to the group even if the leader already exited:
    // a descendant may still hold inherited stdout/stderr pipes open.
    let kill_result = signal_process_group(pgid, libc::SIGKILL);
    let mut kind = if term_result.is_ok() || kill_result.is_ok() {
        TreeKill::TreeKilled
    } else {
        let _ = child.start_kill();
        TreeKill::ProcessKilled
    };
    if !reaped {
        let remaining = cleanup_budget.saturating_sub(started.elapsed());
        if !remaining.is_zero() {
            match kernal_api::rt::tokio::time::timeout(remaining, child.wait()).await {
                Ok(Ok(_)) => {}
                Ok(Err(_)) | Err(_) => {
                    kind = TreeKill::ProcessKilled;
                }
            }
        } else if child.try_wait().ok().flatten().is_none() {
            kind = TreeKill::ProcessKilled;
        }
    }
    Ok(kind)
}

/// Terminate a single PID with SIGTERM.
pub fn terminate_pid(pid: u32) {
    let _ = signal_pid(pid, false);
}

/// Signal a single PID: SIGTERM, or SIGKILL when `force` is set. A pid that
/// is already gone (ESRCH) counts as success; a thread id is refused.
pub fn signal_pid(pid: u32, force: bool) -> io::Result<()> {
    match ProcessHandle::open(pid) {
        Ok(process) => process.signal(force),
        Err(error) if error.raw_os_error() == Some(libc::ESRCH) => Ok(()),
        Err(error) => Err(error),
    }
}

/// One process, held from before the caller verifies it until it is signalled.
///
/// The pidfd keeps naming that process, so a number recycled in between is not
/// signalled. A kernel without pidfds leaves only the number.
#[derive(Debug)]
pub struct ProcessHandle {
    pid: libc::pid_t,
    pidfd: Option<OwnedFd>,
}

impl ProcessHandle {
    /// Open the process `pid`. Errors: ESRCH when there is none, and
    /// `InvalidInput` when the number is not a single process (soldr#5309).
    pub fn open(pid: u32) -> io::Result<Self> {
        // Refuse anything `pid_t` cannot represent as a single process, BEFORE
        // the syscall. `pid_t` is signed, so a `u32` above `i32::MAX` arrives
        // at `kill` as a negative number, and negative arguments do not mean
        // "that process": -N signals process group N, and -1 signals every
        // process the caller may signal. These values arrive from pid files
        // and environment variables, not only from `Child::id()`.
        let Some(target) = libc::pid_t::try_from(pid).ok().filter(|pid| *pid > 0) else {
            return Err(not_a_process(pid));
        };
        // SAFETY: pidfd_open takes a pid and flags and returns a new descriptor.
        let fd = unsafe { libc::syscall(libc::SYS_pidfd_open, target, 0) };
        if fd >= 0 {
            // SAFETY: the kernel just returned this descriptor to us alone.
            let pidfd = unsafe { OwnedFd::from_raw_fd(fd as libc::c_int) };
            return Ok(Self {
                pid: target,
                pidfd: Some(pidfd),
            });
        }
        let error = io::Error::last_os_error();
        match error.raw_os_error() {
            // A thread id: EINVAL on older kernels, ENOENT on newer ones.
            Some(libc::EINVAL | libc::ENOENT) => Err(not_a_process(pid)),
            // No pidfds (old kernel or seccomp).
            Some(libc::ENOSYS | libc::EPERM) if super::inspect::is_thread_group_leader(pid) => {
                Ok(Self {
                    pid: target,
                    pidfd: None,
                })
            }
            Some(libc::ENOSYS | libc::EPERM) => Err(not_a_process(pid)),
            _ => Err(error),
        }
    }

    /// SIGTERM, or SIGKILL when `force` is set. An exited process is success.
    pub fn signal(&self, force: bool) -> io::Result<()> {
        let signal = if force { libc::SIGKILL } else { libc::SIGTERM };
        let rc = match &self.pidfd {
            // SAFETY: the descriptor is a live pidfd; a null siginfo and zero
            // flags make this the pidfd form of kill(2).
            Some(pidfd) => unsafe {
                libc::syscall(
                    libc::SYS_pidfd_send_signal,
                    pidfd.as_raw_fd(),
                    signal,
                    std::ptr::null::<libc::siginfo_t>(),
                    0,
                )
            },
            // SAFETY: kill(2) on a positive pid.
            None => libc::c_long::from(unsafe { libc::kill(self.pid, signal) }),
        };
        if rc == 0 {
            return Ok(());
        }
        let error = io::Error::last_os_error();
        if error.raw_os_error() == Some(libc::ESRCH) {
            return Ok(());
        }
        Err(error)
    }
}

fn not_a_process(pid: u32) -> io::Error {
    io::Error::new(
        io::ErrorKind::InvalidInput,
        format!("refusing to signal pid {pid}: not a single-process id"),
    )
}

fn signal_process_group(pgid: libc::pid_t, signal: libc::c_int) -> io::Result<()> {
    // SAFETY: `pgid` is the spawned child's PID after `process_group(0)`.
    // Negating it asks the kernel to signal every member of the group.
    let rc = unsafe { libc::kill(-pgid, signal) };
    if rc == 0 {
        return Ok(());
    }
    let error = io::Error::last_os_error();
    if error.raw_os_error() == Some(libc::ESRCH) {
        return Ok(());
    }
    Err(error)
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::process::{Command, Stdio};

    #[test]
    fn signal_an_unallocated_pid_is_success_not_error() {
        // PID 999999 is effectively unallocated; ESRCH must map to Ok.
        signal_pid(999_999, false).expect("esrch is success");
    }

    #[test]
    fn terminate_tree_reports_esrch_group_as_killed() {
        // A child that already exited: the group is gone, so killpg fails
        // with ESRCH which signal_process_group treats as success.
        let mut child = Command::new("true")
            .stdout(Stdio::null())
            .stderr(Stdio::null())
            .spawn()
            .expect("spawn true");
        child.wait().expect("reap true");
        assert_eq!(
            terminate_tree(&mut child).expect("tree kill"),
            TreeKill::TreeKilled
        );
    }
}

#[cfg(test)]
mod out_of_range_pid_tests {
    use super::*;

    /// `pid_t` is signed. Without a range check, `kill(4294967295, SIGKILL)`
    /// is `kill(-1, SIGKILL)`, which the kernel reads as "every process this
    /// user may signal". A stale pid file or a mistyped environment variable
    /// would end the user's session. The value must be rejected before the
    /// syscall, not merely reported afterwards.
    #[test]
    fn a_pid_outside_pid_t_is_refused_without_signalling_anything() {
        for pid in [u32::MAX, i32::MAX as u32 + 1, 0] {
            let error = signal_pid(pid, true).expect_err("must not reach kill(2)");
            assert_eq!(error.kind(), io::ErrorKind::InvalidInput);
        }
    }

    /// The companion probe answers the same way: a pid the kernel cannot name
    /// is not alive. Left unguarded it returns `true`, because `kill(-1, 0)`
    /// succeeds whenever the caller can signal anything at all.
    #[test]
    fn a_pid_outside_pid_t_is_not_alive() {
        assert!(!crate::platform_linux::process::inspect::is_alive(u32::MAX));
        assert!(!crate::platform_linux::process::inspect::is_alive(0));
    }
}
