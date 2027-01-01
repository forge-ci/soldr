//! Versioned `toolchain-channels.v1.json` manifest schema and validation
//! (soldr#5421, soldr#5422).
//!
//! Matches `schemas/toolchain-channels.v1.schema.json` on `forge-ci/soldr-toolchain`:
//! * `channels.floating` and `channels.canary` (plus any additional named channels)
//!   carry `{ rust: { channel, msrv_train, manifest_date, manifest_sha256 }, dylint_bundle, tools }`.
//! * `dylint_bundles` is a first-class map keyed by [`DylintBundleName`]
//!   (for example `"6.6.0-nightly-2026-11-13"` and `"6.2.0-nightly-2026-08-15"`),
//!   allowing multiple Dylint ABI bundles to coexist without clash.

#[path = "toolchain_channels_embedded.rs"]
mod embedded;

use std::cmp::Ordering;
use std::collections::BTreeMap;
use std::fmt;
use std::str::FromStr;

use serde::{Deserialize, Serialize};

use super::SoldrError;

pub use embedded::{
    canonical_dated_nightly, compare_major_minor, embedded_toolchain_channels_json,
    embedded_toolchain_channels_manifest, embedded_toolchain_channels_sha256, major_minor_train,
    max_semver_channel, parse_major_minor, sha256_hex,
};
use embedded::{compare_three_part, parse_three_part};

/// The only `toolchain-channels` schema version this client understands.
pub const TOOLCHAIN_CHANNELS_SCHEMA_VERSION: u32 = 1;

/// Canonical published asset filename in `soldr-toolchain`.
pub const TOOLCHAIN_CHANNELS_ASSET_NAME: &str = "toolchain-channels.v1.json";

/// Default channel key when `default_channel` is omitted in a v1 manifest.
pub const DEFAULT_FLOATING_CHANNEL_NAME: &str = "floating";

/// Validated Dylint bundle identifier (for example `"6.6.0-nightly-2026-11-13"`).
#[derive(Debug, Clone, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(try_from = "String", into = "String")]
pub struct DylintBundleName(String);

impl DylintBundleName {
    /// Parse and validate a Dylint bundle identifier.
    pub fn parse(raw: &str) -> Result<Self, SoldrError> {
        let trimmed = raw.trim();
        if trimmed.is_empty() {
            return Err(SoldrError::InvalidConfiguration {
                message: "dylint bundle name cannot be empty".into(),
            });
        }
        if !trimmed
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'-' | b'_'))
        {
            return Err(SoldrError::InvalidConfiguration {
                message: format!(
                    "invalid dylint bundle name {raw:?}: only ASCII alphanumeric, '.', '-', '_' are allowed"
                ),
            });
        }
        Ok(Self(trimmed.to_string()))
    }

    #[must_use]
    pub fn as_str(&self) -> &str {
        &self.0
    }
}

impl FromStr for DylintBundleName {
    type Err = SoldrError;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        Self::parse(s)
    }
}

impl TryFrom<String> for DylintBundleName {
    type Error = SoldrError;

    fn try_from(value: String) -> Result<Self, Self::Error> {
        Self::parse(&value)
    }
}

impl From<DylintBundleName> for String {
    fn from(value: DylintBundleName) -> Self {
        value.0
    }
}

impl AsRef<str> for DylintBundleName {
    fn as_ref(&self) -> &str {
        &self.0
    }
}

impl fmt::Display for DylintBundleName {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.0)
    }
}

/// Lifecycle status of an entry in `dylint_bundles`.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum DylintBundleStatus {
    #[default]
    Active,
    Legacy,
    Deprecated,
}

impl DylintBundleStatus {
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Active => "active",
            Self::Legacy => "legacy",
            Self::Deprecated => "deprecated",
        }
    }
}

/// One per-host driver asset entry in `dylint_bundles.<id>.driver_assets`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(untagged)]
pub enum DriverAssetRef {
    /// Bare catalogue asset filename.
    Filename(String),
    /// Structured catalogue asset reference carrying filename and optional SHA-256.
    Pinned {
        asset: String,
        #[serde(default)]
        sha256: Option<String>,
    },
}

/// Rust compiler specification inside a named channel entry.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ChannelRustSpec {
    pub channel: String,
    pub msrv_train: String,
    #[serde(default)]
    pub manifest_date: Option<String>,
    #[serde(default)]
    pub manifest_sha256: Option<String>,
}

/// Companion pinned tool versions published alongside a channel.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct ChannelToolsSpec {
    #[serde(default)]
    pub cargo_nextest: Option<String>,
    #[serde(default)]
    pub cargo_chef: Option<String>,
}

/// One named channel entry (`floating`, `canary`, or a named train).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ChannelSpec {
    pub rust: ChannelRustSpec,
    pub dylint_bundle: DylintBundleName,
    #[serde(default)]
    pub tools: ChannelToolsSpec,
}

