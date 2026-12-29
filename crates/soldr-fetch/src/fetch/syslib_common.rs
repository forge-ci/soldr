//! Shared download, extraction, and typed catalogue registry for prebuilt
//! `*-sys` C library and host-tool bundles (soldr#5499).
//!
//! All catalogue-backed syslib/tool bundles are addressed by the closed typed
//! [`CatalogueBundle`] (`SyslibKind`, `version`, [`CatalogueSlug`]) instead of
//! duplicated `(&str, &str)` slug tables and magic library-name comparisons.

use crate::fetch::host_contract::BUNDLE_STAMP;
use kernal_api::archive::streaming;
use kernal_api::hash::Sha256Hasher;
use std::fmt;
use std::fs;
use std::io;
use std::path::{Path, PathBuf};

use super::manifest_lookup;
use crate::core::{SoldrError, SoldrPaths, TargetTriple};

pub const SYSLIB_ASSET_ORIGIN_ENV_VAR: &str = "SOLDR_SYSLIB_ASSET_ORIGIN";
const DEFAULT_SYSLIB_ASSET_ORIGIN: &str =
    "https://media.githubusercontent.com/media/zackees/soldr-toolchain/assets";

/// Canonical catalogue platform slug for `soldr-toolchain` syslib & tool
/// bundles (`<lib>/<version>/<slug>/bundle.tar.zst`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum CatalogueSlug {
    WindowsX64,
    WindowsX64Gnu,
    WindowsArm64,
    DarwinX64,
    DarwinArm64,
    LinuxX64Gnu,
    LinuxArm64Gnu,
    LinuxX64Musl,
    LinuxArm64Musl,
}

impl CatalogueSlug {
    /// All nine canonical catalogue platform slugs.
    pub const ALL: [Self; 9] = [
        Self::WindowsX64,
        Self::WindowsX64Gnu,
        Self::WindowsArm64,
        Self::DarwinX64,
        Self::DarwinArm64,
        Self::LinuxX64Gnu,
        Self::LinuxArm64Gnu,
        Self::LinuxX64Musl,
        Self::LinuxArm64Musl,
    ];

    /// Canonical `(rust_triple, catalogue_slug)` slice for compatibility with
    /// tests that inspect the 9-target syslib matrix.
    pub const ALL_TARGET_SLUGS: &'static [(&'static str, &'static str)] = &[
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

    /// Catalogue path segment (e.g. `"linux-x64-gnu"`).
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::WindowsX64 => "windows-x64",
            Self::WindowsX64Gnu => "windows-x64-gnu",
            Self::WindowsArm64 => "windows-arm64",
            Self::DarwinX64 => "darwin-x64",
            Self::DarwinArm64 => "darwin-arm64",
            Self::LinuxX64Gnu => "linux-x64-gnu",
            Self::LinuxArm64Gnu => "linux-arm64-gnu",
            Self::LinuxX64Musl => "linux-x64-musl",
            Self::LinuxArm64Musl => "linux-arm64-musl",
        }
    }

    /// Parse a canonical catalogue slug string.
    #[must_use]
    pub fn parse(raw: &str) -> Option<Self> {
        match raw {
            "windows-x64" => Some(Self::WindowsX64),
            "windows-x64-gnu" => Some(Self::WindowsX64Gnu),
            "windows-arm64" => Some(Self::WindowsArm64),
            "darwin-x64" => Some(Self::DarwinX64),
            "darwin-arm64" => Some(Self::DarwinArm64),
            "linux-x64-gnu" => Some(Self::LinuxX64Gnu),
            "linux-arm64-gnu" => Some(Self::LinuxArm64Gnu),
            "linux-x64-musl" => Some(Self::LinuxX64Musl),
            "linux-arm64-musl" => Some(Self::LinuxArm64Musl),
            _ => None,
        }
    }

    /// Map a canonical Rust [`TargetTriple`] to its standard catalogue slug.
    #[must_use]
    pub const fn for_target(target: TargetTriple) -> Option<Self> {
        match target {
            TargetTriple::X86_64_PC_WINDOWS_MSVC => Some(Self::WindowsX64),
            TargetTriple::X86_64_PC_WINDOWS_GNU => Some(Self::WindowsX64Gnu),
            TargetTriple::AARCH64_PC_WINDOWS_MSVC => Some(Self::WindowsArm64),
            TargetTriple::X86_64_APPLE_DARWIN => Some(Self::DarwinX64),
            TargetTriple::AARCH64_APPLE_DARWIN => Some(Self::DarwinArm64),
            TargetTriple::X86_64_UNKNOWN_LINUX_GNU => Some(Self::LinuxX64Gnu),
            TargetTriple::AARCH64_UNKNOWN_LINUX_GNU => Some(Self::LinuxArm64Gnu),
            TargetTriple::X86_64_UNKNOWN_LINUX_MUSL => Some(Self::LinuxX64Musl),
            TargetTriple::AARCH64_UNKNOWN_LINUX_MUSL => Some(Self::LinuxArm64Musl),
            _ => None,
        }
    }

    /// Canonical Rust [`TargetTriple`] represented by this slug.
    #[must_use]
    pub const fn target_triple(self) -> TargetTriple {
        match self {
            Self::WindowsX64 => TargetTriple::X86_64_PC_WINDOWS_MSVC,
            Self::WindowsX64Gnu => TargetTriple::X86_64_PC_WINDOWS_GNU,
            Self::WindowsArm64 => TargetTriple::AARCH64_PC_WINDOWS_MSVC,
            Self::DarwinX64 => TargetTriple::X86_64_APPLE_DARWIN,
            Self::DarwinArm64 => TargetTriple::AARCH64_APPLE_DARWIN,
            Self::LinuxX64Gnu => TargetTriple::X86_64_UNKNOWN_LINUX_GNU,
            Self::LinuxArm64Gnu => TargetTriple::AARCH64_UNKNOWN_LINUX_GNU,
            Self::LinuxX64Musl => TargetTriple::X86_64_UNKNOWN_LINUX_MUSL,
            Self::LinuxArm64Musl => TargetTriple::AARCH64_UNKNOWN_LINUX_MUSL,
        }
    }
}

