//! Catalogue asset shapes whose installer extraction profile is known.

use std::fs::File;
use std::path::Path;

use crate::core::SoldrError;

use super::{tar_options, Profile};
use crate::fetch::manifest_lookup::ManifestEntry;
use crate::fetch::{apple_sdk, archive, darwin_toolchain, llvm, syslib_common, xwin_cache};

pub(in crate::fetch) enum Extractor {
    Syslib,
    Xwin,
    AppleSdk,
    DarwinUnit {
        resources_only: bool,
    },
    CompilerRt,
    Llvm,
    Zccache {
        format: archive::ArchiveFormat,
        binary: String,
    },
}

impl Extractor {
    pub(in crate::fetch) fn extract(self, archive: &Path, tree: &Path) -> Result<(), SoldrError> {
        match self {
            Self::Syslib => syslib_common::extract_tar_zst(File::open(archive)?, tree),
            Self::Xwin => xwin_cache::extract_tar_zst_tree(File::open(archive)?, tree),
            Self::AppleSdk => apple_sdk::extract_tar_zst_tree(File::open(archive)?, tree),
            Self::DarwinUnit { resources_only } => {
                darwin_toolchain::extract_unit(archive, tree, resources_only)
            }
            Self::CompilerRt => {
                let decoder =
                    kernal_api::archive::streaming::ZstdDecoder::new(File::open(archive)?)?;
                super::super::tar_extract::unpack_tar(
                    &mut kernal_api::archive::streaming::TarArchive::new(decoder),
                    tree,
                )
            }
            Self::Llvm => llvm::extract_llvm_tree(archive, tree),
            Self::Zccache { format, binary } => {
                archive::extract_tool_asset(archive, tree, format, "zccache", &[binary])
            }
        }
    }
}

pub(in crate::fetch) fn profiles(entry: &ManifestEntry) -> Vec<(Profile, Extractor)> {
    let mut profiles = Vec::new();
    let mut add = |extractor, options: String, implementation| {
        profiles.push((
            Profile::new(&entry.sha256, extractor, options),
            implementation,
        ));
    };
    if entry.repo == "zccache" && matches!(entry.owner.as_str(), "forge-ci" | "zackees") {
        let format = archive::ArchiveFormat::detect(&entry.asset);
        let binary = if entry.asset.contains("windows") || entry.asset.contains("-win-") {
            "zccache.exe"
        } else {
            "zccache"
        };
        if let Ok(options) = serde_json::to_string(&(format.name(), [binary])) {
            add(
                "catalogue-tool/1",
                options,
                Extractor::Zccache {
                    format,
                    binary: binary.into(),
                },
            );
        }
        return profiles;
    }
    let url = entry.direct_url().and_then(|url| url::Url::parse(url).ok());
    let source_path = entry.source_path.as_deref().or_else(|| {
        url.as_ref()?
            .path()
            .split_once("/assets/")
            .map(|(_, path)| path)
    });
    let Some(path) = source_path else {
        return profiles;
    };
    let components: Vec<_> = path.split('/').collect();
    let tar = || tar_options().to_owned();
    let darwin = || Extractor::DarwinUnit {
        resources_only: false,
    };
    match components.as_slice() {
        ["xwin-cache", _, _, "xwin-cache.tar.zst"] => {
            add("xwin-tar-zst/1", String::new(), Extractor::Xwin);
        }
        ["apple-sdk", _, _, "sdk.tar.zst" | "sdk.tar.zstd"] => {
            add("apple-sdk-tar-zst/1", tar(), Extractor::AppleSdk);
            add("darwin-unit-tar-zst/1", tar(), darwin());
        }
        ["compiler-rt", _, "windows-x64", "bundle.tar.zst"] => {
            add("compiler-rt-tar-zst/1", tar(), Extractor::CompilerRt);
        }
        ["compiler-rt", _, "darwin-arm64", "bundle.tar.zst"] => {
            add("darwin-unit-tar-zst/1", tar(), darwin());
            add(
                "darwin-unit-tar-zst/1",
                format!("resources-only/{}", tar_options()),
                Extractor::DarwinUnit {
                    resources_only: true,
                },
            );
        }
        ["swift", _, "linux-x64-gnu", "bundle.tar.zst"] => {
            add("darwin-unit-tar-zst/1", tar(), darwin());
        }
        ["llvm-tools", _, "linux-x64-gnu", "bundle.tar.zst"] => {
            add("darwin-unit-tar-zst/1", tar(), darwin());
            add("syslib-tar-zst/1", tar(), Extractor::Syslib);
        }
        ["clang", _, _, file] if file.starts_with("llvm-") && file.ends_with(".tar.zst") => {
            add("llvm-tar-zst/1", String::new(), Extractor::Llvm);
        }
        [tool, _, _, "bundle.tar.zst"] if SYSLIB_BUNDLE_TOOLS.contains(tool) => {
            add("syslib-tar-zst/1", tar(), Extractor::Syslib);
        }
        _ => {}
    }
    profiles
}

const SYSLIB_BUNDLE_TOOLS: &[&str] = &[
    "llvm-tools",
    "llvm-host-libs",
    "zstd",
    "zlib-ng",
    "python",
    "cmake",
    "ninja",
    "sqlite",
    "mingw-w64-gcc",
    "mingw-w64-sysroot",
    "mingw-w64-cross",
    "mimalloc",
    "libuuid",
    "alsa",
    "xcb",
    "openssl",
    "uv",
    "nodelib",
    "bzip2",
    "gnu-linux-toolchain",
    "msvc",
    "lzma",
    "musl-linux-toolchain",
    "widl",
    "libdmg-hfsplus",
];
