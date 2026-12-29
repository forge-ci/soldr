//! Auto-bootstrap the Apple macOS SDK for `*-apple-darwin`
//! cross-compiles.
//!
//! Resolution order:
//!   1. `SDKROOT` pointing at an existing directory.
//!   2. `xcrun --show-sdk-path` on macOS hosts with Xcode installed.
//!   3. A managed SDK row from the soldr-toolchain catalogue, selected
//!      by typed `(AppleSdkVersion, AppleSdkShape)` and sha256-verified
//!      before extraction.

use crate::fetch::host_contract::BUNDLE_STAMP;
use kernal_api::archive::streaming;
use std::fmt;
use std::path::{Path, PathBuf};
use std::time::{SystemTime, UNIX_EPOCH};

use crate::core::{SoldrError, SoldrPaths};

use super::manifest_lookup;
use super::tar_extract::unpack_tar_filtered;

/// Closed enum of Apple macOS SDK versions published in the `soldr-toolchain`
/// catalogue (soldr#5499). Encodes all legacy `11.3` vs modern `13.3+` layout
/// differences directly on the enum rather than scattered `version == "11.3"`
/// string checks.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum AppleSdkVersion {
    V11_3,
    V13_3,
    V14_5,
    V15_2,
    V26_5,
}

impl AppleSdkVersion {
    /// Default managed macOS SDK version when `SOLDR_APPLE_SDK_VERSION` is unset.
    pub const DEFAULT: Self = Self::V14_5;

    /// Every supported macOS SDK version in the toolchain catalogue.
    pub const ALL: [Self; 5] = [
        Self::V11_3,
        Self::V13_3,
        Self::V14_5,
        Self::V15_2,
        Self::V26_5,
    ];

    /// Canonical version string (e.g. `"14.5"`).
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::V11_3 => "11.3",
            Self::V13_3 => "13.3",
            Self::V14_5 => "14.5",
            Self::V15_2 => "15.2",
            Self::V26_5 => "26.5",
        }
    }

    /// Parse a supported macOS SDK version string at the config/env boundary.
    #[must_use]
    pub fn parse(raw: &str) -> Option<Self> {
        match raw.trim() {
            "11.3" => Some(Self::V11_3),
            "13.3" => Some(Self::V13_3),
            "14.5" => Some(Self::V14_5),
            "15.2" => Some(Self::V15_2),
            "26.5" => Some(Self::V26_5),
            _ => None,
        }
    }

    /// Whether this historical SDK row only ships `darwin-universal2` (no
    /// per-arch thin rows) when shape selection is `auto`.
    #[must_use]
    pub const fn is_universal_only_in_auto(self) -> bool {
        matches!(self, Self::V11_3)
    }

    /// Archive filename in the catalogue (`sdk.tar.zstd` for historical 11.3,
    /// `sdk.tar.zst` for modern rows).
    #[must_use]
    pub const fn archive_name(self) -> &'static str {
        match self {
            Self::V11_3 => "sdk.tar.zstd",
            Self::V13_3 | Self::V14_5 | Self::V15_2 | Self::V26_5 => "sdk.tar.zst",
        }
    }

    /// Catalogue version path segment (`MacOSX11.3` for historical 11.3, bare
    /// version string for modern rows).
    #[must_use]
    pub const fn catalogue_version_segment(self) -> &'static str {
        match self {
            Self::V11_3 => "MacOSX11.3",
            Self::V13_3 | Self::V14_5 | Self::V15_2 | Self::V26_5 => self.as_str(),
        }
    }

    /// Expected extracted SDK directory basename (e.g. `MacOSX14.5.sdk`).
    #[must_use]
    pub fn sdk_dirname(self) -> String {
        format!("MacOSX{}.sdk", self.as_str())
    }

    /// Automatic packaging shape for `target_triple` under this SDK version.
    #[must_use]
    pub fn auto_shape_for_target(self, target_triple: Option<&str>) -> AppleSdkShape {
        if self.is_universal_only_in_auto() {
            AppleSdkShape::Universal2
        } else {
            auto_shape_for_target(target_triple)
        }
    }

    /// Catalogue `source_path` for `(self, shape)`.
    #[must_use]
    pub fn source_path(self, shape: AppleSdkShape) -> String {
        format!(
            "apple-sdk/{}/{}/{}",
            self.catalogue_version_segment(),
            shape.catalogue_slug(),
            self.archive_name()
        )
    }

    /// Canonical legacy assets-branch URL for `(self, shape)`.
    #[must_use]
    pub fn asset_url(self, shape: AppleSdkShape) -> String {
        format!(
            "https://media.githubusercontent.com/media/zackees/soldr-toolchain/assets/{}",
            self.source_path(shape)
        )
    }
}