impl fmt::Display for CatalogueSlug {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

const ALL_NINE_TARGETS: &[TargetTriple] = &[
    TargetTriple::X86_64_PC_WINDOWS_MSVC,
    TargetTriple::X86_64_PC_WINDOWS_GNU,
    TargetTriple::AARCH64_PC_WINDOWS_MSVC,
    TargetTriple::X86_64_APPLE_DARWIN,
    TargetTriple::AARCH64_APPLE_DARWIN,
    TargetTriple::X86_64_UNKNOWN_LINUX_GNU,
    TargetTriple::AARCH64_UNKNOWN_LINUX_GNU,
    TargetTriple::X86_64_UNKNOWN_LINUX_MUSL,
    TargetTriple::AARCH64_UNKNOWN_LINUX_MUSL,
];

const PYTHON_EIGHT_TARGETS: &[TargetTriple] = &[
    TargetTriple::X86_64_PC_WINDOWS_MSVC,
    TargetTriple::AARCH64_PC_WINDOWS_MSVC,
    TargetTriple::X86_64_APPLE_DARWIN,
    TargetTriple::AARCH64_APPLE_DARWIN,
    TargetTriple::X86_64_UNKNOWN_LINUX_GNU,
    TargetTriple::AARCH64_UNKNOWN_LINUX_GNU,
    TargetTriple::X86_64_UNKNOWN_LINUX_MUSL,
    TargetTriple::AARCH64_UNKNOWN_LINUX_MUSL,
];

const GLIBC_AND_NATIVE_SIX_HOSTS: &[TargetTriple] = &[
    TargetTriple::X86_64_PC_WINDOWS_MSVC,
    TargetTriple::AARCH64_PC_WINDOWS_MSVC,
    TargetTriple::X86_64_APPLE_DARWIN,
    TargetTriple::AARCH64_APPLE_DARWIN,
    TargetTriple::X86_64_UNKNOWN_LINUX_GNU,
    TargetTriple::AARCH64_UNKNOWN_LINUX_GNU,
];

const LINUX_GNU_TWO_TARGETS: &[TargetTriple] = &[
    TargetTriple::X86_64_UNKNOWN_LINUX_GNU,
    TargetTriple::AARCH64_UNKNOWN_LINUX_GNU,
];

const LINUX_MUSL_TWO_TARGETS: &[TargetTriple] = &[
    TargetTriple::X86_64_UNKNOWN_LINUX_MUSL,
    TargetTriple::AARCH64_UNKNOWN_LINUX_MUSL,
];

const WINDOWS_MSVC_TWO_TARGETS: &[TargetTriple] = &[
    TargetTriple::X86_64_PC_WINDOWS_MSVC,
    TargetTriple::AARCH64_PC_WINDOWS_MSVC,
];

const WINDOWS_X64_MSVC_ONLY: &[TargetTriple] = &[TargetTriple::X86_64_PC_WINDOWS_MSVC];
const WINDOWS_X64_GNU_ONLY: &[TargetTriple] = &[TargetTriple::X86_64_PC_WINDOWS_GNU];
const LINUX_X64_GNU_ONLY: &[TargetTriple] = &[TargetTriple::X86_64_UNKNOWN_LINUX_GNU];

/// Closed enum of every catalogue-backed syslib and host-tool bundle fetched
/// through `syslib_common`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum SyslibKind {
    Bzip2,
    Mimalloc,
    Lzma,
    ZlibNg,
    Zstd,
    OpenSsl,
    Sqlite,
    Libuuid,
    Alsa,
    Xcb,
    Python,
    Nodelib,
    Cmake,
    Ninja,
    Uv,
    LlvmTools,
    Msvc,
    LlvmHostLibs,
    MingwW64Gcc,
    MingwW64Sysroot,
    MingwW64Cross,
    GnuLinuxToolchain,
    MuslLinuxToolchain,
    CompilerRt,
    Widl,
    LibdmgHfsplus,
}

