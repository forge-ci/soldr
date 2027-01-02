//! Open-file limit for long-lived shared services.
//!
//! The broker and daemon inherit `RLIMIT_NOFILE` from whichever `soldr` call
//! auto-started them. A daemon holds one descriptor per waiting compile, so a
//! low inherited soft limit ends in `EMFILE` under load.

pub use crate::platform_imp::process::open_files::{
    hung_up_sockets, open_file_limits, open_handle_count, process_open_file_soft_limit,
    raise_open_file_limit, set_open_file_soft_limit,
};

/// One socket held open after its peer closed. The inode tells a reused
/// descriptor number apart from the same socket seen again.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct HungUpSocket {
    /// The descriptor number, which the process may reuse once it is closed.
    pub descriptor: i32,
    /// The socket itself, so a reused number is not mistaken for the same one.
    pub inode: u64,
}

/// Lift a low limit inherited from whoever auto-started this shared process.
/// Returns the startup diagnostic line, or `None` on a host with no such limit.
pub fn raise_at_startup(who: &str) -> Option<String> {
    match raise_open_file_limit() {
        Ok((inherited, now)) => Some(format!(
            "{who}: open-file limit {now} (inherited {inherited})"
        )),
        Err(error) if error.kind() == std::io::ErrorKind::Unsupported => None,
        Err(error) => Some(format!(
            "{who}: could not raise the open-file limit: {error}"
        )),
    }
}
