//! Reap processes a test left behind (soldr#3739, soldr#5689).
//!
//! Integration fixtures auto-start soldr daemons and brokers that detach
//! from the test's process group, so killing the group does not reach them;
//! about 25 fixtures left one alive per run until its 30-minute idle
//! timeout.
//!
//! Reaping prefers three escalating paths so fast unit tests never pay a
//! host-wide `/proc` walk:
//!
//! 1. If a Linux cgroup v2 leaf is active for this test, read its
//!    `cgroup.procs` and reap any survivors there (`cgroup.kill` after the
//!    SIGTERM grace period) -- zero `/proc` scan.
//! 2. Otherwise, if the test's private root is clean (`h/.soldr` and `r`
//!    are empty/absent and `TMPDIR` contains only the `h`/`r` skeleton),
//!    skip the `/proc` scan completely.
//! 3. Otherwise, fall back to the UID-filtered `/proc/*/environ` scan for
//!    processes carrying the test's exact `TMPDIR` value.

use soldr_platform::process::test_child::{self, TestSignal};
use std::ffi::OsStr;
use std::path::Path;
use std::time::{Duration, Instant};

const TERM_GRACE: Duration = Duration::from_secs(3);
const POLL: Duration = Duration::from_millis(25);

fn dir_is_empty(path: &Path) -> bool {
    match std::fs::read_dir(path) {
        Ok(mut entries) => entries.next().is_none(),
        Err(error) => error.kind() == std::io::ErrorKind::NotFound,
    }
}

fn tmpdir_has_only_skeleton(private_root: &Path) -> bool {
    let Ok(entries) = std::fs::read_dir(private_root) else {
        return false;
    };
    for entry in entries {
        let Ok(entry) = entry else {
            return false;
        };
        let name = entry.file_name();
        if name != OsStr::new("h") && name != OsStr::new("r") {
            return false;
        }
    }
    true
}

/// True when the test wrote no daemon/broker state into `h/.soldr`, `r`, or
/// leftover entries directly under `private_root` (`TMPDIR`).
pub(crate) fn private_root_is_clean(private_root: &Path) -> bool {
    dir_is_empty(&private_root.join("h").join(".soldr"))
        && dir_is_empty(&private_root.join("r"))
        && tmpdir_has_only_skeleton(private_root)
}

fn live_cgroup_pids(cgroup_dir: &Path, exclude_pid: u32) -> Vec<u32> {
    let Ok(raw) = std::fs::read_to_string(cgroup_dir.join("cgroup.procs")) else {
        return Vec::new();
    };
    raw.split_whitespace()
        .filter_map(|token| token.parse::<u32>().ok())
        .filter(|pid| *pid != exclude_pid)
        .collect()
}

fn terminate_pids(pids: &[u32], cgroup_dir: Option<&Path>) -> usize {
    if pids.is_empty() {
        return 0;
    }
    crate::write_stderr(&format!(
        "nextest wrapper: test left {} process(es) running ({pids:?}); terminating (soldr#3739)\n",
        pids.len()
    ));
    for pid in pids {
        test_child::signal_process(*pid, TestSignal::Terminate);
    }
    let deadline = Instant::now() + TERM_GRACE;
    while pids.iter().any(|pid| test_child::pid_alive(*pid)) && Instant::now() < deadline {
        std::thread::sleep(POLL);
    }
    if let Some(dir) = cgroup_dir {
        let remaining = live_cgroup_pids(dir, std::process::id());
        if !remaining.is_empty() && std::fs::write(dir.join("cgroup.kill"), "1").is_err() {
            for pid in remaining {
                test_child::signal_process(pid, TestSignal::Kill);
            }
        }
        return pids.len();
    }
    for pid in pids.iter().filter(|pid| test_child::pid_alive(**pid)) {
        test_child::signal_process(*pid, TestSignal::Kill);
    }
    pids.len()
}

/// Terminate every surviving process in a per-test Linux cgroup v2 leaf
/// without scanning `/proc` (soldr#5689). Returns how many were found.
pub(crate) fn reap_cgroup_holders(cgroup_dir: &Path) -> usize {
    let pids = live_cgroup_pids(cgroup_dir, std::process::id());
    terminate_pids(&pids, Some(cgroup_dir))
}

/// Terminate every process other than this one whose `TMPDIR` is `tmpdir`.
/// Returns how many were found.
pub(crate) fn reap_tmpdir_holders(tmpdir: &OsStr) -> usize {
    let me = std::process::id();
    let pids: Vec<u32> = test_child::pids_with_env("TMPDIR", tmpdir)
        .into_iter()
        .filter(|pid| *pid != me)
        .collect();
    terminate_pids(&pids, None)
}

/// Reap leaked descendants for `private_root`, preferring a confirmed
/// cgroup v2 leaf, then the clean-root fast path, and falling back to
/// [`reap_tmpdir_holders`] only when the private root has leftover state.
pub(crate) fn reap_private_root(private_root: &Path, cgroup_dir: Option<&Path>) -> usize {
    if let Some(dir) = cgroup_dir {
        return reap_cgroup_holders(dir);
    }
    if private_root_is_clean(private_root) {
        return 0;
    }
    reap_tmpdir_holders(private_root.as_os_str())
}

#[cfg(test)]
#[path = "reap_tests.rs"]
mod tests;
