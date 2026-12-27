//! Standard `Cargo.toml`-compatible `[workspace.metadata.soldr.toolchain]`
//! (and `[package.metadata.soldr.toolchain]`) policy parser (soldr#5422).
//!
//! Keeps `rust-toolchain.toml` valid for bare `cargo`, `rustup`, and
//! `rust-analyzer` (concrete semver floor) while letting `soldr` resolve
//! floating Rust and Dylint channels from `toolchain-channels.v1.json`.

#[path = "toolchain_conformance.rs"]
mod conformance;
#[path = "toolchain_policy_resolve.rs"]
mod resolve;

use std::fmt;
use std::path::{Path, PathBuf};

use serde::{Deserialize, Serialize};

use super::toolchain_channel::ToolchainChannel;
use super::toolchain_channels::{DylintBundleName, DEFAULT_FLOATING_CHANNEL_NAME};
use super::{SoldrError, TargetSpec, TargetTriple};

pub use conformance::{
    blessed_dylint_alternatives, blessed_rust_alternatives, check_blessed_dylint_selection,
    check_blessed_rust_channel, check_blessed_rust_std, format_unblessed_error,
    format_unblessed_warning, is_blessed_rust_channel, is_bundle_blessed_for_host,
    ToolchainConformanceMode, UnblessedComponent, UnblessedToolchainDiagnostic,
    BLESSED_TOOLCHAIN_POLICY_EXPIRES, BLESSED_TOOLCHAIN_POLICY_ID, UNBLESSED_WARNING_BANNER_PREFIX,
};
pub use resolve::{resolve_toolchain, ToolchainEnvOverrides};

/// Environment variable overriding the channel policy (`floating`, `canary`,
/// or an explicit version pin). Ranks below `RUSTUP_TOOLCHAIN` and above
/// `[workspace.metadata.soldr.toolchain]`.
pub const SOLDR_TOOLCHAIN_CHANNEL_ENV_VAR: &str = "SOLDR_TOOLCHAIN_CHANNEL";

/// Optional immutable SHA-256 snapshot pin for `toolchain-channels.v1.json`.
pub const SOLDR_TOOLCHAIN_CHANNEL_SHA256_ENV_VAR: &str = "SOLDR_TOOLCHAIN_CHANNEL_SHA256";

/// Named floating channel track in `toolchain-channels.v1.json`.
#[derive(Debug, Clone, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum FloatingChannelTrack {
    /// The manifest's `default_channel` (`"floating"`).
    Floating,
    /// The `"canary"` channel track.
    Canary,
    /// Any additional named channel in `manifest.channels` (for example `"1.101"`).
    Named(String),
}

impl FloatingChannelTrack {
    #[must_use]
    pub fn channel_key(&self) -> &str {
        match self {
            Self::Floating => DEFAULT_FLOATING_CHANNEL_NAME,
            Self::Canary => "canary",
            Self::Named(name) => name.as_str(),
        }
    }
}

impl fmt::Display for FloatingChannelTrack {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.channel_key())
    }
}

/// Requested Rust toolchain mode: floating-by-default or explicit opt-in pin.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub enum ToolchainChannelMode {
    Floating(FloatingChannelTrack),
    Pinned(ToolchainChannel),
}

impl Default for ToolchainChannelMode {
    fn default() -> Self {
        Self::Floating(FloatingChannelTrack::Floating)
    }
}

impl ToolchainChannelMode {
    /// Parse `"floating"`, `"latest"`, `"canary"`, a named track, or an
    /// explicit toolchain pin (for example `"1.101.0"` or `"nightly-2026-11-13"`).
    pub fn parse(raw: &str) -> Result<Self, SoldrError> {
        let trimmed = raw.trim();
        if trimmed.is_empty() {
            return Err(SoldrError::InvalidConfiguration {
                message: "toolchain channel mode cannot be empty".into(),
            });
        }
        match trimmed {
            "floating" | "latest" => Ok(Self::Floating(FloatingChannelTrack::Floating)),
            "canary" => Ok(Self::Floating(FloatingChannelTrack::Canary)),
            other => {
                let parsed = ToolchainChannel::parse(other).map_err(|err| {
                    SoldrError::InvalidConfiguration {
                        message: format!("invalid toolchain channel {other:?}: {err}"),
                    }
                })?;
                if parsed.is_immutable() {
                    Ok(Self::Pinned(parsed))
                } else {
                    match parsed {
                        ToolchainChannel::Moving {
                            ref track,
                            host: None,
                        } => Ok(Self::Floating(FloatingChannelTrack::Named(track.clone()))),
                        ToolchainChannel::PinnedSemver { .. }
                        | ToolchainChannel::DatedNightly { .. }
                        | ToolchainChannel::DatedBeta { .. }
                        | ToolchainChannel::DatedStable { .. }
                        | ToolchainChannel::Moving { host: Some(_), .. }
                        | ToolchainChannel::CustomPath(_)
                        | ToolchainChannel::CustomName(_) => Ok(Self::Pinned(parsed)),
                    }
                }
            }
        }
    }

