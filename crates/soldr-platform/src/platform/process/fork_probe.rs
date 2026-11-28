//! Copy-on-write probe for "did that spawn fork this process?" (soldr#4312).
//!
//! `fork()` write-protects every private page of the parent, so the parent's
//! next write to each page takes a minor fault; a `posix_spawn`
//! (`CLONE_VM | CLONE_VFORK`) spawn does not. Counting those faults over a
//! ballast of small pages answers the question deterministically, without a
//! wall-clock threshold. Hosts without the mechanism return `None` from
//! [`ForkProbe::new`].

pub use crate::platform_imp::process::fork_probe::{open_fd_count, ForkProbe};