impl SyslibKind {
    /// Every registered [`SyslibKind`].
    pub const ALL: [Self; 26] = [
        Self::Bzip2,
        Self::Mimalloc,
        Self::Lzma,
        Self::ZlibNg,
        Self::Zstd,
        Self::OpenSsl,
        Self::Sqlite,
        Self::Libuuid,
        Self::Alsa,
        Self::Xcb,
        Self::Python,
        Self::Nodelib,
        Self::Cmake,
        Self::Ninja,
        Self::Uv,
        Self::LlvmTools,
        Self::Msvc,
        Self::LlvmHostLibs,
        Self::MingwW64Gcc,
        Self::MingwW64Sysroot,
        Self::MingwW64Cross,
        Self::GnuLinuxToolchain,
        Self::MuslLinuxToolchain,
        Self::CompilerRt,
        Self::Widl,
        Self::LibdmgHfsplus,
    ];

    /// Catalogue directory / library name segment.
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Bzip2 => "bzip2",
            Self::Mimalloc => "mimalloc",
            Self::Lzma => "lzma",
            Self::ZlibNg => "zlib-ng",
            Self::Zstd => "zstd",
            Self::OpenSsl => "openssl",
            Self::Sqlite => "sqlite",
            Self::Libuuid => "libuuid",
            Self::Alsa => "alsa",
            Self::Xcb => "xcb",
            Self::Python => "python",
            Self::Nodelib => "nodelib",
            Self::Cmake => "cmake",
            Self::Ninja => "ninja",
            Self::Uv => "uv",
            Self::LlvmTools => "llvm-tools",
            Self::Msvc => "msvc",
            Self::LlvmHostLibs => "llvm-host-libs",
            Self::MingwW64Gcc => "mingw-w64-gcc",
            Self::MingwW64Sysroot => "mingw-w64-sysroot",
            Self::MingwW64Cross => "mingw-w64-cross",
            Self::GnuLinuxToolchain => "gnu-linux-toolchain",
            Self::MuslLinuxToolchain => "musl-linux-toolchain",
            Self::CompilerRt => "compiler-rt",
            Self::Widl => "widl",
            Self::LibdmgHfsplus => "libdmg-hfsplus",
        }
    }

    /// Parse a catalogue library name segment into [`SyslibKind`].
    #[must_use]
    pub fn parse(raw: &str) -> Option<Self> {
        match raw {
            "bzip2" => Some(Self::Bzip2),
            "mimalloc" => Some(Self::Mimalloc),
            "lzma" => Some(Self::Lzma),
            "zlib-ng" => Some(Self::ZlibNg),
            "zstd" => Some(Self::Zstd),
            "openssl" => Some(Self::OpenSsl),
            "sqlite" => Some(Self::Sqlite),
            "libuuid" => Some(Self::Libuuid),
            "alsa" => Some(Self::Alsa),
            "xcb" => Some(Self::Xcb),
            "python" => Some(Self::Python),
            "nodelib" => Some(Self::Nodelib),
            "cmake" => Some(Self::Cmake),
            "ninja" => Some(Self::Ninja),
            "uv" => Some(Self::Uv),
            "llvm-tools" => Some(Self::LlvmTools),
            "msvc" => Some(Self::Msvc),
            "llvm-host-libs" => Some(Self::LlvmHostLibs),
            "mingw-w64-gcc" => Some(Self::MingwW64Gcc),
            "mingw-w64-sysroot" => Some(Self::MingwW64Sysroot),
            "mingw-w64-cross" => Some(Self::MingwW64Cross),
            "gnu-linux-toolchain" => Some(Self::GnuLinuxToolchain),
            "musl-linux-toolchain" => Some(Self::MuslLinuxToolchain),
            "compiler-rt" => Some(Self::CompilerRt),
            "widl" => Some(Self::Widl),
            "libdmg-hfsplus" => Some(Self::LibdmgHfsplus),
            _ => None,
        }
    }

    /// Whether this bundle seals its `.complete` marker with a full SHA-256
    /// directory inventory (replaces raw `lib == "gnu-linux-toolchain"` checks).
    #[must_use]
    pub const fn uses_inventory_seal(self) -> bool {
        matches!(self, Self::GnuLinuxToolchain)
    }

    /// Canonical Rust target/host triples supported by this bundle.
    #[must_use]
    pub const fn supported_targets(self) -> &'static [TargetTriple] {
        match self {
            Self::Bzip2
            | Self::Mimalloc
            | Self::Lzma
            | Self::ZlibNg
            | Self::Zstd
            | Self::OpenSsl
            | Self::Sqlite
            | Self::Uv => ALL_NINE_TARGETS,
            Self::Python => PYTHON_EIGHT_TARGETS,
            Self::Cmake | Self::Ninja => GLIBC_AND_NATIVE_SIX_HOSTS,
            Self::Libuuid
            | Self::Alsa
            | Self::Xcb
            | Self::LlvmHostLibs
            | Self::GnuLinuxToolchain => LINUX_GNU_TWO_TARGETS,
            Self::MuslLinuxToolchain => LINUX_MUSL_TWO_TARGETS,
            Self::Nodelib => WINDOWS_MSVC_TWO_TARGETS,
            Self::Msvc | Self::CompilerRt => WINDOWS_X64_MSVC_ONLY,
            Self::MingwW64Gcc | Self::MingwW64Sysroot => WINDOWS_X64_GNU_ONLY,
            Self::LlvmTools | Self::MingwW64Cross | Self::Widl | Self::LibdmgHfsplus => {
                LINUX_X64_GNU_ONLY
            }
        }
    }

    /// Resolve the [`CatalogueSlug`] for a typed [`TargetTriple`].
    #[must_use]
    pub fn slug_for_target(self, target: TargetTriple) -> Option<CatalogueSlug> {
        if !self.supported_targets().contains(&target) {
            return None;
        }
        // Upstream `uv` ships a single `windows-x64` host binary for both MSVC
        // and GNU Windows hosts.
        if matches!(self, Self::Uv) && target == TargetTriple::X86_64_PC_WINDOWS_GNU {
            return Some(CatalogueSlug::WindowsX64);
        }
        CatalogueSlug::for_target(target)
    }

    /// Parse a target/host triple string at the edge and look up its
    /// [`CatalogueSlug`].
    #[must_use]
    pub fn slug_for_triple(self, triple: &str) -> Option<CatalogueSlug> {
        let target = TargetTriple::from_triple(triple).ok()?;
        // Reject non-canonical forms like glibc-floored triples if they do not
        // equal the canonical spelling.
        if target.as_str() != triple {
            return None;
        }
        self.slug_for_target(target)
    }

    /// Build a consistent [`SoldrError::UnsupportedPlatform`] naming this
    /// bundle's supported triples.
    #[must_use]
    pub fn unsupported_platform_error(self, role: &str, triple: &str) -> SoldrError {
        let supported: Vec<&'static str> = self
            .supported_targets()
            .iter()
            .copied()
            .map(TargetTriple::as_str)
            .collect();
        SoldrError::UnsupportedPlatform(format!(
            "no {} recipe for {role} {triple}; supported: {supported:?}",
            self.as_str()
        ))
    }
}

