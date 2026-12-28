//! `zlib-ng` sysroot fetcher.
//!
//! Consumes the soldr-toolchain `recipes/zlib-ng-<platform>/` catalogue rows:
//!
//! ```text
//! lib/libz-ng.{a,lib}
//! lib/pkgconfig/zlib-ng.pc
//! include/zlib-ng.h
//! ```
//!
//! When `libz-ng-sys` is in the transitive dependencies, blessed builds export
//! `PKG_CONFIG_PATH` pointing at `lib/pkgconfig/` so `libz-ng-sys` links the
//! precompiled `libz-ng` instead of running its CMake build.

use std::path::PathBuf;

use super::syslib_common::{ensure_bundle, CatalogueBundle, CatalogueSlug, SyslibKind};
use crate::core::{SoldrError, SoldrPaths};

pub const MANAGED_ZLIB_NG_VERSION: &str = "2.2.5";

pub const ZLIB_NG_TARGETS: &[(&str, &str)] = CatalogueSlug::ALL_TARGET_SLUGS;

pub fn catalogue_slug_for(triple: &str) -> Option<&'static str> {
    SyslibKind::ZlibNg
        .slug_for_triple(triple)
        .map(CatalogueSlug::as_str)
}

pub fn asset_url_for(version: &str, slug: &str) -> String {
    super::syslib_common::asset_url_for(SyslibKind::ZlibNg.as_str(), version, slug)
}

pub async fn ensure_zlib_ng_sysroot(
    paths: &SoldrPaths,
    target_triple: &str,
) -> Result<PathBuf, SoldrError> {
    let slug = SyslibKind::ZlibNg
        .slug_for_triple(target_triple)
        .ok_or_else(|| SyslibKind::ZlibNg.unsupported_platform_error("target", target_triple))?;
    ensure_bundle(
        paths,
        CatalogueBundle::new(SyslibKind::ZlibNg, MANAGED_ZLIB_NG_VERSION, slug),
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
            catalogue_slug_for("aarch64-unknown-linux-musl"),
            Some("linux-arm64-musl")
        );
        assert_eq!(catalogue_slug_for("wasm32-unknown-unknown"), None);
    }

    #[test]
    fn asset_url_layout_matches_catalogue() {
        let u = asset_url_for(MANAGED_ZLIB_NG_VERSION, "linux-x64-gnu");
        assert!(u.contains("/zlib-ng/2.2.5/linux-x64-gnu/"));
        assert!(u.ends_with("/bundle.tar.zst"));
    }

    #[test]
    fn ensure_zlib_ng_sysroot_rejects_unknown_target() {
        let tmp = kernal_api::fs::TemporaryDirectory::new().expect("tmpdir");
        let paths = SoldrPaths::with_root(tmp.path().to_path_buf());
        let result = kernal_api::rt::tokio::runtime::Runtime::new()
            .unwrap()
            .block_on(ensure_zlib_ng_sysroot(&paths, "wasm32-unknown-unknown"));
        let err = result.expect_err("unsupported target must error");
        assert!(matches!(err, SoldrError::UnsupportedPlatform(_)));
    }
}
