//! Enumerate and materialise the catalogued toolchain assets a linux-x86_64
//! host fetches, so one read-only image can serve them as
//! `SOLDR_TOOLCHAIN_LOWER` (forge-ci/gh-runner#972).
//!
//! * [`enumerate`] lists `(asset, version, target, install_rel_path, stamp)`
//!   from the compiled-in pins; `url` and `sha256` are filled where the pin
//!   is compiled in (LLVM, xwin, reld) and `url` alone for catalogue bundles,
//!   whose sha256 lives in the published catalogue.
//! * [`materialize`] installs each asset through the normal `ensure_*` path
//!   into a staging root, so stamps, case aliases and layout match exactly
//!   what a job would have written under its own root.
//!
//! The layout is the `SoldrPaths` root layout: `<root>/bin/...` and
//! `<root>/sdk/...`, which `toolchain_lower` accepts as-is.

use std::path::Path;

use serde::{Deserialize, Serialize};

use crate::core::{SoldrError, SoldrPaths};

/// The only host whose assets can be listed or materialised today.
pub const HOST_LINUX_X86_64: &str = "linux-x86_64";
const HOST_TRIPLE: &str = "x86_64-unknown-linux-gnu";

/// Targets a linux-x86_64 job fetches target-shaped assets for (host
/// sysroots plus the xwin/MSVC cross lane).
pub const DEFAULT_TARGETS: &[&str] = &["x86_64-unknown-linux-gnu", "x86_64-pc-windows-msvc"];

/// Every canonical cross-lint target a target-shaped asset can be listed for
/// with `all_targets` (soldr#5123).
pub const ALL_TARGETS: &[&str] = &[
    "x86_64-unknown-linux-gnu",
    "aarch64-unknown-linux-gnu",
    "x86_64-unknown-linux-musl",
    "aarch64-unknown-linux-musl",
    "x86_64-pc-windows-msvc",
    "aarch64-pc-windows-msvc",
    "x86_64-pc-windows-gnu",
    "x86_64-apple-darwin",
    "aarch64-apple-darwin",
];

/// One catalogued asset. `(asset, version, target)` is its identity.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct AssetSpec {
    pub asset: String,
    pub version: String,
    /// Rust target triple for target-shaped assets, `None` for host tools.
    #[serde(default)]
    pub target: Option<String>,
    /// Install directory relative to the staging root (`bin/...`, `sdk/...`).
    pub install_rel_path: String,
    /// Completion marker relative to `install_rel_path`.
    pub stamp: String,
    #[serde(default)]
    pub url: Option<String>,
    #[serde(default)]
    pub sha256: Option<String>,
}

impl AssetSpec {
    fn key(&self) -> (&str, &str, Option<&str>) {
        (&self.asset, &self.version, self.target.as_deref())
    }
}

/// Result of installing one asset.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct MaterializedAsset {
    pub asset: String,
    pub version: String,
    pub target: Option<String>,
    pub install_rel_path: String,
}

fn syslib(lib: &str, version: &str, slug: &str, target: Option<&str>) -> AssetSpec {
    AssetSpec {
        asset: lib.to_string(),
        version: version.to_string(),
        target: target.map(str::to_string),
        install_rel_path: format!("bin/syslib/{lib}/{version}/{slug}"),
        stamp: ".complete".to_string(),
        url: Some(super::syslib_common::asset_url_for(lib, version, slug)),
        sha256: None,
    }
}

fn check_host(host: &str) -> Result<(), SoldrError> {
    if host == HOST_LINUX_X86_64 {
        Ok(())
    } else {
        Err(SoldrError::UnsupportedPlatform(format!(
            "toolchain assets: unsupported host `{host}` (only {HOST_LINUX_X86_64})"
        )))
    }
}

