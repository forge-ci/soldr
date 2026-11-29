//! Small spawn helper for bounded runs (soldr#4309).
//!
//! On Linux a large daemon starts one small helper process and sends bounded
//! runs to it, so the daemon never forks itself per child. On other hosts
//! both calls do nothing and bounded runs keep spawning in-process.

pub use crate::platform_imp::process::spawn_helper::{enable_current_exe, run_if_requested};
