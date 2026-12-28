//! bzip2 (`libbz2`) sysroot fetcher.
//!
//! Consumes the soldr-toolchain `recipes/bzip2-<platform>/` catalogue rows:
//!
//! ```text
//! lib/libbz2.{a,lib}
//! lib/pkgconfig/bzip2.pc
//! include/bzlib.h
//! ```
//!
//! When `bzip2-sys` is in the transitive dependencies, blessed builds export
//! `PKG_CONFIG_PATH` pointing at `lib/pkgconfig/` so `bzip2-sys` links the
//! precompiled `libbz2` instead of compiling in-tree sources.

use std::path::PathBuf;

use super::syslib_common::{ensure_bundle, CatalogueBundle, CatalogueSlug, SyslibKind};
use crate::core::{SoldrError, SoldrPaths};

pub const MANAGED_BZIP2_VERSION: &str = "1.0.8";

pub const BZIP2_TARGETS: &[(&str, &str)] = CatalogueSlug::ALL_TARGET_SLUGS;

pub fn catalogue_slug_for(triple: &str) -> Option<&'static str> {
    SyslibKind::Bzip2
        .slug_for_triple(triple)
        .map(CatalogueSlug::as_str)
}

pub fn asset_url_for(version: &str, slug: &str) -> String {
    super::syslib_common::asset_url_for(SyslibKind::Bzip2.as_str(), version, slug)
}

pub async fn ensure_bzip2_sysroot(
    paths: &SoldrPaths,
    target_triple: &str,
) -> Result<PathBuf, SoldrError> {
    let slug = SyslibKind::Bzip2
        .slug_for_triple(target_triple)
        .ok_or_else(|| SyslibKind::Bzip2.unsupported_platform_error("target", target_triple))?;
    ensure_bundle(
        paths,
        CatalogueBundle::new(SyslibKind::Bzip2, MANAGED_BZIP2_VERSION, slug),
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
            catalogue_slug_for("aarch64-apple-darwin"),
            Some("darwin-arm64")
        );
        assert_eq!(catalogue_slug_for("wasm32-unknown-unknown"), None);
    }

    #[test]
    fn asset_url_layout_matches_catalogue() {
        let u = asset_url_for(MANAGED_BZIP2_VERSION, "linux-x64-gnu");
        assert!(u.contains("/bzip2/1.0.8/linux-x64-gnu/"));
        assert!(u.ends_with("/bundle.tar.zst"));
    }

    #[test]
    fn ensure_bzip2_sysroot_rejects_unknown_target() {
        let tmp = kernal_api::fs::TemporaryDirectory::new().expect("tmpdir");
        let paths = SoldrPaths::with_root(tmp.path().to_path_buf());
        let result = kernal_api::rt::tokio::runtime::Runtime::new()
            .unwrap()
            .block_on(ensure_bzip2_sysroot(&paths, "wasm32-unknown-unknown"));
        let err = result.expect_err("unsupported target must error");
        assert!(matches!(err, SoldrError::UnsupportedPlatform(_)));
    }
}
