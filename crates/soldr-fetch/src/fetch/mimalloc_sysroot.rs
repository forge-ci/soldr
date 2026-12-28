//! mimalloc sysroot fetcher.
//!
//! Consumes the soldr-toolchain `recipes/mimalloc-<platform>/` catalogue rows:
//!
//! ```text
//! lib/libmimalloc.{a,lib}
//! include/mimalloc.h
//! ```
//!
//! When `libmimalloc-sys` is in the transitive dependencies, blessed builds
//! inject Cargo build-script override config for `links = "mimalloc"`
//! (`rustc-link-lib=["static=mimalloc"]`, `rustc-link-search=["<sysroot>/lib"]`,
//! `metadata_include_dir="<sysroot>/include"`), skipping `build.rs` because
//! `libmimalloc-sys` has no env-var override hook.

use std::path::PathBuf;

use super::syslib_common::{ensure_bundle, CatalogueBundle, CatalogueSlug, SyslibKind};
use crate::core::{SoldrError, SoldrPaths};

/// Pinned mimalloc version vendored by `libmimalloc-sys` 0.1.49.
/// `c_src/mimalloc/v3/include/mimalloc.h` reports MI_MALLOC_VERSION
/// 30302, i.e. upstream mimalloc 3.3.2.
pub const MANAGED_MIMALLOC_VERSION: &str = "3.3.2";

pub const MIMALLOC_TARGETS: &[(&str, &str)] = CatalogueSlug::ALL_TARGET_SLUGS;

pub fn catalogue_slug_for(triple: &str) -> Option<&'static str> {
    SyslibKind::Mimalloc
        .slug_for_triple(triple)
        .map(CatalogueSlug::as_str)
}

pub fn asset_url_for(version: &str, slug: &str) -> String {
    super::syslib_common::asset_url_for(SyslibKind::Mimalloc.as_str(), version, slug)
}

pub async fn ensure_mimalloc_sysroot(
    paths: &SoldrPaths,
    target_triple: &str,
) -> Result<PathBuf, SoldrError> {
    let slug = SyslibKind::Mimalloc
        .slug_for_triple(target_triple)
        .ok_or_else(|| SyslibKind::Mimalloc.unsupported_platform_error("target", target_triple))?;
    ensure_bundle(
        paths,
        CatalogueBundle::new(SyslibKind::Mimalloc, MANAGED_MIMALLOC_VERSION, slug),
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
            catalogue_slug_for("aarch64-unknown-linux-gnu"),
            Some("linux-arm64-gnu")
        );
        assert_eq!(catalogue_slug_for("wasm32-unknown-unknown"), None);
    }

    #[test]
    fn asset_url_layout_matches_catalogue() {
        let u = asset_url_for(MANAGED_MIMALLOC_VERSION, "windows-x64");
        assert!(u.contains("/mimalloc/3.3.2/windows-x64/"));
        assert!(u.ends_with("/bundle.tar.zst"));
    }

    // No live "not yet ingested" assertion here: mimalloc rows are
    // expected to appear in the catalogue as part of soldr#1064.
    // Once they do, ensure_mimalloc_sysroot returns a real sysroot or a
    // network error, neither of which is a stable unit-test signal.
}
