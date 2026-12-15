//! Process details used by the broker inventory and the on-disk lease.

use kernal_api::platform::process::{self, ProcessLiveness};
use std::path::PathBuf;

pub use crate::platform_imp::process::metadata::{
    arguments_and_environment, snapshot, start_time_unix,
};

/// Resolve the running process image through a retained liveness reference.
pub fn executable_path(pid: u32) -> Option<PathBuf> {
    process::executable_path(&ProcessLiveness::open(pid).ok()?).ok()
}

/// Process-table fields used to discover Soldr services and follow parent links.
pub struct ProcessEntry {
    /// Process identifier.
    pub pid: u32,
    /// Parent process identifier, when available.
    pub parent_pid: Option<u32>,
    /// Process name for display and candidate filtering.
    pub name: String,
    /// Whether the process is runnable, including sleeping processes.
    pub running: bool,
}

#[cfg(test)]
mod tests {
    use super::snapshot;

    #[test]
    fn snapshot_includes_current_process_and_excludes_pid_zero() {
        let entries = snapshot();
        assert!(
            entries.iter().all(|entry| entry.pid != 0),
            "process snapshot must never include pid 0"
        );
        let current_pid = std::process::id();
        let current = entries
            .iter()
            .find(|entry| entry.pid == current_pid)
            .unwrap_or_else(|| panic!("snapshot missing current pid {current_pid}"));
        assert!(
            !current.name.is_empty(),
            "current process entry must carry a non-empty name"
        );
        assert!(
            current.running,
            "current process entry must be marked running"
        );
    }

    /// soldr#4992: Windows `metadata::snapshot()` runs on every `soldr doctor`
    /// invocation. Calling `kernal_api::platform::host_processes::snapshot()`
    /// triggers `sysinfo::System::new_all()` (PDH CPU counters + per-process
    /// `OpenProcess`/PEB reads), which can exceed 15 s on Windows ARM64.
    /// Keep Windows on a direct ToolHelp process-table walk.
    #[test]
    fn windows_snapshot_uses_toolhelp_instead_of_full_sysinfo_scan() {
        let source = include_str!("../../platform_win/process/metadata.rs");
        let code: String = source
            .lines()
            .map(|line| line.split("//").next().unwrap_or(""))
            .collect::<Vec<_>>()
            .join("\n");

        assert!(
            !code.contains("host_processes::snapshot"),
            "platform_win/process/metadata.rs must not call kernal_api::platform::host_processes::snapshot"
        );
        assert!(
            !code.contains("System::new_all"),
            "platform_win/process/metadata.rs must not call sysinfo::System::new_all"
        );
        for required in [
            "CreateToolhelp32Snapshot",
            "Process32FirstW",
            "Process32NextW",
        ] {
            assert!(
                code.contains(required),
                "platform_win/process/metadata.rs must walk processes via ToolHelp ({required})"
            );
        }
    }
}
