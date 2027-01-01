//! Open-file limit for long-lived shared services.
//!
//! The broker and daemon inherit `RLIMIT_NOFILE` from whichever `soldr` call
//! auto-started them. A daemon holds one descriptor per waiting compile, so a
//! low inherited soft limit ends in `EMFILE` under load.

pub use crate::platform_imp::process::open_files::{
    open_file_limits, process_open_file_soft_limit, raise_open_file_limit,
    set_open_file_soft_limit,
};
