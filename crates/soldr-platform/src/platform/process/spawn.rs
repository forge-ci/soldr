//! Detached/background spawn, daemon stdio plumbing, and exec-replacement
//! versus spawn-and-wait.

pub use crate::platform_imp::process::spawn::{
    daemon_command, daemon_stdio, spawn_detached, spawn_holding_fork_window,
};

/// Drain deferred writes before replacing this process image.
pub fn exec_or_status(
    command: &mut std::process::Command,
) -> std::io::Result<std::process::ExitStatus> {
    crate::durability::flush_process_blocking()?;
    crate::platform_imp::process::spawn::exec_or_status(command)
}
