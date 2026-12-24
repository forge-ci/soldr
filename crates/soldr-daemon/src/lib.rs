//! soldr-daemon — the daemon runtime crate.
//!
//! Owns `daemon` (lifecycle, IPC server, wire codec, running-process v2
//! broker adoption, displacement) and `zccache_embedded` (the in-process
//! zccache service hosted by the daemon). Root re-exports expose
//! `crate::core`, `crate::self_relocate`, and `crate::cache_lib` to internal
//! modules and to `soldr-cli` consumers.

// running-process 4.10.21 nests the SESSION endpoint's connection future one
// level deeper; proving it `Send` for `kernal_api::rt::tokio::spawn` then exceeds the default
// limit of 128 (E0275 at daemon/session_endpoint.rs).
#![recursion_limit = "256"]

/// Neutral host-platform facade (#2493): the single selection site lives
/// in `soldr-platform`; this crate calls only `crate::platform::…`.
pub(crate) use soldr_platform as platform;

pub use soldr_cache::cache_lib;
pub use soldr_core::{core, self_relocate};

mod adaptive_admission;
pub mod admission_progress;
pub(crate) mod amalgamation;
pub(crate) mod ci_test_report;
/// soldr#2023 — the daemon's single resolution of the compile limit.
pub(crate) mod compile_limit;
pub mod compiler_command;
mod compiler_exit;
pub mod daemon;
pub mod frontend_budget;
pub(crate) mod history_admission;
pub(crate) mod host_slot_pool;
pub(crate) mod line_appender;
pub(crate) mod memory_estimate;
pub(crate) mod oom_evidence;
pub(crate) mod resident_compile_admission;
#[cfg(test)]
mod test_support;
pub mod zccache_embedded;
pub mod zccache_embedded_snapshot;
pub(crate) mod zccache_staging;