    #[must_use]
    pub const fn effective_mode(&self) -> EffectiveChannelMode {
        match self {
            Self::Floating(_) => EffectiveChannelMode::Floating,
            Self::Pinned(_) => EffectiveChannelMode::Pinned,
        }
    }
}

impl fmt::Display for ToolchainChannelMode {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Floating(track) => write!(f, "{track}"),
            Self::Pinned(channel) => write!(f, "{channel}"),
        }
    }
}

/// Binary floating-vs-pinned mode reported on CLI/JSON output surfaces.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum EffectiveChannelMode {
    Floating,
    Pinned,
}

impl EffectiveChannelMode {
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Floating => "floating",
            Self::Pinned => "pinned",
        }
    }
}

/// Optional per-axis override (`stable` / `nightly`) inside
/// `[workspace.metadata.soldr.toolchain]`.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub enum AxisOverride<T> {
    #[default]
    Inherit,
    Pin(T),
}

impl AxisOverride<ToolchainChannel> {
    fn parse_opt(raw: Option<String>, field: &str) -> Result<Self, SoldrError> {
        let Some(raw) = raw else {
            return Ok(Self::Inherit);
        };
        let trimmed = raw.trim();
        if trimmed.is_empty() || trimmed == "floating" {
            return Ok(Self::Inherit);
        }
        let channel =
            ToolchainChannel::parse(trimmed).map_err(|err| SoldrError::InvalidConfiguration {
                message: format!("invalid {field} value {raw:?}: {err}"),
            })?;
        Ok(Self::Pin(channel))
    }
}

/// Dylint selection policy inside `[workspace.metadata.soldr.toolchain]`.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub enum DylintChannelPolicy {
    /// Float with the resolved channel's `dylint_bundle` (default).
    #[default]
    Floating,
    /// Follow local `dylints/*/rust-toolchain.toml` pins and resolve the
    /// matching bundle from `dylint_bundles`.
    LibraryPin,
    /// Opt-in explicit bundle id (e.g. `"6.6.0-nightly-2026-11-13"`) or version.
    PinnedBundle(DylintBundleName),
}

impl DylintChannelPolicy {
    pub fn parse(raw: &str) -> Result<Self, SoldrError> {
        let trimmed = raw.trim();
        match trimmed {
            "" | "floating" => Ok(Self::Floating),
            "library-pin" => Ok(Self::LibraryPin),
            other => Ok(Self::PinnedBundle(DylintBundleName::parse(other)?)),
        }
    }
}

/// Which manifest table declared the policy.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum PolicySource {
    WorkspaceMetadata,
    PackageMetadata,
    SoldrToml,
}

impl PolicySource {
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::WorkspaceMetadata => "workspace.metadata.soldr.toolchain",
            Self::PackageMetadata => "package.metadata.soldr.toolchain",
            Self::SoldrToml => "soldr.toml [toolchain]",
        }
    }
}

/// Parsed `[workspace.metadata.soldr.toolchain]`, `[package.metadata.soldr.toolchain]`,
/// or `soldr.toml` `[toolchain]`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ToolchainPolicy {
    pub channel: ToolchainChannelMode,
    pub conformance: ToolchainConformanceMode,
    pub stable: AxisOverride<ToolchainChannel>,
    pub nightly: AxisOverride<ToolchainChannel>,
    pub dylint: DylintChannelPolicy,
    pub dylint_bundles: Option<Vec<DylintBundleName>>,
    pub source: PolicySource,
    pub manifest_path: PathBuf,
}

/// Where the `toolchain-channels.v1.json` manifest itself came from.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum ManifestSource {
    Fetched,
    Cached,
    StaleCached,
    EmbeddedDefault,
}

/// Final resolution source reported by `soldr toolchain resolve` and build logs.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum ResolutionSource {
    ManifestFetched,
    ManifestCached,
    ManifestStaleCached,
    EmbeddedDefault,
    Pinned,
    RustToolchainFloor,
}

impl ResolutionSource {
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::ManifestFetched => "manifest-fetched",
            Self::ManifestCached => "manifest-cached",
            Self::ManifestStaleCached => "manifest-stale-cached",
            Self::EmbeddedDefault => "embedded-default",
            Self::Pinned => "pinned",
            Self::RustToolchainFloor => "rust-toolchain-floor",
        }
    }

    #[must_use]
    pub const fn from_manifest_source(source: ManifestSource) -> Self {
        match source {
            ManifestSource::Fetched => Self::ManifestFetched,
            ManifestSource::Cached => Self::ManifestCached,
            ManifestSource::StaleCached => Self::ManifestStaleCached,
            ManifestSource::EmbeddedDefault => Self::EmbeddedDefault,
        }
    }
}