impl fmt::Display for AppleSdkVersion {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

/// Pinned macOS SDK version used when the caller does not set
/// `SOLDR_APPLE_SDK_VERSION`.
pub const MANAGED_APPLE_SDK_VERSION: &str = AppleSdkVersion::DEFAULT.as_str();

/// Directory basename expected inside the default SDK tarball.
pub const MANAGED_APPLE_SDK_DIRNAME: &str = "MacOSX14.5.sdk";

/// Compatibility constant for code/tests that check the managed SDK URL shape.
pub const MANAGED_APPLE_SDK_URL: &str =
    "https://media.githubusercontent.com/media/zackees/soldr-toolchain/assets/apple-sdk/14.5/darwin-universal2/sdk.tar.zst";

/// Compatibility sha for [`MANAGED_APPLE_SDK_URL`]. Runtime fetches use
/// the matching sha from `catalogue.v1.json`.
pub const MANAGED_APPLE_SDK_SHA256: &str =
    "6f9dec0ac082309c4a2ee25733c2c40324f5d059e89b1e073db53462d62d2ff4";

const APPLE_SDK_EXTRACTION_FORMAT: &str = "apple-sdk-extract-v2";

/// Env var that pins the Apple SDK version soldr fetches.
pub const APPLE_SDK_VERSION_ENV_VAR: &str = "SOLDR_APPLE_SDK_VERSION";

/// Env var that pins the Apple SDK shape.
pub const APPLE_SDK_SHAPE_ENV_VAR: &str = "SOLDR_APPLE_SDK_SHAPE";

/// Versions soldr knows how to request from the toolchain catalogue.
pub const SUPPORTED_APPLE_SDK_VERSIONS: &[&str] = &["11.3", "13.3", "14.5", "15.2", "26.5"];

/// Apple SDK packaging shapes a consumer can ask for.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum AppleSdkShape {
    /// `darwin-universal2` - fat artifact carrying both macOS slices.
    Universal2,
    /// `darwin-x86_64` - lipo-thinned to x86_64 only.
    ThinX86_64,
    /// `darwin-aarch64` - lipo-thinned to arm64 only.
    ThinAArch64,
}

impl AppleSdkShape {
    /// Catalogue-path slug matching the soldr-toolchain layout:
    /// `apple-sdk/<version>/<slug>/sdk.tar.zst`.
    #[must_use]
    pub const fn catalogue_slug(self) -> &'static str {
        match self {
            AppleSdkShape::Universal2 => "darwin-universal2",
            AppleSdkShape::ThinX86_64 => "darwin-x86_64",
            AppleSdkShape::ThinAArch64 => "darwin-aarch64",
        }
    }
}

/// Concrete managed SDK row soldr will fetch.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct AppleSdkSelection {
    pub version: AppleSdkVersion,
    pub shape: AppleSdkShape,
}

enum ShapeEnv {
    Auto,
    Explicit(AppleSdkShape),
}

fn parse_shape_env() -> ShapeEnv {
    let Ok(value) = soldr_core::core::EnvKey::SoldrAppleSdkShape.var() else {
        return ShapeEnv::Auto;
    };
    match value.trim().to_ascii_lowercase().as_str() {
        "universal2" => ShapeEnv::Explicit(AppleSdkShape::Universal2),
        "thin-x86_64" | "thin_x86_64" => ShapeEnv::Explicit(AppleSdkShape::ThinX86_64),
        "thin-aarch64" | "thin_aarch64" => ShapeEnv::Explicit(AppleSdkShape::ThinAArch64),
        "auto" | "" => ShapeEnv::Auto,
        other => {
            eprintln!(
                "soldr: warning: {APPLE_SDK_SHAPE_ENV_VAR}={other:?} not recognized; \
                 falling back to auto."
            );
            ShapeEnv::Auto
        }
    }
}

