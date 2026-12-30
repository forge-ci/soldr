//! ALSA (`libasound`) sysroot overlay for the catalogue GNU/Linux toolchain.
//!
//! The conda-built glibc 2.17 sysroot in `gnu-linux-toolchain` ships no ALSA
//! headers or `libasound.so.2`. Rust audio crates (`alsa-sys` via `cpal`,
//! `rodio`, `kira`, `bevy`) probe `pkg-config` for `alsa` and link `-lasound`,
//! which therefore fail under `--target *-unknown-linux-gnu`.
//!
//! Consumes the `zackees/soldr-toolchain` `recipes/alsa-<platform>/` catalogue
//! rows (`alsa-lib` 1.2.13, shared `libasound.so.2`, built inside manylinux2014
//! so every symbol retains the glibc 2.17 floor). Each row ships:
//!
//! ```text
//! include/alsa/asoundlib.h  (+ remaining include/alsa/*.h)
//! lib/libasound.so.2.0.0
//! lib/libasound.so.2 -> libasound.so.2.0.0
//! lib/libasound.so   -> libasound.so.2.0.0
//! lib/pkgconfig/alsa.pc
//! ```
//!
//! Layered onto the managed GNU sysroot alongside `libuuid` so both
//! `pkg-config` consumers (`alsa-sys`, CMake) and direct `cc` / `rustc-link-lib`
//! consumers resolve `<alsa/asoundlib.h>` and `-lasound` against glibc 2.17
//! while recording `DT_NEEDED: libasound.so.2` for runtime host audio plugins.

use std::path::Path;

use super::syslib_common::{ensure_bundle_normalized, CatalogueBundle, CatalogueSlug, SyslibKind};
use crate::core::{NormalizedPath, SoldrError, SoldrPaths};

pub const MANAGED_ALSA_VERSION: &str = "1.2.13";

pub fn catalogue_slug_for(triple: &str) -> Option<&'static str> {
    SyslibKind::Alsa
        .slug_for_triple(triple)
        .map(CatalogueSlug::as_str)
}

pub fn asset_url_for(version: &str, slug: &str) -> String {
    super::syslib_common::asset_url_for(SyslibKind::Alsa.as_str(), version, slug)
}

pub async fn ensure_alsa_sysroot(
    paths: &SoldrPaths,
    target_triple: &str,
) -> Result<NormalizedPath, SoldrError> {
    let slug = SyslibKind::Alsa
        .slug_for_triple(target_triple)
        .ok_or_else(|| SyslibKind::Alsa.unsupported_platform_error("target", target_triple))?;
    ensure_bundle_normalized(
        paths,
        CatalogueBundle::new(SyslibKind::Alsa, MANAGED_ALSA_VERSION, slug),
    )
    .await
}

/// Layer a materialized ALSA bundle at `root` onto the prepared GNU target
/// environment `env`.
///
/// * `CFLAGS_<t>` / `CXXFLAGS_<t>` gain `-isystem <root>/include`.
/// * `CARGO_TARGET_<T>_RUSTFLAGS` gains `-C link-arg=-L<root>/lib` and
///   `-C link-arg=-Wl,-rpath-link,<root>/lib` as standalone `-C` pairs so
///   prepared target rustflags split cleanly and never embed an RPATH.
/// * `PKG_CONFIG_LIBDIR` gains `:<root>/lib/pkgconfig` so direct `pkg-config`
///   and CMake probes discover `alsa.pc` alongside the sysroot.
pub fn overlay_env(env: &mut Vec<(String, String)>, target_triple: &str, root: &Path) {
    let target_u = target_triple.replace('-', "_");
    let target_upper = target_u.to_ascii_uppercase();
    let root = NormalizedPath::new(root);
    let include = format!("-isystem {}", root.join("include").as_path().display());
    let lib_dir = root.join("lib");
    let link = format!(
        "-C link-arg=-L{} -C link-arg=-Wl,-rpath-link,{}",
        lib_dir.as_path().display(),
        lib_dir.as_path().display()
    );
    let pkgconfig = lib_dir
        .join("pkgconfig")
        .as_path()
        .to_string_lossy()
        .into_owned();
    append_flag(env, &format!("CFLAGS_{target_u}"), &include);
    append_flag(env, &format!("CXXFLAGS_{target_u}"), &include);
    append_flag(
        env,
        &format!("CARGO_TARGET_{target_upper}_RUSTFLAGS"),
        &link,
    );
    append_path_entry(env, "PKG_CONFIG_LIBDIR", &pkgconfig);
}