impl fmt::Display for SyslibKind {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

/// Typed address of one `soldr-toolchain` archive bundle
/// (`<kind>/<version>/<slug>/bundle.tar.zst`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct CatalogueBundle<'a> {
    pub kind: SyslibKind,
    pub version: &'a str,
    pub slug: CatalogueSlug,
}

impl<'a> CatalogueBundle<'a> {
    #[must_use]
    pub const fn new(kind: SyslibKind, version: &'a str, slug: CatalogueSlug) -> Self {
        Self {
            kind,
            version,
            slug,
        }
    }

    /// Immutable catalogue `source_path` (`<lib>/<version>/<slug>/bundle.tar.zst`).
    #[must_use]
    pub fn source_path(self) -> String {
        format!(
            "{}/{}/{}/bundle.tar.zst",
            self.kind.as_str(),
            self.version,
            self.slug.as_str()
        )
    }

    /// Install directory relative to `<soldr_root>` (`bin/syslib/<lib>/<version>/<slug>`).
    #[must_use]
    pub fn install_rel_path(self) -> String {
        format!(
            "bin/syslib/{}/{}/{}",
            self.kind.as_str(),
            self.version,
            self.slug.as_str()
        )
    }

    /// Canonical legacy assets-branch URL for this bundle.
    #[must_use]
    pub fn asset_url(self) -> String {
        asset_url_for(self.kind.as_str(), self.version, self.slug.as_str())
    }
}