fn auto_shape_for_target(target_triple: Option<&str>) -> AppleSdkShape {
    let Some(triple) = target_triple else {
        return AppleSdkShape::Universal2;
    };
    match crate::core::TargetTriple::from_triple(triple) {
        Ok(crate::core::TargetTriple::X86_64_APPLE_DARWIN) => AppleSdkShape::ThinX86_64,
        Ok(crate::core::TargetTriple::AARCH64_APPLE_DARWIN) => AppleSdkShape::ThinAArch64,
        _ => AppleSdkShape::Universal2,
    }
}

/// Resolve the Apple SDK shape soldr should fetch for `target`.
/// Precedence: `SOLDR_APPLE_SDK_SHAPE` > target-derived auto.
pub fn resolve_apple_sdk_shape(target_triple: Option<&str>) -> AppleSdkShape {
    match parse_shape_env() {
        ShapeEnv::Explicit(shape) => shape,
        ShapeEnv::Auto => auto_shape_for_target(target_triple),
    }
}

/// Resolve the typed [`AppleSdkVersion`] soldr should fetch.
pub fn resolve_apple_sdk_version() -> AppleSdkVersion {
    if let Ok(value) = soldr_core::core::EnvKey::SoldrAppleSdkVersion.var() {
        let trimmed = value.trim();
        if !trimmed.is_empty() {
            if let Some(version) = AppleSdkVersion::parse(trimmed) {
                return version;
            }
            eprintln!(
                "soldr: warning: {APPLE_SDK_VERSION_ENV_VAR}={trimmed:?} not in supported set \
                 {SUPPORTED_APPLE_SDK_VERSIONS:?}; falling back to {MANAGED_APPLE_SDK_VERSION}."
            );
        }
    }
    AppleSdkVersion::DEFAULT
}

/// Resolve the SDK row soldr should fetch for `target`.
pub fn resolve_apple_sdk_selection(target_triple: Option<&str>) -> AppleSdkSelection {
    let version = resolve_apple_sdk_version();
    let shape = match parse_shape_env() {
        ShapeEnv::Explicit(shape) => shape,
        ShapeEnv::Auto => version.auto_shape_for_target(target_triple),
    };
    AppleSdkSelection { version, shape }
}

/// URL substring identifying the catalogue row for `(version, shape)`.
pub fn catalogue_url_substr(version: AppleSdkVersion, shape: AppleSdkShape) -> String {
    format!(
        "/apple-sdk/{}/{}/",
        version.catalogue_version_segment(),
        shape.catalogue_slug()
    )
}

/// Archive filename for the SDK row.
pub const fn sdk_archive_name(version: AppleSdkVersion) -> &'static str {
    version.archive_name()
}

/// Catalogue version path segment for `version`.
pub const fn catalogue_version_segment(version: AppleSdkVersion) -> &'static str {
    version.catalogue_version_segment()
}

pub fn sdk_dirname_for_version(version: AppleSdkVersion) -> String {
    version.sdk_dirname()
}

pub fn asset_url_for(version: AppleSdkVersion, shape: AppleSdkShape) -> String {
    version.asset_url(shape)
}

pub fn install_dir_for_selection(paths: &SoldrPaths, selection: &AppleSdkSelection) -> PathBuf {
    paths
        .bin
        .join("apple-sdk")
        .join(selection.version.as_str())
        .join(selection.shape.catalogue_slug())
}

pub fn sdk_dir_for_selection(paths: &SoldrPaths, selection: &AppleSdkSelection) -> PathBuf {
    install_dir_for_selection(paths, selection).join(selection.version.sdk_dirname())
}

