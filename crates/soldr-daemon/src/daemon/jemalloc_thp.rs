//! RAM-gated Linux jemalloc THP `MALLOC_CONF` injection for `rustc` children
//! (soldr#4780).
//!
//! Upstream Linux `rustc` statically links jemalloc (`tikv-jemalloc-sys`). On
//! Linux hosts with >= 32 GiB effective available memory and kernel THP enabled
//! (`always` or `madvise`), setting both `MALLOC_CONF` and `_RJEM_MALLOC_CONF`
//! to `thp:always,metadata_thp:always` cuts page faults by 60-90% and speeds up
//! compilation by ~5%. On low-RAM hosts/cgroups (< 32 GiB), when THP is
//! `[never]`, when `SOLDR_DISABLE_JEMALLOC_THP=1` is set, or when the caller
//! already supplied either variable, we leave the compile environment untouched.

use std::path::Path;

/// Jemalloc THP configuration injected for eligible Linux `rustc` children.
pub const JEMALLOC_THP_MALLOC_CONF: &str = "thp:always,metadata_thp:always";

/// Minimum effective available memory (32 GiB) required before enabling THP.
pub const MIN_THP_AVAILABLE_BYTES: u64 = 32 * 1024 * 1024 * 1024;

const MALLOC_CONF_VAR: &str = "MALLOC_CONF";
const RJEM_MALLOC_CONF_VAR: &str = "_RJEM_MALLOC_CONF";

/// Inject jemalloc THP settings into `env` for eligible Linux Rust compiler
/// invocations.
pub(crate) fn maybe_inject_jemalloc_thp(rustc_argv: &[String], env: &mut Vec<(String, String)>) {
    let is_linux = soldr_platform::host::facts::os() == soldr_platform::host::facts::HostOs::Linux;
    if !is_linux {
        return;
    }
    let disabled_by_env = env_has_truthy_disable(env)
        || soldr_core::core::EnvKey::SoldrDisableJemallocThp
            .var()
            .is_ok_and(|v| soldr_core::core::flag_value(&v));
    let thp_enabled = soldr_platform::host::resources::linux_thp_enabled();
    let avail_bytes = soldr_platform::host::resources::effective_available_memory_bytes();
    maybe_inject_jemalloc_thp_with(
        is_linux,
        thp_enabled,
        avail_bytes,
        disabled_by_env,
        rustc_argv,
        env,
    );
}

fn env_has_truthy_disable(env: &[(String, String)]) -> bool {
    let key = soldr_core::core::EnvKey::SoldrDisableJemallocThp.name();
    env.iter()
        .rev()
        .find(|(k, _)| k == key)
        .is_some_and(|(_, v)| soldr_core::core::flag_value(v))
}

fn is_rustc_driver(rustc_argv: &[String]) -> bool {
    let Some(program) = rustc_argv.first() else {
        return false;
    };
    let stem = Path::new(program)
        .file_stem()
        .and_then(|s| s.to_str())
        .unwrap_or(program);
    matches!(stem, "rustc" | "clippy-driver" | "dylint-driver")
        || stem.starts_with("dylint-driver-")
}

/// Deterministic decision + injection helper testable on every platform.
pub(crate) fn maybe_inject_jemalloc_thp_with(
    is_linux: bool,
    thp_enabled: Option<bool>,
    effective_available_bytes: Option<u64>,
    disabled_by_env: bool,
    rustc_argv: &[String],
    env: &mut Vec<(String, String)>,
) -> bool {
    if !is_linux || disabled_by_env || thp_enabled != Some(true) {
        return false;
    }
    if effective_available_bytes.unwrap_or(0) < MIN_THP_AVAILABLE_BYTES {
        return false;
    }
    if !is_rustc_driver(rustc_argv) {
        return false;
    }
    if env
        .iter()
        .any(|(k, _)| k == MALLOC_CONF_VAR || k == RJEM_MALLOC_CONF_VAR)
    {
        return false;
    }
    env.push((
        MALLOC_CONF_VAR.to_string(),
        JEMALLOC_THP_MALLOC_CONF.to_string(),
    ));
    env.push((
        RJEM_MALLOC_CONF_VAR.to_string(),
        JEMALLOC_THP_MALLOC_CONF.to_string(),
    ));
    true
}

#[cfg(test)]
mod tests {
    use super::*;

    fn rustc_argv() -> Vec<String> {
        vec![
            "/usr/bin/rustc".into(),
            "--crate-name".into(),
            "demo".into(),
        ]
    }

    #[test]
    fn injects_both_malloc_conf_vars_on_linux_with_thp_and_32_gib() {
        let mut env = Vec::new();
        let injected = maybe_inject_jemalloc_thp_with(
            true,
            Some(true),
            Some(MIN_THP_AVAILABLE_BYTES),
            false,
            &rustc_argv(),
            &mut env,
        );
        assert!(injected);
        assert!(env.contains(&(MALLOC_CONF_VAR.into(), JEMALLOC_THP_MALLOC_CONF.into())));
        assert!(env.contains(&(RJEM_MALLOC_CONF_VAR.into(), JEMALLOC_THP_MALLOC_CONF.into())));
    }

    #[test]
    fn omits_injection_when_ram_below_32_gib_or_cgroup_constrained() {
        let mut env = Vec::new();
        assert!(!maybe_inject_jemalloc_thp_with(
            true,
            Some(true),
            Some(MIN_THP_AVAILABLE_BYTES - 1),
            false,
            &rustc_argv(),
            &mut env,
        ));
        assert!(env.is_empty());
    }

    #[test]
    fn omits_injection_when_thp_never_or_disabled_or_non_linux() {
        let mut env = Vec::new();
        assert!(!maybe_inject_jemalloc_thp_with(
            true,
            Some(false),
            Some(64 * 1024 * 1024 * 1024),
            false,
            &rustc_argv(),
            &mut env,
        ));
        assert!(!maybe_inject_jemalloc_thp_with(
            true,
            Some(true),
            Some(64 * 1024 * 1024 * 1024),
            true,
            &rustc_argv(),
            &mut env,
        ));
        assert!(!maybe_inject_jemalloc_thp_with(
            false,
            Some(true),
            Some(64 * 1024 * 1024 * 1024),
            false,
            &rustc_argv(),
            &mut env,
        ));
        assert!(env.is_empty());
    }

    #[test]
    fn omits_injection_for_c_compilers_and_preserves_caller_malloc_conf() {
        let mut c_env = Vec::new();
        assert!(!maybe_inject_jemalloc_thp_with(
            true,
            Some(true),
            Some(64 * 1024 * 1024 * 1024),
            false,
            &["clang".into(), "-c".into(), "foo.c".into()],
            &mut c_env,
        ));
        assert!(c_env.is_empty());

        let mut caller_env = vec![(MALLOC_CONF_VAR.into(), "prof:true".into())];
        assert!(!maybe_inject_jemalloc_thp_with(
            true,
            Some(true),
            Some(64 * 1024 * 1024 * 1024),
            false,
            &rustc_argv(),
            &mut caller_env,
        ));
        assert_eq!(caller_env.len(), 1);
    }
}
