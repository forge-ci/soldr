//! Windows host facts: directory discovery.

use std::path::PathBuf;

/// The current user's home directory (`USERPROFILE`).
pub fn home() -> Option<PathBuf> {
    crate::bootstrap_env::EnvKey::Userprofile
        .get_os()
        .map(PathBuf::from)
}