/// Coordinates of a non-archive metadata asset in the `soldr-toolchain`
/// catalogue (`(owner, repo, tag, asset)`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct CatalogueAssetCoords {
    pub owner: &'static str,
    pub repo: &'static str,
    pub tag: &'static str,
    pub asset: &'static str,
}

/// Closed registry of non-archive metadata assets fetched from the
/// `soldr-toolchain` catalogue (replaces raw 4-string tuples).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum CatalogueAsset {
    /// Rust stable-train -> dated Dylint nightly map (`rust-nightly-versions.v1.json`).
    RustNightlyVersions,
    /// Fleet floating toolchain channel manifest (`toolchain-channels.v1.json`).
    ToolchainChannels,
}

impl CatalogueAsset {
    /// Every registered non-archive [`CatalogueAsset`].
    pub const ALL: [Self; 2] = [Self::RustNightlyVersions, Self::ToolchainChannels];

    /// Primary catalogue coordinates for this asset.
    #[must_use]
    pub const fn coords(self) -> CatalogueAssetCoords {
        match self {
            Self::RustNightlyVersions => CatalogueAssetCoords {
                owner: "zackees",
                repo: "soldr-toolchain",
                tag: "assets",
                asset: "rust-nightly-versions.v1.json",
            },
            Self::ToolchainChannels => CatalogueAssetCoords {
                owner: "forge-ci",
                repo: "soldr-toolchain",
                tag: "assets",
                asset: "toolchain-channels.v1.json",
            },
        }
    }

    /// Ordered candidate coordinates (primary + legacy owner fallback).
    #[must_use]
    pub const fn candidate_coords(self) -> &'static [CatalogueAssetCoords] {
        match self {
            Self::RustNightlyVersions => &[CatalogueAssetCoords {
                owner: "zackees",
                repo: "soldr-toolchain",
                tag: "assets",
                asset: "rust-nightly-versions.v1.json",
            }],
            Self::ToolchainChannels => &[
                CatalogueAssetCoords {
                    owner: "forge-ci",
                    repo: "soldr-toolchain",
                    tag: "assets",
                    asset: "toolchain-channels.v1.json",
                },
                CatalogueAssetCoords {
                    owner: "zackees",
                    repo: "soldr-toolchain",
                    tag: "assets",
                    asset: "toolchain-channels.v1.json",
                },
            ],
        }
    }
}

/// Build the canonical assets-branch URL for a `(lib, version, slug)`
/// tuple. Mirrors the layout `forge_to_catalogue.py` writes:
///
/// ```text
/// https://media.githubusercontent.com/media/zackees/soldr-toolchain/
///   assets/<lib>/<version>/<slug>/bundle.tar.zst
/// ```
pub fn asset_url_for(lib: &str, version: &str, slug: &str) -> String {
    let origin = soldr_core::core::EnvKey::SoldrSyslibAssetOrigin
        .var()
        .ok()
        .filter(|value| !value.trim().is_empty())
        .unwrap_or_else(|| DEFAULT_SYSLIB_ASSET_ORIGIN.to_string());
    format!(
        "{}/{lib}/{version}/{slug}/bundle.tar.zst",
        origin.trim_end_matches('/')
    )
}

