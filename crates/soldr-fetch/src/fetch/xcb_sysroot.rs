//! XCB (`libxcb` + `xorgproto` + `libXau` + `libXdmcp`) sysroot overlay for
//! the catalogue GNU/Linux toolchain.
//!
//! The conda-built glibc 2.17 sysroot in `gnu-linux-toolchain` ships no XCB
//! headers or libraries. Linux GUI crates (`xcb`, `x11rb`, `winit`,
//! `eframe`/`egui`, `glutin`, `arboard`) probe `pkg-config` for `xcb` (and
//! extension `.pc` files such as `xcb-xfixes`, `xcb-shape`, `xcb-render`,
//! `xcb-randr`, `xcb-xkb`, `xcb-shm`, `xcb-glx`, `xcb-dri3`, `xcb-present`,
//! `xcb-xinput`) and link `-lxcb*`, which therefore fail under
//! `--target *-unknown-linux-gnu`.
//!
//! Consumes the `zackees/soldr-toolchain` `recipes/xcb-<platform>/` catalogue
//! rows (`libxcb` 1.17.0 + `xorgproto` 2024.1 + `libXau` 1.0.12 +
//! `libXdmcp` 1.1.5, built inside manylinux2014 so every symbol retains the
//! glibc 2.17 floor).

use std::path::Path;

use super::syslib_common::{ensure_bundle_normalized, CatalogueBundle, CatalogueSlug, SyslibKind};
use crate::core::{NormalizedPath, SoldrError, SoldrPaths};

pub const MANAGED_XCB_VERSION: &str = "1.17.0";

pub fn catalogue_slug_for(triple: &str) -> Option<&'static str> {
    SyslibKind::Xcb
        .slug_for_triple(triple)
        .map(CatalogueSlug::as_str)
}

pub fn asset_url_for(version: &str, slug: &str) -> String {
    super::syslib_common::asset_url_for(SyslibKind::Xcb.as_str(), version, slug)
}

pub async fn ensure_xcb_sysroot(
    paths: &SoldrPaths,
    target_triple: &str,
) -> Result<NormalizedPath, SoldrError> {
    let slug = SyslibKind::Xcb
        .slug_for_triple(target_triple)
        .ok_or_else(|| SyslibKind::Xcb.unsupported_platform_error("target", target_triple))?;
    ensure_bundle_normalized(
        paths,
        CatalogueBundle::new(SyslibKind::Xcb, MANAGED_XCB_VERSION, slug),
    )
    .await
}

/// Layer a materialized XCB bundle at `root` onto the prepared GNU target
/// environment `env`.
///
/// Mirrors [`super::alsa_sysroot::overlay_env`]: appends `-isystem <root>/include`
/// to `CFLAGS_<t>`/`CXXFLAGS_<t>`, appends `-C link-arg=-L<root>/lib` and
/// `-C link-arg=-Wl,-rpath-link,<root>/lib` to `CARGO_TARGET_<T>_RUSTFLAGS` (so
/// transitive `DT_NEEDED` libraries `libXau.so.6`/`libXdmcp.so.6` resolve at
/// link time with zero embedded RPATH), and appends `:<root>/lib/pkgconfig` to
/// `PKG_CONFIG_LIBDIR`.
pub fn overlay_env(env: &mut Vec<(String, String)>, target_triple: &str, root: &Path) {
    super::alsa_sysroot::overlay_env(env, target_triple, root);
}

#[cfg(test)]
mod tests {
    use super::*;

    fn value<'a>(env: &'a [(String, String)], key: &str) -> Option<&'a str> {
        env.iter().find(|(k, _)| k == key).map(|(_, v)| v.as_str())
    }

    #[test]
    fn slug_for_supported_triples() {
        assert_eq!(
            catalogue_slug_for("x86_64-unknown-linux-gnu"),
            Some("linux-x64-gnu")
        );
        assert_eq!(
            catalogue_slug_for("aarch64-unknown-linux-gnu"),
            Some("linux-arm64-gnu")
        );
        assert_eq!(catalogue_slug_for("x86_64-unknown-linux-musl"), None);
        assert_eq!(catalogue_slug_for("aarch64-apple-darwin"), None);
    }

    #[test]
    fn asset_url_layout_matches_catalogue() {
        let u = asset_url_for(MANAGED_XCB_VERSION, "linux-arm64-gnu");
        assert!(u.contains("/xcb/1.17.0/linux-arm64-gnu/"));
        assert!(u.ends_with("/bundle.tar.zst"));
    }

    #[test]
    fn ensure_rejects_unknown_target() {
        let tmp = kernal_api::fs::TemporaryDirectory::new().expect("tmpdir");
        let paths = SoldrPaths::with_root(tmp.path().to_path_buf());
        let result = kernal_api::rt::tokio::runtime::Runtime::new()
            .unwrap()
            .block_on(ensure_xcb_sysroot(&paths, "x86_64-pc-windows-msvc"));
        assert!(matches!(
            result.expect_err("unsupported target must error"),
            SoldrError::UnsupportedPlatform(_)
        ));
    }

    #[test]
    fn overlay_appends_include_link_and_pkgconfig() {
        let root = Path::new("/opt/xcb/package");
        let mut env = vec![
            (
                "CFLAGS_aarch64_unknown_linux_gnu".to_string(),
                "--sysroot=/s".to_string(),
            ),
            (
                "CXXFLAGS_aarch64_unknown_linux_gnu".to_string(),
                "--sysroot=/s".to_string(),
            ),
            (
                "CARGO_TARGET_AARCH64_UNKNOWN_LINUX_GNU_RUSTFLAGS".to_string(),
                "-C link-arg=--sysroot=/s".to_string(),
            ),
            (
                "PKG_CONFIG_LIBDIR".to_string(),
                "/s/usr/lib/pkgconfig".to_string(),
            ),
        ];
        overlay_env(&mut env, "aarch64-unknown-linux-gnu", root);
        let lib = root.join("lib");
        assert!(value(&env, "CFLAGS_aarch64_unknown_linux_gnu")
            .unwrap()
            .contains(&format!("-isystem {}", root.join("include").display())));
        assert!(
            value(&env, "CARGO_TARGET_AARCH64_UNKNOWN_LINUX_GNU_RUSTFLAGS")
                .unwrap()
                .contains(&format!("-C link-arg=-Wl,-rpath-link,{}", lib.display()))
        );
        assert!(value(&env, "PKG_CONFIG_LIBDIR")
            .unwrap()
            .ends_with(&format!(":{}", lib.join("pkgconfig").display())));
    }
}