/// The assets a linux-x86_64 host fetches for `targets` (or every canonical
/// cross-lint target with `all_targets`). `DEFAULT_TARGETS` covers the Linux
/// x64 host and Windows x64 MSVC cross lane; `all_targets` adds arm64 GNU,
/// musl x64/arm64, mingw-w64-cross, Apple SDKs (`darwin-x86_64` and
/// `darwin-aarch64`), and arm64 xwin.
pub fn enumerate(
    host: &str,
    targets: &[String],
    all_targets: bool,
) -> Result<Vec<AssetSpec>, SoldrError> {
    check_host(host)?;
    let targets: Vec<&str> = if all_targets {
        ALL_TARGETS.to_vec()
    } else if targets.is_empty() {
        DEFAULT_TARGETS.to_vec()
    } else {
        targets.iter().map(String::as_str).collect()
    };
    for target in &targets {
        if !ALL_TARGETS.contains(target) {
            return Err(SoldrError::UnsupportedPlatform(format!(
                "toolchain assets: no asset recipe for target `{target}`; known: {ALL_TARGETS:?}"
            )));
        }
    }

    let mut out = Vec::new();
    let (llvm_url, llvm_sha) = super::llvm::managed_pin_for(HOST_TRIPLE)
        .ok_or_else(super::llvm::unsupported_host_error)?;
    let llvm_version = format!(
        "{}-{}",
        super::llvm::MANAGED_LLVM_VERSION,
        super::llvm::MANAGED_LLVM_REVISION
    );
    out.push(AssetSpec {
        asset: "llvm".into(),
        version: llvm_version.clone(),
        target: None,
        install_rel_path: format!("bin/llvm-{llvm_version}"),
        stamp: ".complete".into(),
        url: Some(llvm_url.into()),
        sha256: Some(llvm_sha.into()),
    });
    out.push(syslib(
        "llvm-tools",
        super::llvm_tools_bundle::MANAGED_LLVM_TOOLS_VERSION,
        "linux-x64-gnu",
        None,
    ));
    out.push(syslib(
        "cmake",
        super::cmake_tools::MANAGED_CMAKE_VERSION,
        "linux-x64-gnu",
        None,
    ));
    let (reld_dir, reld_url, reld_sha) = super::reld::managed_host_install()?;
    out.push(AssetSpec {
        asset: "reld".into(),
        version: super::reld::MANAGED_RELD_VERSION.into(),
        target: None,
        install_rel_path: format!("bin/{reld_dir}"),
        stamp: format!("reld{}", std::env::consts::EXE_SUFFIX),
        url: Some(reld_url),
        sha256: Some(reld_sha.into()),
    });

    for target in targets {
        push_target_assets(target, &mut out);
    }
    Ok(out)
}

