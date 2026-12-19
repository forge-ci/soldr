//! macOS CPU-tick accounting for a process and its descendants via
//! `proc_pid_rusage` (`kernal-api`) and `proc_listchildpids` (soldr#4693).

use std::collections::HashSet;

/// Upper bound on processes one tree reading visits.
const MAX_TREE_PROCESSES: usize = 4096;

/// Sum of user+system CPU time for `root_pid` and every live descendant.
/// Returns `None` when `root_pid` is zero or has already vanished.
pub fn process_tree_cpu_ticks(root_pid: u32) -> Option<u64> {
    if root_pid == 0 {
        return None;
    }
    let root = i32::try_from(root_pid).ok()?;
    let mut total = kernal_api::platform::process::cpu_ticks_for_pid(root_pid)?;
    let mut seen = HashSet::from([root]);
    let mut stack = vec![root];
    let mut buffer = vec![0_i32; 1024];
    while let Some(parent) = stack.pop() {
        let bytes = i32::try_from(std::mem::size_of_val(buffer.as_slice())).unwrap_or(i32::MAX);
        // SAFETY: `buffer` is writable for `bytes`; `proc_listchildpids` returns a PID count.
        let count = unsafe { libc::proc_listchildpids(parent, buffer.as_mut_ptr().cast(), bytes) };
        let Ok(count) = usize::try_from(count) else {
            continue;
        };
        for &child in &buffer[..count.min(buffer.len())] {
            if child <= 0 || seen.len() >= MAX_TREE_PROCESSES || !seen.insert(child) {
                continue;
            }
            if let Ok(child_u32) = u32::try_from(child) {
                if let Some(ticks) = kernal_api::platform::process::cpu_ticks_for_pid(child_u32) {
                    total = total.saturating_add(ticks);
                }
            }
            stack.push(child);
        }
    }
    Some(total)
}
