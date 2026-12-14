//! macOS host facts: directory discovery.

use std::path::PathBuf;

/// The current user's home directory (`HOME`).
pub fn home() -> Option<PathBuf> {
    crate::bootstrap_env::EnvKey::Home
        .get_os()
        .map(PathBuf::from)
}
