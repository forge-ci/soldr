//! macOS Spotlight exclusion marker (`.metadata_never_index`, soldr#4780).
//!
//! Dropping a 0-byte `.metadata_never_index` file in Soldr's cache and build
//! directories prevents macOS `mds` / `mds_stores` from indexing ephemeral
//! `.rlib` / `.rmeta` / object files on developer and CI Macs.

use std::path::Path;

/// Name of the standard macOS Spotlight opt-out marker file.
pub const SPOTLIGHT_EXCLUDE_MARKER: &str = ".metadata_never_index";

/// Best-effort creation of `.metadata_never_index` inside `dir` on macOS.
/// No-op on non-macOS hosts.
pub fn ensure_excluded(dir: &Path) {
    let is_macos = soldr_platform::host::facts::os() == soldr_platform::host::facts::HostOs::MacOs;
    ensure_excluded_for_os(dir, is_macos);
}

/// Deterministic helper testable on every host OS.
pub fn ensure_excluded_for_os(dir: &Path, is_macos: bool) {
    if !is_macos {
        return;
    }
    let marker = dir.join(SPOTLIGHT_EXCLUDE_MARKER);
    if marker.exists() {
        return;
    }
    let _ = std::fs::OpenOptions::new()
        .create_new(true)
        .write(true)
        .open(marker);
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn spotlight_marker_is_created_on_macos_only_and_is_idempotent() {
        let dir = kernal_api::fs::TemporaryDirectory::new().expect("tempdir");
        ensure_excluded_for_os(dir.path(), false);
        assert!(!dir.path().join(SPOTLIGHT_EXCLUDE_MARKER).exists());

        ensure_excluded_for_os(dir.path(), true);
        let marker = dir.path().join(SPOTLIGHT_EXCLUDE_MARKER);
        assert!(marker.is_file());
        assert_eq!(std::fs::metadata(&marker).unwrap().len(), 0);

        // Second call is a clean idempotent no-op.
        ensure_excluded_for_os(dir.path(), true);
        assert!(marker.is_file());
    }
}