// Archive mtimes do not reflect use. Track the complete package layout,
// including symlinks, so a surviving sentinel cannot hide a missing member.
fn package_inventory(package: &Path) -> io::Result<String> {
    fn add_field(hash: &mut Sha256Hasher, bytes: &[u8]) {
        hash.update((bytes.len() as u64).to_le_bytes());
        hash.update(bytes);
    }

    fn visit(dir: &Path, hash: &mut Sha256Hasher) -> io::Result<()> {
        let mut entries = fs::read_dir(dir)?.collect::<io::Result<Vec<_>>>()?;
        entries.sort_unstable_by_key(fs::DirEntry::file_name);
        for entry in entries {
            let path = entry.path();
            let info = fs::symlink_metadata(&path)?;
            let kind = info.file_type();
            add_field(hash, entry.file_name().as_encoded_bytes());
            if kind.is_symlink() {
                hash.update(b"l");
                add_field(hash, fs::read_link(&path)?.as_os_str().as_encoded_bytes());
            } else if kind.is_dir() {
                hash.update(b"d");
                visit(&path, hash)?;
            } else if kind.is_file() {
                hash.update(b"f");
                hash.update(info.len().to_le_bytes());
            } else {
                return Err(io::Error::other("unsupported syslib package entry"));
            }
        }
        add_field(hash, b"");
        Ok(())
    }

    if !fs::symlink_metadata(package)?.is_dir() {
        return Err(io::Error::other("syslib package is not a directory"));
    }
    let mut hash = Sha256Hasher::new();
    visit(package, &mut hash)?;
    Ok(format!(
        "syslib-inventory-v1 {}\n",
        hash.finalize().to_hex()
    ))
}

/// Record the inventory of a verified GNU/Linux package before publication.
pub fn seal_gnu_linux_bundle(root: &Path) -> io::Result<()> {
    fs::write(
        root.join(BUNDLE_STAMP),
        package_inventory(&root.join("package"))?,
    )
}

fn bundle_hit(uses_inventory_seal: bool, package: &Path, stamp: &Path) -> bool {
    if !uses_inventory_seal {
        return stamp.is_file() && package.is_dir();
    }
    fs::read_to_string(stamp).is_ok_and(|manifest| {
        manifest.starts_with("syslib-inventory-v1 ")
            && package_inventory(package).is_ok_and(|actual| actual == manifest)
    })
}

/// Materialize a typed [`CatalogueBundle`] on disk and return its `package/`
/// sysroot root.
pub async fn ensure_bundle(
    paths: &SoldrPaths,
    bundle: CatalogueBundle<'_>,
) -> Result<PathBuf, SoldrError> {
    ensure_syslib_bundle_inner(
        paths,
        bundle.kind.as_str(),
        bundle.version,
        bundle.slug.as_str(),
        bundle.kind.uses_inventory_seal(),
    )
    .await
}

/// Typed [`ensure_bundle`] returning a [`crate::core::NormalizedPath`].
pub async fn ensure_bundle_normalized(
    paths: &SoldrPaths,
    bundle: CatalogueBundle<'_>,
) -> Result<crate::core::NormalizedPath, SoldrError> {
    ensure_bundle(paths, bundle)
        .await
        .map(crate::core::NormalizedPath::from)
}

/// Materialize a syslib bundle on disk and return the sysroot root.
///
/// Compatibility wrapper over [`ensure_bundle`] that classifies `lib` through
/// [`SyslibKind::parse`] to determine sealing semantics.
pub async fn ensure_syslib_bundle(
    paths: &SoldrPaths,
    lib: &str,
    version: &str,
    slug: &str,
) -> Result<PathBuf, SoldrError> {
    let uses_inventory_seal = SyslibKind::parse(lib).is_some_and(SyslibKind::uses_inventory_seal);
    ensure_syslib_bundle_inner(paths, lib, version, slug, uses_inventory_seal).await
}

