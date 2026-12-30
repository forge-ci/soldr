//! libuuid sysroot overlay for the catalogue GNU/Linux toolchain (soldr#3771).
//!
//! The conda-built glibc 2.17 sysroot in `gnu-linux-toolchain` ships no
//! libuuid, a library every distro sysroot carries. C code that includes
//! `<uuid/uuid.h>` and build scripts that emit `cargo:rustc-link-lib=uuid`
//! therefore fail for `--target *-unknown-linux-gnu` even though the host
//! build works off `/usr/include`.
//!
//! Consumes the soldr-toolchain `recipes/libuuid-<platform>/` catalogue rows
//! (util-linux libuuid, static, built inside manylinux2014 so it links
//! against glibc 2.17). Each row ships:
//!
//! ```text
//! include/uuid/uuid.h
//! lib/libuuid.a
//! lib/pkgconfig/uuid.pc
//! ```
//!
//! Unlike the `*-sys` substitutions, there is no crate to gate on and no
//! pkg-config probe to answer: the consumer is plain `cc` plus
//! `rustc-link-lib`. The bundle is therefore layered onto the managed
//! sysroot itself, through the same target-scoped variables that already
//! carry `--sysroot`.

use std::path::{Path, PathBuf};

use super::syslib_common::{ensure_bundle, CatalogueBundle, CatalogueSlug, SyslibKind};
use crate::core::{SoldrError, SoldrPaths};

pub const MANAGED_LIBUUID_VERSION: &str = "2.41.6";

pub fn catalogue_slug_for(triple: &str) -> Option<&'static str> {
    SyslibKind::Libuuid
        .slug_for_triple(triple)
        .map(CatalogueSlug::as_str)
}

pub fn asset_url_for(version: &str, slug: &str) -> String {
    super::syslib_common::asset_url_for(SyslibKind::Libuuid.as_str(), version, slug)
}

pub async fn ensure_libuuid_sysroot(
    paths: &SoldrPaths,
    target_triple: &str,
) -> Result<PathBuf, SoldrError> {
    let slug = SyslibKind::Libuuid
        .slug_for_triple(target_triple)
        .ok_or_else(|| SyslibKind::Libuuid.unsupported_platform_error("target", target_triple))?;
    ensure_bundle(
        paths,
        CatalogueBundle::new(SyslibKind::Libuuid, MANAGED_LIBUUID_VERSION, slug),
    )
    .await
}

/// Typed [`ensure_libuuid_sysroot`] returning a [`crate::core::NormalizedPath`].
pub async fn ensure_libuuid_sysroot_normalized(
    paths: &SoldrPaths,
    target_triple: &str,
) -> Result<crate::core::NormalizedPath, SoldrError> {
    ensure_libuuid_sysroot(paths, target_triple)
        .await
        .map(crate::core::NormalizedPath::from)
}

/// Layer a materialized libuuid bundle at `root` onto the prepared GNU
/// target environment `env`.
///
/// * `CFLAGS_<t>` / `CXXFLAGS_<t>` gain `-isystem <root>/include`, which
///   cc-rs and cmake-rs both read, so `<uuid/uuid.h>` resolves beside the
///   sysroot headers.
/// * `CARGO_TARGET_<T>_RUSTFLAGS` gains `-C link-arg=-L<root>/lib`, so a
///   build script's `cargo:rustc-link-lib=uuid` finds the static
///   `libuuid.a` at the final link. It is spelled as a `-C` pair because
///   prepared target rustflags are split only on ` -C ` (so paths may hold
///   spaces); a bare `-L native=` would be glued onto the preceding value.
///
/// Values are appended to existing entries (the GNU toolchain has already
/// pushed `--sysroot` into all three) and created when absent.
pub fn overlay_env(env: &mut Vec<(String, String)>, target_triple: &str, root: &Path) {
    let target_u = target_triple.replace('-', "_");
    let target_upper = target_u.to_ascii_uppercase();
    let include = format!("-isystem {}", root.join("include").display());
    let link = format!("-C link-arg=-L{}", root.join("lib").display());
    append_flag(env, &format!("CFLAGS_{target_u}"), &include);
    append_flag(env, &format!("CXXFLAGS_{target_u}"), &include);
    append_flag(
        env,
        &format!("CARGO_TARGET_{target_upper}_RUSTFLAGS"),
        &link,
    );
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
        let u = asset_url_for(MANAGED_LIBUUID_VERSION, "linux-x64-gnu");
        assert!(u.contains("/libuuid/2.41.6/linux-x64-gnu/"));
        assert!(u.ends_with("/bundle.tar.zst"));
    }

    #[test]
    fn ensure_rejects_unknown_target() {
        let tmp = kernal_api::fs::TemporaryDirectory::new().expect("tmpdir");
        let paths = SoldrPaths::with_root(tmp.path().to_path_buf());
        let result = kernal_api::rt::tokio::runtime::Runtime::new()
            .unwrap()
            .block_on(ensure_libuuid_sysroot(&paths, "x86_64-unknown-linux-musl"));
        assert!(matches!(
            result.expect_err("unsupported target must error"),
            SoldrError::UnsupportedPlatform(_)
        ));
    }

    #[test]
    fn overlay_appends_include_and_link_search_to_existing_target_flags() {
        let root = Path::new("/opt/uuid/package");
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
        ];
        overlay_env(&mut env, "x86_64-unknown-linux-gnu", root);
        // Built through `Path::join` so the expectation holds on a Windows
        // host too, where the separator differs.
        let include = format!("--sysroot=/s -isystem {}", root.join("include").display());
        let link = format!(
            "-C link-arg=--sysroot=/s -C link-arg=-L{}",
            root.join("lib").display()
        );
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
        assert_eq!(env.len(), 3, "overlay must not add new keys: {env:?}");
    }

    #[test]
    fn overlay_creates_missing_target_flags() {
        let root = Path::new("/u/package");
        let mut env = Vec::new();
        overlay_env(&mut env, "aarch64-unknown-linux-gnu", root);
        let include = format!("-isystem {}", root.join("include").display());
        let link = format!("-C link-arg=-L{}", root.join("lib").display());
        assert_eq!(
            value(&env, "CFLAGS_aarch64_unknown_linux_gnu"),
            Some(include.as_str())
        );
        assert_eq!(
            value(&env, "CARGO_TARGET_AARCH64_UNKNOWN_LINUX_GNU_RUSTFLAGS"),
            Some(link.as_str())
        );
    }
}
