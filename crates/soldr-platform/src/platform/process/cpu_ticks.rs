//! CPU-ticks probing for a process tree.

pub use crate::platform_imp::process::cpu_ticks::process_tree_cpu_ticks;

#[cfg(test)]
mod tests {
    use super::process_tree_cpu_ticks;

    /// soldr#4693: every supported platform must report CPU progress for a
    /// live process tree so single-unit LTO compiles do not trip the 300s
    /// no-progress watchdog.
    #[test]
    fn current_process_reports_some_cpu_ticks() {
        assert!(
            process_tree_cpu_ticks(std::process::id()).is_some(),
            "live process tree must return Some(ticks)"
        );
    }

    /// Vanished or impossible PIDs must yield `None`, never `Some(0)`.
    #[test]
    fn impossible_pids_return_none() {
        assert_eq!(process_tree_cpu_ticks(0), None);
        assert_eq!(process_tree_cpu_ticks(u32::MAX), None);
    }
}
