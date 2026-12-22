//! Environment composition for detached daemon spawns.
//!
//! All spawn paths start from `running-process`'s scrubbed user-baseline
//! environment and overlay `SOLDR_*` plus the explicit `ZCCACHE_*` allowlist
//! shared with `soldr-core` (so `SOLDR_CACHE_DIR` and daemon-side cache knobs
//! survive the scrub; soldr#1657).

/// A validated Forge mount carried in the namespace understood by older brokers.
pub(crate) const SOLDR_FORGE_NODE_CACHE_DIR_ENV: &str = "SOLDR_FORGE_NODE_CACHE_DIR";
/// `ZCCACHE_*` variables forwarded into the detached daemon.
///
/// Only variables read *inside* the daemon cross (`ZCCACHE_DISABLE` is
/// deliberately dropped; asserted by `spawn_env_tests.rs`):
/// - `ZCCACHE_INNER_TRACE`: opt-in trace produced by the embedded backend.
/// - `ZCCACHE_MAX_PARALLEL_COMPILES` (soldr#1931): read by `core::jobs` in the
///   daemon under its original name so it never outranks `[jobs].max_parallel_compiles`.
/// - `ZCCACHE_STAGING_DIR` (soldr#2188): short private staging root on Windows.
/// - `ZCCACHE_CACHE_SIZE_BYTES` / `ZCCACHE_CACHE_SIZE_PERCENT` (soldr#3503):
///   embedded disk-budget overrides read by the maintenance loop.
/// - `ZCCACHE_LOCK_WATCHDOG`: daemon-side lock-watchdog setting.
/// - `ZCCACHE_SHARED_DIR` (soldr#4707): enables `SharedTier::from_env()`.
/// - `ZCCACHE_STAGED_REFLINK_DIR` (soldr#4984): shared reflink staging dir.
#[cfg(test)]
pub(crate) const FORWARDED_ZCCACHE_ENV: &[&str] = &[
    "ZCCACHE_INNER_TRACE",
    crate::core::jobs::ZCCACHE_MAX_PARALLEL_COMPILES_ENV_VAR,
    zccache::core::config::STAGING_DIR_ENV,
    crate::zccache_embedded::CACHE_SIZE_BYTES_ENV,
    crate::zccache_embedded::CACHE_SIZE_PERCENT_ENV,
    zccache::core::config::LOCK_WATCHDOG_ENV,
    zccache::artifact::SHARED_DIR_ENV,
    soldr_core::core::EnvKey::ZccacheStagedReflinkDir.name(),
];

pub(crate) fn forwarded_soldr_env() -> Vec<(std::ffi::OsString, std::ffi::OsString)> {
    route_env(
        soldr_core::core::snapshot_vars_os(),
        crate::cache_lib::forge_node_zccache_dir(),
    )
}

fn route_env(
    vars: impl IntoIterator<Item = (std::ffi::OsString, std::ffi::OsString)>,
    node_cache: Option<std::path::PathBuf>,
) -> Vec<(std::ffi::OsString, std::ffi::OsString)> {
    let mut env = filter_forwarded_env(vars);
    if let Some(path) = node_cache {
        env.push((SOLDR_FORGE_NODE_CACHE_DIR_ENV.into(), path.into_os_string()));
    }
    env
}

/// Pure filter behind [`forwarded_soldr_env`], split out so tests can
/// exercise it without mutating the process environment (parallel test
/// cases in this binary read the real env).
pub(crate) fn filter_forwarded_env(
    vars: impl IntoIterator<Item = (std::ffi::OsString, std::ffi::OsString)>,
) -> Vec<(std::ffi::OsString, std::ffi::OsString)> {
    vars.into_iter()
        .filter(|(name, _)| {
            forwarded_env_name(name)
                && !name.eq_ignore_ascii_case(std::ffi::OsStr::new(SOLDR_FORGE_NODE_CACHE_DIR_ENV))
        })
        .collect()
}

pub(crate) fn forwarded_env_name(name: &std::ffi::OsStr) -> bool {
    // Env names compare case-insensitively on Windows; accept any casing on
    // every platform so persisted broker registrations validate identically.
    crate::core::env::DaemonEnvKey::route(name).is_some()
}

#[cfg(test)]
#[path = "spawn_env_tests.rs"]
mod tests;
