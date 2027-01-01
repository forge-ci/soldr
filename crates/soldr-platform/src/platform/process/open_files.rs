//! Open-file limit for long-lived shared services.
//!
//! The broker and daemon inherit `RLIMIT_NOFILE` from whichever `soldr` call
//! auto-started them. A daemon holds one descriptor per waiting compile, so a
//! low inherited soft limit ends in `EMFILE` under load.

pub use crate::platform_imp::process::open_files::{
    open_file_limits, process_open_file_soft_limit, raise_open_file_limit,
    set_open_file_soft_limit,
};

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
