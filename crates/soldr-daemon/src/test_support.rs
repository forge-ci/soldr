//! Test-only helpers that must not enable zccache's standalone CLI features.
//!
//! soldr#2899: `zccache/test-support` is declared as `test-support = []` but
//! its module body initializes a tracing subscriber, so it only compiles
//! when some *other* feature has already pulled `dep:tracing-subscriber` in —
//! which, before this change, was `cli`. Dropping `cli` therefore also has to
//! drop the dev-dependency. The two helpers soldr actually used from it are
//! four lines each, so they live here instead of keeping the whole CLI
//! feature alive to satisfy a transitive dependency the feature never
//! declared.

use std::path::PathBuf;

/// Locate an executable by name on `PATH`.
pub(crate) fn find_on_path(name: &str) -> Option<PathBuf> {
    let path_var = std::env::var_os("PATH")?;
    for dir in std::env::split_paths(&path_var) {
        let candidate = dir.join(name);
        if candidate.is_file() {
            return Some(candidate);
        }
        // `EXE_SUFFIX` is ".exe" on Windows and empty elsewhere, so this
        // stays inside the soldr#2493 platform-cfg boundary without a cfg.
        let suffix = std::env::consts::EXE_SUFFIX;
        if !suffix.is_empty() && std::path::Path::new(name).extension().is_none() {
            let with_suffix = dir.join(format!("{name}{suffix}"));
            if with_suffix.is_file() {
                return Some(with_suffix);
            }
        }
    }
    None
}

/// Return Cargo's configured compiler, falling back to a `PATH` lookup for
/// tests driven directly rather than through Cargo.
pub(crate) fn rustc_from_env_or_path() -> PathBuf {
    std::env::var_os("RUSTC")
        .map(PathBuf::from)
        .or_else(|| find_on_path("rustc"))
        .unwrap_or_else(|| PathBuf::from("rustc"))
}

/// RAII guard that sets or removes an environment variable for the duration
/// of a test and restores the previous value on drop.
///
/// Hold [`crate::TEST_PROCESS_ENV_LOCK`] for the guard's whole lifetime —
/// this type makes restoration panic-safe, not the mutation atomic.
pub(crate) struct EnvVarGuard {
    key: &'static str,
    previous: Option<std::ffi::OsString>,
}

impl EnvVarGuard {
    pub(crate) fn set(key: &'static str, value: impl AsRef<std::ffi::OsStr>) -> Self {
        let previous = std::env::var_os(key);
        std::env::set_var(key, value);
        Self { key, previous }
    }

    pub(crate) fn remove(key: &'static str) -> Self {
        let previous = std::env::var_os(key);
        std::env::remove_var(key);
        Self { key, previous }
    }
}

impl Drop for EnvVarGuard {
    fn drop(&mut self) {
        match &self.previous {
            Some(value) => std::env::set_var(self.key, value),
            None => std::env::remove_var(self.key),
        }
    }
}
