//! zstd (`libzstd`) sysroot fetcher.
//!
//! Consumes the soldr-toolchain `recipes/zstd-<platform>/` catalogue rows:
//!
//! ```text
//! lib/libzstd.{a,lib}
//! lib/pkgconfig/libzstd.pc
//! include/{zstd.h, zdict.h, zstd_errors.h}
//! ```
//!
//! When `zstd-sys` is in the transitive dependencies, blessed builds export
//! `ZSTD_SYS_USE_PKG_CONFIG=1` and `PKG_CONFIG_PATH=<sysroot>/lib/pkgconfig`
//! so `zstd-sys` links the precompiled archive instead of compiling C sources.
//! If no catalogue row exists for the target, callers fall back to the crate's
//! vendored build.

use std::path::PathBuf;

use super::syslib_common::{ensure_bundle, CatalogueBundle, CatalogueSlug, SyslibKind};
use crate::core::{SoldrError, SoldrPaths};

/// Pinned libzstd version the soldr-toolchain `zstd-*` recipes ship.
/// Bump alongside the recipe dispatch + the Cargo.lock entry for
/// `zstd-sys`.
pub const MANAGED_ZSTD_VERSION: &str = "1.5.7";

/// Catalogue layout: Rust target triple → recipe slug.
pub const ZSTD_TARGETS: &[(&str, &str)] = CatalogueSlug::ALL_TARGET_SLUGS;

pub fn catalogue_slug_for(triple: &str) -> Option<&'static str> {
    SyslibKind::Zstd
        .slug_for_triple(triple)
        .map(CatalogueSlug::as_str)
}

/// Construct the expected `assets`-branch URL. Thin wrapper over
/// [`super::syslib_common::asset_url_for`] kept for the existing
/// per-module test contract.
pub fn asset_url_for(version: &str, slug: &str) -> String {
    super::syslib_common::asset_url_for(SyslibKind::Zstd.as_str(), version, slug)
}

pub async fn ensure_zstd_sysroot(
    paths: &SoldrPaths,
    target_triple: &str,
) -> Result<PathBuf, SoldrError> {
    let slug = SyslibKind::Zstd
        .slug_for_triple(target_triple)
        .ok_or_else(|| SyslibKind::Zstd.unsupported_platform_error("target", target_triple))?;
    ensure_bundle(
        paths,
        CatalogueBundle::new(SyslibKind::Zstd, MANAGED_ZSTD_VERSION, slug),
    )
    .await
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn slug_for_supported_triples() {
        assert_eq!(
            catalogue_slug_for("x86_64-pc-windows-msvc"),
            Some("windows-x64")
        );
        assert_eq!(
            catalogue_slug_for("x86_64-pc-windows-gnu"),
            Some("windows-x64-gnu")
        );
        assert_eq!(
            catalogue_slug_for("aarch64-pc-windows-msvc"),
            Some("windows-arm64")
        );
        assert_eq!(
            catalogue_slug_for("x86_64-apple-darwin"),
            Some("darwin-x64")
        );
        assert_eq!(
            catalogue_slug_for("aarch64-apple-darwin"),
            Some("darwin-arm64")
        );
        assert_eq!(
            catalogue_slug_for("x86_64-unknown-linux-gnu"),
            Some("linux-x64-gnu")
        );
        assert_eq!(
            catalogue_slug_for("aarch64-unknown-linux-gnu"),
            Some("linux-arm64-gnu")
        );
        assert_eq!(
            catalogue_slug_for("x86_64-unknown-linux-musl"),
            Some("linux-x64-musl")
        );
        assert_eq!(
            catalogue_slug_for("aarch64-unknown-linux-musl"),
            Some("linux-arm64-musl")
        );
        assert_eq!(catalogue_slug_for("wasm32-unknown-unknown"), None);
    }

    #[test]
    fn asset_url_layout_matches_catalogue() {
        let u = asset_url_for(MANAGED_ZSTD_VERSION, "linux-x64-musl");
        assert!(u.contains("/zstd/1.5.7/linux-x64-musl/"));
        assert!(u.ends_with("/bundle.tar.zst"));
    }
}
