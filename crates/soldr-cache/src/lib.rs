//! soldr-cache — the `RUSTC_WRAPPER` cache library.
//!
//! Owns `cache_lib`: input hashing, `~/.soldr/cache/` layout, the
//! `soldr save` / `soldr load` archive transport, and the auto-GC
//! orchestrator. The module tree stays nested as `pub mod cache_lib;`
//! so `crate::cache_lib::…` paths and the `soldr_cli::cache_lib::…`
//! facade re-export resolve identically; the `core` and `defender`
//! re-exports below satisfy `crate::core::…` / `crate::defender::…`.

/// Neutral host-platform facade (#2493): the single selection site lives
/// in `soldr-platform`; this crate calls only `crate::platform::…`.
pub(crate) use soldr_platform as platform;

pub use soldr_core::{core, defender};

pub mod cache_lib;
pub use cache_lib::sqlite_open;
pub mod toolchain_store;