async fn ensure_syslib_bundle_inner(
    paths: &SoldrPaths,
    lib: &str,
    version: &str,
    slug: &str,
    uses_inventory_seal: bool,
) -> Result<PathBuf, SoldrError> {
    let install_root = paths.bin.join("syslib").join(lib).join(version).join(slug);
    // soldr#4319: a complete stamped bundle in the read-only lower is served
    // in place without touching locks, writable dirs, or the catalogue.
    for lower_root in super::toolchain_lower::bin_candidates(paths, &install_root) {
        let lower_sysroot = lower_root.join("package");
        let lower_stamp = lower_root.join(BUNDLE_STAMP);
        if bundle_hit(uses_inventory_seal, &lower_sysroot, &lower_stamp) {
            return Ok(lower_sysroot);
        }
    }
    super::toolchain_lower::record_lower_miss(paths, lib, version, &install_root);
    paths.ensure_dirs()?;
    let url = asset_url_for(lib, version, slug);

    let sysroot = install_root.join("package");
    let stamp = install_root.join(BUNDLE_STAMP);

    if bundle_hit(uses_inventory_seal, &sysroot, &stamp) {
        return Ok(sysroot);
    }

    let _install_lock = acquire_install_lock(
        &paths.bin.join("syslib"),
        &format!("{lib}-{version}-{slug}"),
    )?;
    if bundle_hit(uses_inventory_seal, &sysroot, &stamp) {
        return Ok(sysroot);
    }

    let source_path = format!("{lib}/{version}/{slug}/bundle.tar.zst");
    let entry = match catalogue_entry_for_source_path(&source_path, &url).await {
        Some(entry) => entry,
        None => {
            return Err(SoldrError::Catalogue {
                message: missing_catalogue_entry_message(
                    lib,
                    version,
                    slug,
                    &url,
                    manifest_lookup::get_or_fetch().await.entries.is_empty(),
                ),
            });
        }
    };
    let resolved_url = manifest_lookup::resolved_download_label(&entry);

    if !crate::core::quiet::diagnostics_suppressed() {
        eprintln!("soldr: fetching syslib {lib}/{version}/{slug} from {resolved_url}...");
    }

    let install_parent = install_root
        .parent()
        .ok_or_else(|| SoldrError::Archive("syslib install path has no parent".into()))?;
    ensure_writable_dir_under(&paths.bin, install_parent)?;
    let staging =
        kernal_api::fs::TemporaryDirectory::in_directory(install_parent, staging_dir_prefix())?;
    super::extract_cache::catalogue(
        paths,
        &entry,
        "syslib-tar-zst/1",
        super::extract_cache::tar_options(),
        staging.path(),
        |archive, tree| extract_tar_zst(std::fs::File::open(archive)?, tree),
    )
    .await?;

    let staged_sysroot = staging.path().join("package");
    if !staged_sysroot.is_dir() {
        return Err(SoldrError::Archive(format!(
            "syslib extract for {lib}/{version}/{slug} did not produce expected \
             package/ directory (forge artifact layout drift?)"
        )));
    }

    if uses_inventory_seal {
        seal_gnu_linux_bundle(staging.path())?;
    } else {
        fs::write(
            staging.path().join(BUNDLE_STAMP),
            format!("{lib} {version} {slug}"),
        )?;
    }
    match super::archive::promote_staged_tool_dir(staging.path(), &install_root) {
        Ok(()) => {
            let _ = staging.persist();
        }
        Err(SoldrError::Io(ref err))
            if matches!(
                err.kind(),
                io::ErrorKind::AlreadyExists | io::ErrorKind::DirectoryNotEmpty
            ) && bundle_hit(uses_inventory_seal, &sysroot, &stamp) => {}
        Err(err) => return Err(err),
    }
    if !crate::core::quiet::diagnostics_suppressed() {
        eprintln!("soldr: extracted syslib to {}", sysroot.display());
    }
    Ok(sysroot)
}

/// Staging directory prefix inside `install_parent` (`.../syslib/<lib>/<version>`).
pub(crate) fn staging_dir_prefix() -> &'static str {
    ".staging-"
}

/// Ensure `dir` exists as a writable directory, healing any stale dangling
/// symlink or non-directory entry that would cause `create_dir_all` to fail
/// with `EEXIST` (`os error 17`, soldr#5476).
pub(crate) fn ensure_writable_dir_under(boundary: &Path, dir: &Path) -> Result<(), SoldrError> {
    const MAX_ATTEMPTS: usize = 4;
    let mut last_err: Option<io::Error> = None;

    for _ in 0..MAX_ATTEMPTS {
        match fs::create_dir_all(dir) {
            Ok(()) => return Ok(()),
            Err(err) if err.kind() == io::ErrorKind::AlreadyExists => {
                if dir.is_dir() {
                    return Ok(());
                }
                let healed = heal_blocking_non_dir_component(boundary, dir)?;
                last_err = Some(err);
                if !healed {
                    std::thread::yield_now();
                }
            }
            Err(err) => return Err(err.into()),
        }
    }

    if dir.is_dir() {
        return Ok(());
    }
    Err(last_err
        .unwrap_or_else(|| io::Error::new(io::ErrorKind::AlreadyExists, "path already exists"))
        .into())
}

