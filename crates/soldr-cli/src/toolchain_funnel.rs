//! The one place soldr takes the rustup home lock before mutating a home
//! (soldr#4835, plan soldr#4833).
//!
//! rustup does not guard a home against concurrent mutation; parallel
//! `soldr prepare --target X` processes raced in its `downloads/` and left
//! toolchains half-installed (soldr#4829). Every install, uninstall, target or
//! component change goes through one of these wrappers. Callers probe
//! readiness lock-free first and re-probe inside, so only the first of N
//! processes does the work.

use crate::core::rustup_home_lock::{with_rustup_home_lock, RustupHomeGuard};
use crate::core::SoldrError;
use std::path::Path;

/// Run `operation` holding the lock on `home`.
pub(crate) fn with_home_lock_at<T>(
    home: &Path,
    what: &str,
    operation: impl FnOnce(&RustupHomeGuard) -> Result<T, SoldrError>,
) -> Result<T, SoldrError> {
    with_rustup_home_lock(home, what, operation)
}

/// Run `operation` holding the lock on the home a rustup child launched
/// through `apply_implicit_toolchain_homes` runs under (soldr#3051: the same
/// home the install writes to).
pub(crate) fn with_home_lock<T>(
    what: &str,
    operation: impl FnOnce(&RustupHomeGuard) -> Result<T, SoldrError>,
) -> Result<T, SoldrError> {
    let home = crate::toolchain::effective_rustup_home().ok_or_else(|| {
        SoldrError::Other(format!(
            "cannot {what}: no rustup home could be resolved to lock (set RUSTUP_HOME or HOME). \
             soldr never mutates a rustup home without its lock."
        ))
    })?;
    with_home_lock_at(&home, what, operation)
}
