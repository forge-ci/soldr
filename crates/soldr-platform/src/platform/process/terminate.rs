//! Process-tree termination and escalation.

pub use crate::platform_imp::process::terminate::{
    kill_process_group_now, signal_pid, terminate_child_tree_async, terminate_pid, terminate_tree,
    ProcessHandle, TreeKill,
};