/// Pure inputs to [`resolve_toolchain`] so all precedence and offline-fallback
/// rules can be tested deterministically without mutating process state.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ToolchainResolutionInputs {
    pub cli_channel: Option<String>,
    pub rustup_toolchain: Option<String>,
    pub soldr_toolchain_channel: Option<String>,
    pub policy: Option<ToolchainPolicy>,
    pub rust_toolchain_floor: Option<String>,
    pub library_dylint_nightly: Option<String>,
    /// Optional cross-targets requested for pre-compiled `rust-std` conformance checks (soldr#5469).
    pub requested_targets: Vec<TargetSpec>,
    /// Optional host triple used to validate per-host `driver_assets` in `dylint_bundles` (soldr#5469).
    pub host_triple: Option<TargetTriple>,
}

/// Fully resolved Rust + Dylint toolchain tuple and provenance metadata.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ResolvedToolchain {
    pub requested_channel: String,
    pub channel_mode: EffectiveChannelMode,
    #[serde(default)]
    pub conformance_mode: ToolchainConformanceMode,
    pub stable: String,
    pub resolved_rust_channel: String,
    pub nightly: String,
    pub dylint_version: String,
    pub resolved_dylint_bundle: Option<DylintBundleName>,
    pub dylint_bundles: Vec<DylintBundleName>,
    pub resolution_source: ResolutionSource,
    pub channel_manifest_sha256: String,
    pub channel_manifest_revision: Option<String>,
    pub rust_toolchain_floor: Option<String>,
    pub policy_source: Option<String>,
    pub msrv_train: Option<String>,
    pub dylint_advisory: Option<String>,
    #[serde(default)]
    pub unblessed_warning: Option<UnblessedToolchainDiagnostic>,
}

#[derive(Debug, Deserialize)]
struct RawToolchainPolicy {
    #[serde(default)]
    channel: Option<String>,
    #[serde(default)]
    pin: Option<String>,
    #[serde(default)]
    conformance: Option<String>,
    #[serde(default)]
    stable: Option<String>,
    #[serde(default)]
    nightly: Option<String>,
    #[serde(default)]
    dylint: Option<String>,
    #[serde(default)]
    dylint_bundles: Option<Vec<String>>,
}

/// Read `[workspace.metadata.soldr.toolchain]` (preferred) or
/// `[package.metadata.soldr.toolchain]` from `dir/Cargo.toml`, falling back to
/// `[toolchain]` in `dir/soldr.toml` when `Cargo.toml` declares neither section.
///
/// Returns `Ok(None)` when neither file declares a toolchain policy section.
pub fn read_toolchain_policy(dir: &Path) -> Result<Option<ToolchainPolicy>, SoldrError> {
    let manifest_path = dir.join("Cargo.toml");
    if manifest_path.is_file() {
        let text =
            std::fs::read_to_string(&manifest_path).map_err(|source| SoldrError::ManifestRead {
                kind: "Cargo.toml",
                path: manifest_path.clone(),
                source,
            })?;
        let parsed: toml::Value =
            toml::from_str(&text).map_err(|err| SoldrError::ManifestParse {
                kind: "Cargo.toml",
                path: manifest_path.clone(),
                detail: err.to_string(),
            })?;

        let section = if let Some(table) = parsed
            .get("workspace")
            .and_then(|v| v.get("metadata"))
            .and_then(|v| v.get("soldr"))
            .and_then(|v| v.get("toolchain"))
        {
            Some((PolicySource::WorkspaceMetadata, table))
        } else {
            parsed
                .get("package")
                .and_then(|v| v.get("metadata"))
                .and_then(|v| v.get("soldr"))
                .and_then(|v| v.get("toolchain"))
                .map(|table| (PolicySource::PackageMetadata, table))
        };

        if let Some((source, table)) = section {
            let raw: RawToolchainPolicy =
                table.clone().try_into().map_err(|err: toml::de::Error| {
                    SoldrError::ManifestParse {
                        kind: source.as_str(),
                        path: manifest_path.clone(),
                        detail: err.to_string(),
                    }
                })?;
            return build_policy(raw, source, manifest_path).map(Some);
        }
    }

    let soldr_toml_path = dir.join("soldr.toml");
    if !soldr_toml_path.is_file() {
        return Ok(None);
    }
    let text =
        std::fs::read_to_string(&soldr_toml_path).map_err(|source| SoldrError::ManifestRead {
            kind: "soldr.toml",
            path: soldr_toml_path.clone(),
            source,
        })?;
    let parsed: toml::Value = toml::from_str(&text).map_err(|err| SoldrError::ManifestParse {
        kind: "soldr.toml",
        path: soldr_toml_path.clone(),
        detail: err.to_string(),
    })?;
    let Some(table) = parsed.get("toolchain") else {
        return Ok(None);
    };
    let raw: RawToolchainPolicy =
        table
            .clone()
            .try_into()
            .map_err(|err: toml::de::Error| SoldrError::ManifestParse {
                kind: PolicySource::SoldrToml.as_str(),
                path: soldr_toml_path.clone(),
                detail: err.to_string(),
            })?;
    build_policy(raw, PolicySource::SoldrToml, soldr_toml_path).map(Some)
}