/// One ABI-coherent Dylint toolchain + driver bundle.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct DylintBundleSpec {
    pub cargo_dylint_version: String,
    pub dylint_link_version: String,
    pub dylint_linting_version: String,
    pub dylint_testing_version: String,
    pub nightly: String,
    pub rustc_release: String,
    #[serde(default)]
    pub rustc_commit_hash: Option<String>,
    #[serde(default)]
    pub min_supported_rust_train: Option<String>,
    #[serde(default)]
    pub max_supported_rust_train: Option<String>,
    #[serde(default)]
    pub status: DylintBundleStatus,
    #[serde(default)]
    pub driver_assets: BTreeMap<String, DriverAssetRef>,
}

fn default_channel_name() -> String {
    DEFAULT_FLOATING_CHANNEL_NAME.to_string()
}

/// Versioned `toolchain-channels.v1.json` manifest (soldr#5421).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ToolchainChannelsManifest {
    pub schema_version: u32,
    #[serde(default)]
    pub revision: Option<String>,
    #[serde(default = "default_channel_name")]
    pub default_channel: String,
    pub channels: BTreeMap<String, ChannelSpec>,
    pub dylint_bundles: BTreeMap<DylintBundleName, DylintBundleSpec>,
}

impl ToolchainChannelsManifest {
    /// Parse JSON bytes and validate all cross-field invariants.
    pub fn parse_and_validate(bytes: &[u8]) -> Result<Self, SoldrError> {
        let manifest: Self =
            serde_json::from_slice(bytes).map_err(|err| SoldrError::InvalidConfiguration {
                message: format!("invalid {TOOLCHAIN_CHANNELS_ASSET_NAME}: {err}"),
            })?;
        manifest.validate()?;
        Ok(manifest)
    }

    /// Enforce schema version, bundle references, version shapes, and the
    /// `dylint.rustc_release >= rust.msrv_train` compatibility invariant (#5421).
    pub fn validate(&self) -> Result<(), SoldrError> {
        if self.schema_version != TOOLCHAIN_CHANNELS_SCHEMA_VERSION {
            return Err(SoldrError::InvalidConfiguration {
                message: format!(
                    "{TOOLCHAIN_CHANNELS_ASSET_NAME} schema_version must be {TOOLCHAIN_CHANNELS_SCHEMA_VERSION}, got {}",
                    self.schema_version
                ),
            });
        }
        if self.channels.is_empty() {
            return Err(SoldrError::InvalidConfiguration {
                message: format!("{TOOLCHAIN_CHANNELS_ASSET_NAME} defines no channels"),
            });
        }
        if !self.channels.contains_key(&self.default_channel) {
            return Err(SoldrError::InvalidConfiguration {
                message: format!(
                    "{TOOLCHAIN_CHANNELS_ASSET_NAME} default_channel {:?} is missing from channels",
                    self.default_channel
                ),
            });
        }
        for (bundle_id, bundle) in &self.dylint_bundles {
            validate_bundle(bundle_id, bundle)?;
        }
        for (channel_name, spec) in &self.channels {
            validate_channel(channel_name, spec, &self.dylint_bundles)?;
        }
        Ok(())
    }

    /// Look up a named channel entry (`"latest"` aliases `default_channel` if no
    /// explicit `"latest"` key exists in the manifest).
    #[must_use]
    pub fn channel(&self, name: &str) -> Option<&ChannelSpec> {
        if let Some(entry) = self.channels.get(name) {
            return Some(entry);
        }
        if name == "latest" {
            return self.channels.get(&self.default_channel);
        }
        None
    }

    /// Look up a bundle by exact [`DylintBundleName`].
    #[must_use]
    pub fn bundle(&self, name: &DylintBundleName) -> Option<&DylintBundleSpec> {
        self.dylint_bundles.get(name)
    }

    /// Look up a bundle matching a dated nightly (strips any host triple suffix).
    /// Prefers `Active` bundles over `Legacy`/`Deprecated` when multiple bundles
    /// share a nightly.
    #[must_use]
    pub fn bundle_for_nightly(
        &self,
        nightly: &str,
    ) -> Option<(&DylintBundleName, &DylintBundleSpec)> {
        let canonical = canonical_dated_nightly(nightly);
        let mut best: Option<(&DylintBundleName, &DylintBundleSpec)> = None;
        for (name, spec) in &self.dylint_bundles {
            if canonical_dated_nightly(&spec.nightly) != canonical {
                continue;
            }
            let replace = match best {
                None => true,
                Some((_, current)) => {
                    status_rank(spec.status) < status_rank(current.status)
                        || (status_rank(spec.status) == status_rank(current.status)
                            && compare_three_part(
                                &spec.cargo_dylint_version,
                                &current.cargo_dylint_version,
                            ) == Some(Ordering::Greater))
                }
            };
            if replace {
                best = Some((name, spec));
            }
        }
        best
    }

