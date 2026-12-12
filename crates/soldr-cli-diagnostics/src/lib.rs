//! Build logs, cache health and CLI process diagnostics.

use soldr_cache::cache_lib;
use soldr_core::build_log_meta;
use soldr_core::core;
use soldr_daemon::daemon;
use soldr_platform as platform;

pub mod build_log;
pub mod cache_bypass;
pub mod cache_health;
pub mod compile_diagnostics;
pub mod daemon_exit_attribution;
pub mod exit_guard;
pub mod host_pressure;
