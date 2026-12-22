//! SQLite (`libsqlite3`) sysroot fetcher.
//!
//! Consumes the soldr-toolchain `recipes/sqlite-<platform>/` catalogue rows:
//!
//! ```text
//! lib/libsqlite3.{a,lib}
//! lib/pkgconfig/sqlite3.pc
//! include/{sqlite3.h, sqlite3ext.h}
//! ```
//!
//! When `libsqlite3-sys` is in the transitive dependencies, blessed builds
//! export `LIBSQLITE3_SYS_USE_PKG_CONFIG=1` and
//! `PKG_CONFIG_PATH=<sysroot>/lib/pkgconfig` so `libsqlite3-sys` links the
//! precompiled archive instead of compiling the SQLite amalgamation.

use std::path::PathBuf;

use crate::core::{SoldrError, SoldrPaths};

/// Pinned SQLite version the soldr-toolchain `sqlite-*` recipes ship.
/// Bump alongside the recipe dispatch + the Cargo.lock entry for
/// `libsqlite3-sys`.
pub const MANAGED_SQLITE_VERSION: &str = "3.46.0";

/// Catalogue layout: Rust target triple → recipe slug.
pub const SQLITE_TARGETS: &[(&str, &str)] = &[
    ("x86_64-pc-windows-msvc", "windows-x64"),
    ("x86_64-pc-windows-gnu", "windows-x64-gnu"),
    ("aarch64-pc-windows-msvc", "windows-arm64"),
    ("x86_64-apple-darwin", "darwin-x64"),
    ("aarch64-apple-darwin", "darwin-arm64"),
    ("x86_64-unknown-linux-gnu", "linux-x64-gnu"),
    ("aarch64-unknown-linux-gnu", "linux-arm64-gnu"),
    ("x86_64-unknown-linux-musl", "linux-x64-musl"),
    ("aarch64-unknown-linux-musl", "linux-arm64-musl"),
];

pub fn catalogue_slug_for(triple: &str) -> Option<&'static str> {
    SQLITE_TARGETS
        .iter()
        .find(|(rust, _)| *rust == triple)
        .map(|(_, slug)| *slug)
}

pub fn asset_url_for(version: &str, slug: &str) -> String {
    super::syslib_common::asset_url_for("sqlite", version, slug)
}

pub async fn ensure_sqlite_sysroot(
    paths: &SoldrPaths,
    target_triple: &str,
) -> Result<PathBuf, SoldrError> {
    let slug = catalogue_slug_for(target_triple).ok_or_else(|| {
        SoldrError::UnsupportedPlatform(format!(
            "no sqlite sysroot recipe for target {target_triple}; \
             supported: {:?}",
            SQLITE_TARGETS.iter().map(|(t, _)| *t).collect::<Vec<_>>()
        ))
    })?;
    super::syslib_common::ensure_syslib_bundle(paths, "sqlite", MANAGED_SQLITE_VERSION, slug).await
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn slug_for_supported_triples() {
        assert_eq!(
            catalogue_slug_for("x86_64-unknown-linux-musl"),
            Some("linux-x64-musl")
        );
        assert_eq!(
            catalogue_slug_for("x86_64-pc-windows-gnu"),
            Some("windows-x64-gnu")
        );
        assert_eq!(
            catalogue_slug_for("aarch64-apple-darwin"),
            Some("darwin-arm64")
        );
        assert_eq!(catalogue_slug_for("wasm32-unknown-unknown"), None);
    }

    #[test]
    fn asset_url_layout_matches_catalogue() {
        let u = asset_url_for(MANAGED_SQLITE_VERSION, "linux-arm64-musl");
        assert!(u.contains("/sqlite/3.46.0/linux-arm64-musl/"));
        assert!(u.ends_with("/bundle.tar.zst"));
    }
}