    /// The bundle built for `nightly` by exactly this Dylint release.
    ///
    /// [`Self::bundle_for_nightly`] prefers a better status, then a newer
    /// Dylint. A soldr that pins `cargo-dylint` needs the driver of its own
    /// release, whatever else the channel document lists for that nightly.
    pub fn bundle_for_nightly_and_version(
        &self,
        nightly: &str,
        dylint_version: &str,
    ) -> Option<&DylintBundleSpec> {
        let canonical = canonical_dated_nightly(nightly);
        self.dylint_bundles.values().find(|spec| {
            canonical_dated_nightly(&spec.nightly) == canonical
                && spec.cargo_dylint_version == dylint_version
                && spec.status != DylintBundleStatus::Deprecated
        })
    }

    /// Look up a bundle by `cargo_dylint_version` (for example `"6.6.0"`).
    #[must_use]
    pub fn bundle_for_dylint_version(
        &self,
        version: &str,
    ) -> Option<(&DylintBundleName, &DylintBundleSpec)> {
        let trimmed = version.trim().trim_start_matches('v');
        self.dylint_bundles
            .iter()
            .find(|(_, spec)| spec.cargo_dylint_version == trimmed)
    }

    /// All bundle names in deterministic sorted order.
    #[must_use]
    pub fn bundle_names(&self) -> Vec<DylintBundleName> {
        self.dylint_bundles.keys().cloned().collect()
    }
}

const fn status_rank(status: DylintBundleStatus) -> u8 {
    match status {
        DylintBundleStatus::Active => 0,
        DylintBundleStatus::Legacy => 1,
        DylintBundleStatus::Deprecated => 2,
    }
}

fn validate_bundle(
    bundle_id: &DylintBundleName,
    bundle: &DylintBundleSpec,
) -> Result<(), SoldrError> {
    for (field, value) in [
        ("cargo_dylint_version", &bundle.cargo_dylint_version),
        ("dylint_link_version", &bundle.dylint_link_version),
        ("dylint_linting_version", &bundle.dylint_linting_version),
        ("dylint_testing_version", &bundle.dylint_testing_version),
    ] {
        if parse_three_part(value).is_none() {
            return Err(SoldrError::InvalidConfiguration {
                message: format!(
                    "dylint bundle {bundle_id} has invalid {field} {value:?} (expected X.Y.Z)"
                ),
            });
        }
    }
    if !is_dated_nightly_shape(&bundle.nightly) {
        return Err(SoldrError::InvalidConfiguration {
            message: format!(
                "dylint bundle {bundle_id} has invalid nightly {:?} (expected nightly-YYYY-MM-DD)",
                bundle.nightly
            ),
        });
    }
    if parse_major_minor(&bundle.rustc_release).is_none() {
        return Err(SoldrError::InvalidConfiguration {
            message: format!(
                "dylint bundle {bundle_id} has invalid rustc_release {:?}",
                bundle.rustc_release
            ),
        });
    }
    if let Some(commit) = bundle.rustc_commit_hash.as_deref() {
        if commit.len() != 40 || !commit.bytes().all(|b| b.is_ascii_hexdigit()) {
            return Err(SoldrError::InvalidConfiguration {
                message: format!(
                    "dylint bundle {bundle_id} has invalid rustc_commit_hash {commit:?}"
                ),
            });
        }
    }
    Ok(())
}

fn validate_channel(
    channel_name: &str,
    spec: &ChannelSpec,
    bundles: &BTreeMap<DylintBundleName, DylintBundleSpec>,
) -> Result<(), SoldrError> {
    if spec.rust.channel.trim().is_empty() {
        return Err(SoldrError::InvalidConfiguration {
            message: format!("channel {channel_name:?} has empty rust.channel"),
        });
    }
    if parse_major_minor(&spec.rust.msrv_train).is_none() {
        return Err(SoldrError::InvalidConfiguration {
            message: format!(
                "channel {channel_name:?} has invalid rust.msrv_train {:?}",
                spec.rust.msrv_train
            ),
        });
    }
    let Some(bundle) = bundles.get(&spec.dylint_bundle) else {
        return Err(SoldrError::InvalidConfiguration {
            message: format!(
                "channel {channel_name:?} references unknown dylint_bundle {:?}",
                spec.dylint_bundle.as_str()
            ),
        });
    };
    if compare_major_minor(&bundle.rustc_release, &spec.rust.msrv_train) == Some(Ordering::Less) {
        return Err(SoldrError::InvalidConfiguration {
            message: format!(
                "channel {channel_name:?} pairs dylint bundle {} (rustc_release {}) below rust.msrv_train {}",
                spec.dylint_bundle, bundle.rustc_release, spec.rust.msrv_train
            ),
        });
    }
    Ok(())
}

fn is_dated_nightly_shape(raw: &str) -> bool {
    let Some(rest) = raw.strip_prefix("nightly-") else {
        return false;
    };
    let Some(date) = rest.get(..10) else {
        return false;
    };
    let valid_date = date.as_bytes().iter().enumerate().all(|(idx, b)| {
        matches!(idx, 4 | 7) && *b == b'-' || !matches!(idx, 4 | 7) && b.is_ascii_digit()
    });
    let tail = &rest[10..];
    valid_date && (tail.is_empty() || (tail.starts_with('-') && tail.len() > 1))
}

#[cfg(test)]
#[path = "toolchain_channels_tests.rs"]
mod tests;