/// Walk `start_dir` and its ancestors to find the nearest `Cargo.toml` declaring
/// `[workspace.metadata.soldr.toolchain]` / `[package.metadata.soldr.toolchain]`
/// or `soldr.toml` declaring `[toolchain]`, stopping at the workspace root or
/// `.git` boundary.
pub fn read_toolchain_policy_from_ancestors(
    start_dir: &Path,
) -> Result<Option<ToolchainPolicy>, SoldrError> {
    let mut fallback: Option<ToolchainPolicy> = None;
    for ancestor in start_dir.ancestors() {
        let manifest_path = ancestor.join("Cargo.toml");
        if let Some(policy) = read_toolchain_policy(ancestor)? {
            if policy.source == PolicySource::WorkspaceMetadata {
                return Ok(Some(policy));
            }
            if fallback.is_none() {
                fallback = Some(policy);
            }
        }
        if manifest_path.is_file() && is_workspace_manifest(&manifest_path) {
            break;
        }
        if ancestor.join(".git").exists() {
            break;
        }
    }
    Ok(fallback)
}

fn is_workspace_manifest(manifest_path: &Path) -> bool {
    std::fs::read_to_string(manifest_path)
        .ok()
        .and_then(|text| toml::from_str::<toml::Value>(&text).ok())
        .is_some_and(|value| value.get("workspace").is_some())
}

fn build_policy(
    raw: RawToolchainPolicy,
    source: PolicySource,
    manifest_path: PathBuf,
) -> Result<ToolchainPolicy, SoldrError> {
    let channel = match (raw.channel, raw.pin) {
        (None, None) => ToolchainChannelMode::default(),
        (Some(ch), None) => ToolchainChannelMode::parse(&ch)?,
        (None, Some(pin)) => {
            let parsed =
                ToolchainChannel::parse(&pin).map_err(|err| SoldrError::InvalidConfiguration {
                    message: format!(
                        "invalid pin value {pin:?} in {}: {err}",
                        manifest_path.display()
                    ),
                })?;
            ToolchainChannelMode::Pinned(parsed)
        }
        (Some(ch), Some(pin)) => {
            let mode = ToolchainChannelMode::parse(&ch)?;
            let pinned =
                ToolchainChannel::parse(&pin).map_err(|err| SoldrError::InvalidConfiguration {
                    message: format!(
                        "invalid pin value {pin:?} in {}: {err}",
                        manifest_path.display()
                    ),
                })?;
            match mode {
                ToolchainChannelMode::Floating(_) => ToolchainChannelMode::Pinned(pinned),
                ToolchainChannelMode::Pinned(existing) if existing == pinned => {
                    ToolchainChannelMode::Pinned(pinned)
                }
                ToolchainChannelMode::Pinned(existing) => {
                    return Err(SoldrError::InvalidConfiguration {
                        message: format!(
                            "conflicting channel ({existing}) and pin ({pinned}) in {}",
                            manifest_path.display()
                        ),
                    });
                }
            }
        }
    };

    let conformance = match raw.conformance {
        Some(value) => ToolchainConformanceMode::parse(&value)?,
        None => ToolchainConformanceMode::StrictBlessed,
    };
    let stable = AxisOverride::parse_opt(raw.stable, "stable")?;
    let nightly = AxisOverride::parse_opt(raw.nightly, "nightly")?;
    let dylint = match raw.dylint {
        Some(value) => DylintChannelPolicy::parse(&value)?,
        None => DylintChannelPolicy::Floating,
    };
    let dylint_bundles = match raw.dylint_bundles {
        Some(list) => Some(
            list.into_iter()
                .map(|item| DylintBundleName::parse(&item))
                .collect::<Result<Vec<_>, _>>()?,
        ),
        None => None,
    };

    Ok(ToolchainPolicy {
        channel,
        conformance,
        stable,
        nightly,
        dylint,
        dylint_bundles,
        source,
        manifest_path,
    })
}

#[cfg(test)]
#[path = "toolchain_policy_tests.rs"]
mod tests;