pub fn sdk_dir_for_target(paths: &SoldrPaths, target_triple: Option<&str>) -> PathBuf {
    let selection = resolve_apple_sdk_selection(target_triple);
    sdk_dir_for_selection(paths, &selection)
}

fn expected_cache_stamp(selection: &AppleSdkSelection) -> String {
    format!(
        "{APPLE_SDK_EXTRACTION_FORMAT} {} {}",
        selection.version.as_str(),
        selection.shape.catalogue_slug()
    )
}

fn cache_stamp_is_current(stamp: &Path, selection: &AppleSdkSelection) -> bool {
    std::fs::read_to_string(stamp)
        .map(|contents| contents.trim() == expected_cache_stamp(selection))
        .unwrap_or(false)
}

/// Ensure an Apple macOS SDK is available. Returns the path of the
/// `*.sdk` directory so callers can set `SDKROOT`.
pub async fn ensure_apple_sdk(
    paths: &SoldrPaths,
    target_triple: Option<&str>,
) -> Result<PathBuf, SoldrError> {
    if let Some(sdk) = sdk_from_env_var() {
        return Ok(sdk);
    }
    if let Some(sdk) = sdk_from_xcrun().await {
        return Ok(sdk);
    }
    let selection = resolve_apple_sdk_selection(target_triple);
    let install_dir = install_dir_for_selection(paths, &selection);
    if let Some(sdk) = lower_sdk_dir(paths, &install_dir, &selection) {
        return Ok(sdk);
    }
    fetch_managed_sdk(paths, target_triple).await
}

fn sdk_from_env_var() -> Option<PathBuf> {
    let value = soldr_core::core::EnvKey::Sdkroot.get_os()?;
    let p = PathBuf::from(value);
    if p.is_dir() {
        Some(p)
    } else {
        None
    }
}

async fn sdk_from_xcrun() -> Option<PathBuf> {
    super::tools::xcrun::XcrunTool::new(super::tools::xcrun::XcrunOptions::default())
        .show_sdk_path(super::tools::xcrun::AppleSdkPlatform::Default)
        .await
        .ok()
}

fn lower_sdk_dir(
    paths: &SoldrPaths,
    install_dir: &Path,
    selection: &AppleSdkSelection,
) -> Option<PathBuf> {
    let lower = crate::core::toolchain_lower();
    lower_sdk_dir_with_lower(paths, install_dir, selection, lower.as_deref())
}

fn lower_sdk_dir_with_lower(
    paths: &SoldrPaths,
    install_dir: &Path,
    selection: &AppleSdkSelection,
    lower: Option<&Path>,
) -> Option<PathBuf> {
    for lower_dir in super::toolchain_lower::bin_candidates_with_lower(paths, install_dir, lower) {
        if cache_stamp_is_current(&lower_dir.join(BUNDLE_STAMP), selection) {
            let expected = lower_dir.join(selection.version.sdk_dirname());
            if let Ok(found) = find_extracted_sdk_dir(&lower_dir, &expected) {
                if validate_extracted_sdk(&found).is_ok() {
                    return Some(found);
                }
            }
        }
    }
    super::toolchain_lower::record_lower_miss(
        paths,
        "apple-sdk",
        selection.version.as_str(),
        install_dir,
    );
    None
}

