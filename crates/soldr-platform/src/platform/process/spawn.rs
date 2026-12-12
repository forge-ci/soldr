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

/// Detach a long-lived background process (`soldr-broker` or `soldr-daemon`)
/// from an ephemeral caller workspace directory (soldr#4763).
///
/// A broker or daemon spawned from a CI job's `_work/` checkout or a
/// `cargo-chef` temp directory outlives that directory. Retaining the caller's
/// working directory both blocks directory removal on Windows and leaves
/// `std::env::current_dir()` returning `ENOENT` on Unix after deletion (which
/// panics upstream crates such as `lsm-tree`'s `Config::default()`).
///
/// Preference order: `preferred` (created best-effort), `std::env::temp_dir()`,
/// and `/` on Unix. Best-effort; never panics.
pub fn release_process_cwd(preferred: Option<&std::path::Path>) {
    for candidate in durable_cwd_candidates(preferred) {
        let _ = std::fs::create_dir_all(&candidate);
        if std::env::set_current_dir(&candidate).is_ok() {
            return;
        }
    }
}

/// Ordered durable working-directory candidates for [`release_process_cwd`].
pub fn durable_cwd_candidates(preferred: Option<&std::path::Path>) -> Vec<std::path::PathBuf> {
    let mut out = Vec::with_capacity(3);
    if let Some(dir) = preferred {
        out.push(dir.to_path_buf());
    }
    out.push(std::env::temp_dir());
    if !matches!(
        crate::host::facts::os(),
        crate::host::facts::HostOs::Windows
    ) {
        out.push(std::path::PathBuf::from("/"));
    }
    out
}