/// Convenience wrapper for [`ensure_writable_dir_under`] bounded to `dir`'s
/// parent directory (or `dir` itself when it has no parent).
pub(crate) fn ensure_writable_dir(dir: &Path) -> Result<(), SoldrError> {
    let boundary = dir.parent().unwrap_or(dir);
    ensure_writable_dir_under(boundary, dir)
}

fn heal_blocking_non_dir_component(boundary: &Path, dir: &Path) -> io::Result<bool> {
    let mut candidates: Vec<PathBuf> = Vec::new();
    if let Ok(rel) = dir.strip_prefix(boundary) {
        let mut cur = boundary.to_path_buf();
        candidates.push(cur.clone());
        for component in rel.components() {
            cur.push(component);
            candidates.push(cur.clone());
        }
    } else {
        candidates.push(dir.to_path_buf());
    }

    let mut healed = false;
    for path in candidates {
        if path.is_dir() {
            continue;
        }
        match fs::symlink_metadata(&path) {
            Ok(meta) if crate::platform::fs::links::is_link_or_reparse(&meta) => {
                crate::platform::fs::links::remove_if_exists(&path)?;
                healed = true;
            }
            Ok(meta) if !meta.is_dir() => match fs::remove_file(&path) {
                Ok(()) => healed = true,
                Err(err) if err.kind() == io::ErrorKind::NotFound => healed = true,
                Err(err) => return Err(err),
            },
            Ok(_) => {}
            Err(err) if err.kind() == io::ErrorKind::NotFound => break,
            Err(err) => return Err(err),
        }
    }
    Ok(healed)
}

/// Acquire a **blocking** exclusive cross-process lock for an install
/// keyed by `key`, creating `lock_dir` if needed.
pub fn acquire_install_lock(lock_dir: &Path, key: &str) -> Result<std::fs::File, SoldrError> {
    ensure_writable_dir(lock_dir)?;
    let lock_path = lock_dir.join(format!(".{key}.lock"));
    let file = std::fs::OpenOptions::new()
        .read(true)
        .write(true)
        .create(true)
        .truncate(false)
        .open(&lock_path)?;
    crate::platform::wait::lock_exclusive_announced(
        &file,
        crate::platform::wait::LONG_LOCK,
        &format!("the {key} install lock"),
    )?;
    Ok(file)
}

async fn catalogue_entry_for_source_path(
    source_path: &str,
    legacy_url: &str,
) -> Option<manifest_lookup::ManifestEntry> {
    let index = manifest_lookup::get_or_fetch().await;
    index
        .entries
        .iter()
        .find(|entry| {
            entry.source_path.as_deref() == Some(source_path)
                || entry.matches_legacy_url(legacy_url)
        })
        .cloned()
}

fn missing_catalogue_entry_message(
    lib: &str,
    version: &str,
    slug: &str,
    url: &str,
    catalogue_empty: bool,
) -> String {
    if catalogue_empty {
        format!(
            "syslib bundle for {lib}/{version}/{slug} cannot be resolved because the \
             soldr-toolchain catalogue is empty -- it failed to load earlier in this \
             run (see the warning above). This is a fetch failure, not a missing \
             asset. Expected URL: {url}"
        )
    } else {
        format!(
            "syslib bundle for {lib}/{version}/{slug} not yet ingested into the \
             soldr-toolchain catalogue. Expected URL: {url}\n\
             Track: https://github.com/zackees/soldr/issues/1064"
        )
    }
}

pub(super) fn extract_tar_zst<R: std::io::Read>(reader: R, dest: &Path) -> Result<(), SoldrError> {
    let zst = streaming::ZstdDecoder::new(reader)
        .map_err(|e| SoldrError::Archive(format!("zstd decoder init: {e}")))?;
    let mut archive = streaming::TarArchive::new(zst);
    super::tar_extract::unpack_tar(&mut archive, dest)
}

#[cfg(test)]
#[path = "syslib_common_tests.rs"]
mod tests;