async fn fetch_managed_sdk(
    paths: &SoldrPaths,
    target_triple: Option<&str>,
) -> Result<PathBuf, SoldrError> {
    paths.ensure_dirs()?;
    let selection = resolve_apple_sdk_selection(target_triple);
    let install_dir = install_dir_for_selection(paths, &selection);
    let stamp = install_dir.join(BUNDLE_STAMP);
    let expected_sdk_dir = sdk_dir_for_selection(paths, &selection);

    if cache_stamp_is_current(&stamp, &selection) {
        if let Ok(found) = find_extracted_sdk_dir(&install_dir, &expected_sdk_dir) {
            if validate_extracted_sdk(&found).is_ok() {
                return Ok(found);
            }
        }
    }

    let lock_key = format!(
        "{}-{}",
        selection.version.as_str(),
        selection.shape.catalogue_slug()
    );
    let _install_lock =
        super::syslib_common::acquire_install_lock(&paths.bin.join("apple-sdk"), &lock_key)?;
    if cache_stamp_is_current(&stamp, &selection) {
        if let Ok(found) = find_extracted_sdk_dir(&install_dir, &expected_sdk_dir) {
            if validate_extracted_sdk(&found).is_ok() {
                return Ok(found);
            }
        }
    }

    let url = selection.version.asset_url(selection.shape);
    let source_path = selection.version.source_path(selection.shape);
    let entry = catalogue_entry_for_source_path(&source_path)
        .await
        .ok_or_else(|| SoldrError::Catalogue {
            message: format!(
                "Apple SDK {}/{} not found in the soldr-toolchain catalogue. Expected URL: {url}",
                selection.version,
                selection.shape.catalogue_slug()
            ),
        })?;
    let resolved_url = manifest_lookup::resolved_download_label(&entry);

    eprintln!(
        "soldr: fetching Apple SDK {}/{} from {resolved_url}...",
        selection.version,
        selection.shape.catalogue_slug()
    );

    let parent = install_dir
        .parent()
        .ok_or_else(|| SoldrError::Archive("Apple SDK install path has no parent".into()))?;
    std::fs::create_dir_all(parent)?;
    let nonce = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|d| d.as_nanos())
        .unwrap_or_default();
    let staging = parent.join(format!(".staging-{}-{}", std::process::id(), nonce));
    if staging.exists() {
        std::fs::remove_dir_all(&staging)?;
    }
    std::fs::create_dir_all(&staging)?;
    let result: Result<PathBuf, SoldrError> = async {
        super::extract_cache::catalogue(
            paths,
            &entry,
            "apple-sdk-tar-zst/1",
            super::extract_cache::tar_options(),
            &staging,
            |archive, tree| extract_tar_zst_tree(std::fs::File::open(archive)?, tree),
        )
        .await?;
        let sdk_dir = find_extracted_sdk_dir(
            &staging,
            &staging.join(expected_sdk_dir.file_name().unwrap_or_default()),
        )?;
        validate_extracted_sdk(&sdk_dir)?;
        let sdk_relative = sdk_dir
            .strip_prefix(&staging)
            .map_err(|_| SoldrError::Archive("Apple SDK path escaped staging directory".into()))?
            .to_path_buf();
        std::fs::write(staging.join(BUNDLE_STAMP), expected_cache_stamp(&selection))?;

        if install_dir.exists() {
            let backup = parent.join(format!(".previous-{}-{}", std::process::id(), nonce));
            std::fs::rename(&install_dir, &backup)?;
            if let Err(err) = std::fs::rename(&staging, &install_dir) {
                let _ = std::fs::rename(&backup, &install_dir);
                return Err(err.into());
            }
            let _ = std::fs::remove_dir_all(backup);
        } else {
            std::fs::rename(&staging, &install_dir)?;
        }
        Ok(install_dir.join(sdk_relative))
    }
    .await;
    if result.is_err() {
        let _ = std::fs::remove_dir_all(&staging);
    }
    let sdk_dir = result?;
    eprintln!("soldr: extracted Apple SDK to {}", sdk_dir.display());
    Ok(sdk_dir)
}

async fn catalogue_entry_for_source_path(
    source_path: &str,
) -> Option<manifest_lookup::ManifestEntry> {
    let index = manifest_lookup::get_or_fetch().await;
    index
        .entries
        .iter()
        .find(|e| e.source_path.as_deref() == Some(source_path))
        .cloned()
}

fn find_extracted_sdk_dir(install_dir: &Path, expected: &Path) -> Result<PathBuf, SoldrError> {
    if expected.is_dir() {
        return Ok(expected.to_path_buf());
    }
    let mut candidates = Vec::new();
    if install_dir.is_dir() {
        collect_sdk_dirs(install_dir, &mut candidates)?;
    }
    if let Some(expected_name) = expected.file_name() {
        let mut matching_name: Vec<PathBuf> = candidates
            .iter()
            .filter(|path| path.file_name() == Some(expected_name))
            .cloned()
            .collect();
        if matching_name.len() == 1 {
            return Ok(matching_name.remove(0));
        }
    }
    if candidates.len() == 1 {
        return Ok(candidates.remove(0));
    }
    Err(SoldrError::Archive(format!(
        "Apple SDK extract did not produce expected directory {}",
        expected.display()
    )))
}

