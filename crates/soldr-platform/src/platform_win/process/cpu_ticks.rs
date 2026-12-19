//! Windows CPU-tick accounting for a process and its descendants via
//! `GetProcessTimes` (`kernal-api`) and ToolHelp32 (soldr#4693).

use std::collections::{HashMap, HashSet};
use windows_sys::Win32::Foundation::{CloseHandle, INVALID_HANDLE_VALUE};
use windows_sys::Win32::System::Diagnostics::ToolHelp::{
    CreateToolhelp32Snapshot, Process32FirstW, Process32NextW, PROCESSENTRY32W, TH32CS_SNAPPROCESS,
};

/// Upper bound on processes one tree reading visits.
const MAX_TREE_PROCESSES: usize = 4096;

fn children_by_parent() -> HashMap<u32, Vec<u32>> {
    let mut children: HashMap<u32, Vec<u32>> = HashMap::new();
    // SAFETY: `TH32CS_SNAPPROCESS` with pid 0 snapshots all processes; the
    // handle is validated before use and closed exactly once below.
    let snapshot = unsafe { CreateToolhelp32Snapshot(TH32CS_SNAPPROCESS, 0) };
    if snapshot == INVALID_HANDLE_VALUE || snapshot.is_null() {
        return children;
    }
    // SAFETY: `PROCESSENTRY32W` is POD; Win32 requires it zeroed with `dwSize` set.
    let mut entry: PROCESSENTRY32W = unsafe { std::mem::zeroed() };
    entry.dwSize = std::mem::size_of::<PROCESSENTRY32W>() as u32;
    // SAFETY: `snapshot` is valid and `entry` is properly sized.
    let mut more = unsafe { Process32FirstW(snapshot, &mut entry) } != 0;
    while more {
        if entry.th32ProcessID != 0 && entry.th32ProcessID != entry.th32ParentProcessID {
            children
                .entry(entry.th32ParentProcessID)
                .or_default()
                .push(entry.th32ProcessID);
        }
        // SAFETY: same invariants as `Process32FirstW`.
        more = unsafe { Process32NextW(snapshot, &mut entry) } != 0;
    }
    // SAFETY: `snapshot` came from `CreateToolhelp32Snapshot` and is owned here.
    unsafe {
        CloseHandle(snapshot);
    }
    children
}

/// Sum of kernel+user CPU time (100 ns units) for `root_pid` and every live
/// descendant. Returns `None` when `root_pid` is zero or has already vanished.
pub fn process_tree_cpu_ticks(root_pid: u32) -> Option<u64> {
    if root_pid == 0 {
        return None;
    }
    let mut total = kernal_api::platform::process::cpu_ticks_for_pid(root_pid)?;
    let children = children_by_parent();
    let mut seen = HashSet::from([root_pid]);
    let mut stack = vec![root_pid];
    while let Some(parent) = stack.pop() {
        for &child in children.get(&parent).map(Vec::as_slice).unwrap_or_default() {
            if seen.len() >= MAX_TREE_PROCESSES || !seen.insert(child) {
                continue;
            }
            if let Some(ticks) = kernal_api::platform::process::cpu_ticks_for_pid(child) {
                total = total.saturating_add(ticks);
            }
            stack.push(child);
        }
    }
    Some(total)
}