fn append_flag(env: &mut Vec<(String, String)>, key: &str, flag: &str) {
    match env.iter_mut().find(|(k, _)| k == key) {
        Some((_, value)) if !value.is_empty() => {
            value.push(' ');
            value.push_str(flag);
        }
        Some((_, value)) => flag.clone_into(value),
        None => env.push((key.to_string(), flag.to_string())),
    }
}

fn append_path_entry(env: &mut Vec<(String, String)>, key: &str, entry: &str) {
    match env.iter_mut().find(|(k, _)| k == key) {
        Some((_, value)) if !value.is_empty() => {
            value.push(':');
            value.push_str(entry);
        }
        Some((_, value)) => entry.clone_into(value),
        None => env.push((key.to_string(), entry.to_string())),
    }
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
        assert_eq!(catalogue_slug_for("x86_64-pc-windows-msvc"), None);
    }

    #[test]
    fn asset_url_layout_matches_catalogue() {
        let u = asset_url_for(MANAGED_ALSA_VERSION, "linux-x64-gnu");
        assert!(u.contains("/alsa/1.2.13/linux-x64-gnu/"));
        assert!(u.ends_with("/bundle.tar.zst"));
    }

    #[test]
    fn ensure_rejects_unknown_target() {
        let tmp = kernal_api::fs::TemporaryDirectory::new().expect("tmpdir");
        let paths = SoldrPaths::with_root(tmp.path().to_path_buf());
        let result = kernal_api::rt::tokio::runtime::Runtime::new()
            .unwrap()
            .block_on(ensure_alsa_sysroot(&paths, "x86_64-unknown-linux-musl"));
        assert!(matches!(
            result.expect_err("unsupported target must error"),
            SoldrError::UnsupportedPlatform(_)
        ));
    }

    #[test]
    fn overlay_appends_include_link_and_pkgconfig() {
        let root = Path::new("/opt/alsa/package");
        let mut env = vec![
            (
                "CFLAGS_x86_64_unknown_linux_gnu".to_string(),
                "--sysroot=/s".to_string(),
            ),
            (
                "CXXFLAGS_x86_64_unknown_linux_gnu".to_string(),
                "--sysroot=/s".to_string(),
            ),
            (
                "CARGO_TARGET_X86_64_UNKNOWN_LINUX_GNU_RUSTFLAGS".to_string(),
                "-C link-arg=--sysroot=/s".to_string(),
            ),
            (
                "PKG_CONFIG_LIBDIR".to_string(),
                "/s/usr/lib/pkgconfig".to_string(),
            ),
        ];
        overlay_env(&mut env, "x86_64-unknown-linux-gnu", root);
        let include = format!("--sysroot=/s -isystem {}", root.join("include").display());
        let lib = root.join("lib");
        let link = format!(
            "-C link-arg=--sysroot=/s -C link-arg=-L{} -C link-arg=-Wl,-rpath-link,{}",
            lib.display(),
            lib.display()
        );
        let pc = format!("/s/usr/lib/pkgconfig:{}", lib.join("pkgconfig").display());
        assert_eq!(
            value(&env, "CFLAGS_x86_64_unknown_linux_gnu"),
            Some(include.as_str())
        );
        assert_eq!(
            value(&env, "CXXFLAGS_x86_64_unknown_linux_gnu"),
            Some(include.as_str())
        );
        assert_eq!(
            value(&env, "CARGO_TARGET_X86_64_UNKNOWN_LINUX_GNU_RUSTFLAGS"),
            Some(link.as_str())
        );
        assert_eq!(value(&env, "PKG_CONFIG_LIBDIR"), Some(pc.as_str()));
        assert_eq!(env.len(), 4, "overlay must not add new keys: {env:?}");
    }
}