fn collect_sdk_dirs(root: &Path, out: &mut Vec<PathBuf>) -> Result<(), SoldrError> {
    for entry in std::fs::read_dir(root)? {
        let path = entry?.path();
        if !path.is_dir() {
            continue;
        }
        if is_apple_sdk_dir(&path) {
            out.push(path);
        } else {
            collect_sdk_dirs(&path, out)?;
        }
    }
    Ok(())
}

fn is_apple_sdk_dir(path: &Path) -> bool {
    if path
        .file_name()
        .and_then(|s| s.to_str())
        .is_some_and(|name| name.ends_with(".sdk"))
    {
        return true;
    }

    (path.join("SDKSettings.plist").is_file() || path.join("SDKSettings.json").is_file())
        && path.join("System").is_dir()
        && path.join("usr").is_dir()
}

fn validate_extracted_sdk(sdk_dir: &Path) -> Result<(), SoldrError> {
    let pthread = sdk_dir.join("usr/include/pthread.h");
    let pthread_meta = std::fs::metadata(&pthread).map_err(|err| {
        SoldrError::Archive(format!(
            "Apple SDK validation failed: {} is unreadable: {err}",
            pthread.display()
        ))
    })?;
    if pthread_meta.is_dir() {
        return Err(SoldrError::Archive(format!(
            "Apple SDK validation failed: {} resolves to a directory, expected a header file",
            pthread.display()
        )));
    }
    std::fs::File::open(&pthread).map_err(|err| {
        SoldrError::Archive(format!(
            "Apple SDK validation failed: {} cannot be opened: {err}",
            pthread.display()
        ))
    })?;

    let framework_headers =
        sdk_dir.join("System/Library/Frameworks/CoreFoundation.framework/Headers");
    if !framework_headers.is_dir() {
        return Err(SoldrError::Archive(format!(
            "Apple SDK validation failed: {} is not a traversable directory",
            framework_headers.display()
        )));
    }
    std::fs::read_dir(&framework_headers).map_err(|err| {
        SoldrError::Archive(format!(
            "Apple SDK validation failed: {} cannot be enumerated: {err}",
            framework_headers.display()
        ))
    })?;
    Ok(())
}

pub(super) fn extract_tar_zst_tree<R: std::io::Read>(
    reader: R,
    dest: &Path,
) -> Result<(), SoldrError> {
    let zst = streaming::ZstdDecoder::new(reader)
        .map_err(|e| SoldrError::Archive(format!("zstd decoder init: {e}")))?;
    let mut archive = streaming::TarArchive::new(zst);
    unpack_tar_filtered(&mut archive, dest, |path| {
        if is_optional_man_entry(path) {
            return Ok(true);
        }
        validate_archive_path(path)?;
        Ok(false)
    })
}

fn is_optional_man_entry(path: &Path) -> bool {
    let normalized = path.to_string_lossy().replace('\\', "/");
    normalized == "package/sdk/usr/share/man"
        || normalized.starts_with("package/sdk/usr/share/man/")
}

fn validate_archive_path(path: &Path) -> Result<(), SoldrError> {
    use std::path::Component;
    if path.is_absolute()
        || path.components().any(|component| match component {
            Component::Prefix(_) | Component::RootDir | Component::ParentDir => true,
            Component::Normal(value) => value.to_string_lossy().contains(':') || value == ".",
            Component::CurDir => false,
        })
    {
        return Err(SoldrError::Archive(format!(
            "Apple SDK archive contains unsafe path {}",
            path.display()
        )));
    }
    Ok(())
}

#[cfg(test)]
#[path = "apple_sdk_tests.rs"]
mod tests;

#[cfg(test)]
#[path = "apple_sdk_lower_tests.rs"]
mod lower_tests;
