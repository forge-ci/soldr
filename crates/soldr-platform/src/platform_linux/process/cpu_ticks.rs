//! Linux CPU-tick accounting for a process and its descendants via `/proc`.

use std::collections::HashSet;

/// Upper bound on processes one tree reading visits.
const MAX_TREE_PROCESSES: usize = 4096;

/// Sum of user+system ticks for `root_pid` and every live descendant, read from
/// `/proc`. Returns `None` when `root_pid` is zero or has already vanished.
pub fn process_tree_cpu_ticks(root_pid: u32) -> Option<u64> {
    if root_pid == 0 {
        return None;
    }
    let mut total = kernal_api::platform::process::cpu_ticks_for_pid(root_pid)?;
    let mut seen = HashSet::from([root_pid]);
    let mut stack = vec![root_pid];
    while let Some(parent) = stack.pop() {
        let Ok(tasks) = std::fs::read_dir(format!("/proc/{parent}/task")) else {
            continue;
        };
        for task in tasks.flatten() {
            let Ok(children) = std::fs::read_to_string(task.path().join("children")) else {
                continue;
            };
            for child in children
                .split_whitespace()
                .filter_map(|value| value.parse::<u32>().ok())
            {
                if child == 0 || seen.len() >= MAX_TREE_PROCESSES || !seen.insert(child) {
                    continue;
                }
                if let Some(ticks) = kernal_api::platform::process::cpu_ticks_for_pid(child) {
                    total = total.saturating_add(ticks);
                }
                stack.push(child);
            }
        }
    }
    Some(total)
}
