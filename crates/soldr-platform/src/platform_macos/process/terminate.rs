//! macOS process termination.

use std::io;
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
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            format!("refusing to signal pid {pid}: not a single-process id"),
        ));
    };
    let term_result = signal_process_group(pgid, libc::SIGTERM);
    let grace = cleanup_budget.min(Duration::from_millis(100));
    let mut reaped = false;
    if !grace.is_zero() {
        if let Ok(Ok(_)) = kernal_api::rt::tokio::time::timeout(grace, child.wait()).await {
            reaped = true;
        }
    }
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
/// is already gone (ESRCH) counts as success.
pub fn signal_pid(pid: u32, force: bool) -> io::Result<()> {
    let signal = if force { libc::SIGKILL } else { libc::SIGTERM };
    // Refuse anything `pid_t` cannot represent as a single process, BEFORE
    // the syscall. `pid_t` is signed, so a `u32` above `i32::MAX` arrives at
    // `kill` as a negative number, and negative arguments do not mean "that
    // process": -N signals process group N, and -1 signals every process the
    // caller may signal. `signal_pid(4294967295, true)` would therefore
    // SIGKILL the user's entire session rather than one stale pid. Real
    // Linux and macOS pids never come near that range, but these values
    // arrive from pid files and environment variables, not only from
    // `Child::id()`.
    let target = libc::pid_t::try_from(pid).ok().filter(|pid| *pid > 0);
    let Some(target) = target else {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            format!("refusing to signal pid {pid}: not a single-process id"),
        ));
    };
    // SAFETY: kill(2) on a pid the caller captured. ESRCH — the process
    // exited between the probe and the signal — is success for a
    // terminate request.
    let rc = unsafe { libc::kill(target, signal) };
    if rc == 0 {
        return Ok(());
    }
    let error = io::Error::last_os_error();
    if error.raw_os_error() == Some(libc::ESRCH) {
        return Ok(());
    }
    Err(error)
}

/// One process to be verified and then signalled. This host has no handle
/// that pins the number, so it is signalled by number.
#[derive(Debug)]
pub struct ProcessHandle(u32);

impl ProcessHandle {
    /// Never fails here: [`signal_pid`] does the checking.
    pub fn open(pid: u32) -> io::Result<Self> {
        Ok(Self(pid))
    }

    /// Signal the process as [`signal_pid`] does.
    pub fn signal(&self, force: bool) -> io::Result<()> {
        signal_pid(self.0, force)
    }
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