/// Target-shaped assets for one target: cross toolchains, sysroots, Apple SDK,
/// xwin, and MSVC Clang resources.
fn push_target_assets(target: &str, out: &mut Vec<AssetSpec>) {
    if let Some(gnu) = super::gnu_linux_toolchain::GnuLinuxToolchainTarget::for_triple(target) {
        out.push(syslib(
            "gnu-linux-toolchain",
            super::gnu_linux_toolchain::GNU_LINUX_TOOLCHAIN_VERSION,
            gnu.slug(),
            Some(target),
        ));
    }
    if let Some(musl) = super::musl_linux_toolchain::MuslLinuxToolchainTarget::for_triple(target) {
        out.push(syslib(
            "musl-linux-toolchain",
            super::musl_linux_toolchain::MUSL_LINUX_TOOLCHAIN_VERSION,
            musl.slug(),
            Some(target),
        ));
    }
    if target == super::mingw_w64_gcc::MINGW_W64_GCC_TARGET {
        out.push(syslib(
            super::mingw_w64_gcc::MINGW_W64_CROSS_TOOL,
            super::mingw_w64_gcc::MINGW_W64_CROSS_VERSION,
            super::mingw_w64_gcc::MINGW_W64_CROSS_HOST_SLUG,
            Some(target),
        ));
    }
    if let Some(shape) = apple_sdk_shape_for_target(target) {
        let version = super::apple_sdk::MANAGED_APPLE_SDK_VERSION;
        out.push(AssetSpec {
            asset: "apple-sdk".into(),
            version: version.into(),
            target: Some(target.to_string()),
            install_rel_path: format!("bin/apple-sdk/{version}/{}", shape.catalogue_slug()),
            stamp: ".complete".into(),
            url: Some(super::apple_sdk::asset_url_for(version, shape)),
            sha256: None,
        });
    }
    let per_target: [(&str, &str, Option<&'static str>); 4] = [
        (
            "sqlite",
            super::sqlite_sysroot::MANAGED_SQLITE_VERSION,
            super::sqlite_sysroot::catalogue_slug_for(target),
        ),
        (
            "zstd",
            super::zstd_sysroot::MANAGED_ZSTD_VERSION,
            super::zstd_sysroot::catalogue_slug_for(target),
        ),
        (
            "lzma",
            super::lzma_sysroot::MANAGED_LZMA_VERSION,
            super::lzma_sysroot::catalogue_slug_for(target),
        ),
        (
            "zlib-ng",
            super::zlib_ng_sysroot::MANAGED_ZLIB_NG_VERSION,
            super::zlib_ng_sysroot::catalogue_slug_for(target),
        ),
    ];
    for (lib, version, slug) in per_target {
        if let Some(slug) = slug {
            out.push(syslib(lib, version, slug, Some(target)));
        }
    }
    if let Ok((url, sha256)) = super::xwin_cache::xwin_bundle_spec(target) {
        out.push(AssetSpec {
            asset: "xwin".into(),
            version: super::xwin_cache::MANAGED_XWIN_CACHE_VERSION.into(),
            target: Some(target.to_string()),
            install_rel_path: format!(
                "sdk/{target}/xwin/{}",
                super::xwin_cache::MANAGED_XWIN_CACHE_VERSION
            ),
            stamp: ".complete".into(),
            url: Some(url.into()),
            sha256: Some(sha256.into()),
        });
    }
    if crate::core::TargetTriple::from_triple(target).ok()
        == Some(crate::core::TargetTriple::X86_64_PC_WINDOWS_MSVC)
    {
        out.push(AssetSpec {
            asset: "msvc-resources".into(),
            version: super::MANAGED_LLVM_VERSION.into(),
            target: Some(target.to_string()),
            install_rel_path: "sdk/windows-msvc/clang-resources".into(),
            stamp: ".complete".into(),
            url: Some(super::syslib_common::asset_url_for(
                "compiler-rt",
                super::MANAGED_LLVM_VERSION,
                "windows-x64",
            )),
            sha256: None,
        });
    }
}

fn apple_sdk_shape_for_target(target: &str) -> Option<super::apple_sdk::AppleSdkShape> {
    match crate::core::TargetTriple::from_triple(target).ok()? {
        crate::core::TargetTriple::X86_64_APPLE_DARWIN => {
            Some(super::apple_sdk::AppleSdkShape::ThinX86_64)
        }
        crate::core::TargetTriple::AARCH64_APPLE_DARWIN => {
            Some(super::apple_sdk::AppleSdkShape::ThinAArch64)
        }
        _ => None,
    }
}

/// Narrow `all` to the entries named by an `--assets` file: a JSON array of
/// [`AssetSpec`]-shaped objects, or `{"assets": [...]}` (the `assets --json`
/// output). Only `(asset, version, target)` is read; URLs in the file are
/// ignored, and an entry that is not in `all` is an error, so a file can
/// narrow soldr's list but never name something new to fetch.
pub fn select_from_file(all: &[AssetSpec], body: &str) -> Result<Vec<AssetSpec>, SoldrError> {
    #[derive(Deserialize)]
    struct Wrapped {
        assets: Vec<AssetSpec>,
    }
    let wanted: Vec<AssetSpec> = match serde_json::from_str::<Vec<AssetSpec>>(body) {
        Ok(list) => list,
        Err(_) => {
            serde_json::from_str::<Wrapped>(body)
                .map_err(|e| SoldrError::Other(format!("toolchain assets file: {e}")))?
                .assets
        }
    };
    let mut out = Vec::with_capacity(wanted.len());
    for want in &wanted {
        let found = all.iter().find(|spec| spec.key() == want.key());
        match found {
            Some(spec) if !out.contains(spec) => out.push(spec.clone()),
            Some(_) => {}
            None => {
                return Err(SoldrError::Other(format!(
                    "toolchain assets file names {} {} (target {:?}), which is not in soldr's asset list",
                    want.asset, want.version, want.target
                )))
            }
        }
    }
    Ok(out)
}

async fn install_one(paths: &SoldrPaths, spec: &AssetSpec) -> Result<(), SoldrError> {
    let target = spec.target.as_deref().unwrap_or(HOST_TRIPLE);
    match spec.asset.as_str() {
        "llvm" => super::llvm::ensure_llvm_toolchain(paths).await.map(drop),
        "llvm-tools" => super::llvm_tools_bundle::ensure_llvm_tools_bundle(paths, HOST_TRIPLE)
            .await
            .map(drop),
        "cmake" => super::cmake_tools::ensure_cmake_bundle(paths, HOST_TRIPLE)
            .await
            .map(drop),
        "reld" => super::reld::ensure_reld(paths).await.map(drop),
        "gnu-linux-toolchain" => super::gnu_linux_toolchain::ensure(paths, target)
            .await
            .map(drop),
        "musl-linux-toolchain" => super::musl_linux_toolchain::ensure(paths, target)
            .await
            .map(drop),
        "mingw-w64-cross" => super::mingw_w64_gcc::ensure_mingw_w64_cross(paths)
            .await
            .map(drop),
        "apple-sdk" => super::apple_sdk::ensure_apple_sdk(paths, Some(target))
            .await
            .map(drop),
        "sqlite" => super::sqlite_sysroot::ensure_sqlite_sysroot(paths, target)
            .await
            .map(drop),
        "zstd" => super::zstd_sysroot::ensure_zstd_sysroot(paths, target)
            .await
            .map(drop),
        "lzma" => super::lzma_sysroot::ensure_lzma_sysroot(paths, target)
            .await
            .map(drop),
        "zlib-ng" => super::zlib_ng_sysroot::ensure_zlib_ng_sysroot(paths, target)
            .await
            .map(drop),
        "xwin" => super::xwin_cache::ensure_xwin_cache(paths, target)
            .await
            .map(drop),
        "msvc-resources" => {
            let llvm_bin = super::llvm::ensure_llvm_toolchain(paths).await?;
            super::msvc_resources::ensure(paths, &llvm_bin, target)
                .await
                .map(drop)
        }
        other => Err(SoldrError::Other(format!(
            "toolchain materialize: no installer for asset `{other}`"
        ))),
    }
}

/// Install `specs` into `root` through the normal `ensure_*` paths and check
/// each stamp afterwards.
///
/// Refuses to run with `SOLDR_TOOLCHAIN_LOWER` set (a lower hit is served in
/// place and would write nothing) or with an override that redirects an
/// asset away from `root`.
pub async fn materialize(
    root: &Path,
    specs: &[AssetSpec],
) -> Result<Vec<MaterializedAsset>, SoldrError> {
    if crate::core::toolchain_lower().is_some() {
        return Err(SoldrError::Other(
            "toolchain materialize: unset SOLDR_TOOLCHAIN_LOWER; a lower hit is used in place and nothing would be installed".into(),
        ));
    }
    for key in [
        crate::core::EnvKey::SoldrLlvmDir,
        crate::core::EnvKey::SoldrReldBin,
        crate::core::EnvKey::Sdkroot,
        crate::core::EnvKey::SoldrAppleSdkVersion,
        crate::core::EnvKey::SoldrAppleSdkShape,
    ] {
        if key.get_os().is_some_and(|value| !value.is_empty()) {
            let var = key.name();
            return Err(SoldrError::Other(format!(
                "toolchain materialize: unset {var}; it redirects an asset away from the staging root"
            )));
        }
    }
    std::fs::create_dir_all(root)?;
    let paths = SoldrPaths::with_root(root.to_path_buf());
    let mut done = Vec::with_capacity(specs.len());
    for spec in specs {
        install_one(&paths, spec).await?;
        let stamp = root.join(&spec.install_rel_path).join(&spec.stamp);
        if !stamp.is_file() {
            return Err(SoldrError::Other(format!(
                "toolchain materialize: {} {} installed but {} is missing",
                spec.asset,
                spec.version,
                stamp.display()
            )));
        }
        done.push(MaterializedAsset {
            asset: spec.asset.clone(),
            version: spec.version.clone(),
            target: spec.target.clone(),
            install_rel_path: spec.install_rel_path.clone(),
        });
    }
    Ok(done)
}

#[cfg(test)]
#[path = "toolchain_assets_tests.rs"]
mod tests;
