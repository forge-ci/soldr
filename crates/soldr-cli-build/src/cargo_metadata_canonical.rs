//! The optional canonical Cargo selection (soldr#4195).
use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

use serde::Deserialize;

use crate::core::SoldrError;

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum CanonicalEnforce {
    Off,
    #[default]
    Warn,
    Refuse,
}

#[derive(Debug, Clone, PartialEq, Eq, Deserialize)]
#[serde(try_from = "FeatureValue")]
pub enum CanonicalFeatures {
    Explicit(Vec<String>),
    All,
}

#[derive(Debug, Deserialize)]
#[serde(untagged)]
enum FeatureValue {
    Name(String),
    List(Vec<String>),
}

impl TryFrom<FeatureValue> for CanonicalFeatures {
    type Error = String;

    fn try_from(value: FeatureValue) -> Result<Self, Self::Error> {
        match value {
            FeatureValue::List(features) => Ok(Self::Explicit(sorted(features))),
            FeatureValue::Name(name) if name == "all" => Ok(Self::All),
            FeatureValue::Name(name) => Err(format!(
                "cargo: features: unknown value {name:?}; expected \"all\" or a list"
            )),
        }
    }
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Deserialize)]
#[serde(try_from = "FeatureValue")]
pub enum CanonicalPackages {
    #[default]
    Workspace,
    Explicit(Vec<String>),
}

impl TryFrom<FeatureValue> for CanonicalPackages {
    type Error = String;

    fn try_from(value: FeatureValue) -> Result<Self, Self::Error> {
        match value {
            FeatureValue::List(packages) => Ok(Self::Explicit(sorted(packages))),
            FeatureValue::Name(name) if name == "workspace" => Ok(Self::Workspace),
            FeatureValue::Name(name) => Err(format!(
                "cargo: packages: unknown value {name:?}; expected \"workspace\" or a list"
            )),
        }
    }
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum CanonicalTarget {
    #[default]
    ExplicitHost,
    Implicit,
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "kebab-case")]
pub enum CanonicalUnify {
    #[default]
    Auto,
    Workspace,
    Off,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CanonicalProfile {
    pub enforce: CanonicalEnforce,
    pub features: CanonicalFeatures,
    pub default_features: bool,
    pub packages: CanonicalPackages,
    pub exclude: Vec<String>,
    pub dev_targets: bool,
    pub target: CanonicalTarget,
    pub clippy_args: Vec<String>,
    pub unify: CanonicalUnify,
    pub alternates: Vec<AlternateProfile>,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Deserialize)]
#[serde(default, deny_unknown_fields, rename_all = "kebab-case")]
pub struct AlternateProfile {
    #[serde(skip)]
    pub name: String,
    pub features: Option<CanonicalFeatures>,
    pub default_features: Option<bool>,
    pub packages: Option<CanonicalPackages>,
    pub exclude: Option<Vec<String>>,
    pub dev_targets: Option<bool>,
    pub clippy_args: Option<Vec<String>>,
}

#[derive(Debug, Deserialize)]
#[serde(default, deny_unknown_fields, rename_all = "kebab-case")]
struct ProfileTable {
    enforce: CanonicalEnforce,
    features: CanonicalFeatures,
    default_features: bool,
    packages: CanonicalPackages,
    exclude: Option<Vec<String>>,
    dev_targets: bool,
    target: CanonicalTarget,
    clippy_args: Vec<String>,
    unify: CanonicalUnify,
    alternates: BTreeMap<String, AlternateProfile>,
}

impl Default for ProfileTable {
    fn default() -> Self {
        Self {
            enforce: CanonicalEnforce::Warn,
            features: CanonicalFeatures::Explicit(Vec::new()),
            default_features: true,
            packages: CanonicalPackages::Workspace,
            exclude: None,
            dev_targets: true,
            target: CanonicalTarget::ExplicitHost,
            clippy_args: vec!["-D".into(), "warnings".into()],
            unify: CanonicalUnify::Auto,
            alternates: BTreeMap::new(),
        }
    }
}

pub fn sorted(mut values: Vec<String>) -> Vec<String> {
    values.sort();
    values.dedup();
    values
}

impl CanonicalProfile {
    fn parse(value: toml::Value) -> Result<Self, SoldrError> {
        let table: ProfileTable =
            value
                .try_into()
                .map_err(|error| SoldrError::InvalidConfiguration {
                    message: format!("canonical cargo profile: {error}"),
                })?;
        let base_conflicts_all_features =
            !table.default_features && table.features == CanonicalFeatures::All;
        let alternate_conflicts_all_features = table.alternates.values().any(|alt| {
            let default_features = alt.default_features.unwrap_or(table.default_features);
            let features = alt.features.as_ref().unwrap_or(&table.features);
            !default_features && *features == CanonicalFeatures::All
        });
        if base_conflicts_all_features || alternate_conflicts_all_features {
            return Err(SoldrError::InvalidConfiguration {
                message: "cargo: features = \"all\" conflicts with default-features = false".into(),
            });
        }
        let base_exclude_without_workspace =
            table.exclude.is_some() && table.packages != CanonicalPackages::Workspace;
        let alternate_exclude_without_workspace = table.alternates.values().any(|alt| {
            let packages = alt.packages.as_ref().unwrap_or(&table.packages);
            alt.exclude.is_some() && *packages != CanonicalPackages::Workspace
        });
        if base_exclude_without_workspace || alternate_exclude_without_workspace {
            return Err(SoldrError::InvalidConfiguration {
                message: "cargo: exclude requires packages = \"workspace\"".into(),
            });
        }
        Ok(Self {
            enforce: table.enforce,
            features: table.features,
            default_features: table.default_features,
            packages: table.packages,
            exclude: sorted(table.exclude.unwrap_or_default()),
            dev_targets: table.dev_targets,
            target: table.target,
            clippy_args: table.clippy_args,
            unify: table.unify,
            alternates: table
                .alternates
                .into_iter()
                .map(|(name, mut alternate)| {
                    alternate.name = name;
                    alternate.exclude = alternate.exclude.map(sorted);
                    alternate
                })
                .collect(),
        })
    }
}

/// Find the owning workspace even when invoked inside a member. Cargo's
/// explicit `package.workspace` pointer also permits a non-ancestor root.
pub fn profile_from(start: &Path) -> Result<Option<(CanonicalProfile, PathBuf)>, SoldrError> {
    let Some(nearest) = crate::cargo_metadata_soldr::find_cargo_toml(start) else {
        return Ok(None);
    };
    let local = read_manifest(&nearest)?;
    let pointed = local
        .get("package")
        .and_then(|p| p.get("workspace"))
        .and_then(toml::Value::as_str);
    if let Some(pointer) = pointed {
        let root = nearest
            .parent()
            .unwrap_or(start)
            .join(pointer)
            .join("Cargo.toml");
        return read_profile(&root, &read_manifest(&root)?);
    }
    for directory in nearest.parent().unwrap_or(start).ancestors() {
        let path = directory.join("Cargo.toml");
        if !path.is_file() {
            continue;
        }
        let manifest = if path == nearest {
            local.clone()
        } else {
            read_manifest(&path)?
        };
        if manifest.get("workspace").is_some() {
            return read_profile(&path, &manifest);
        }
    }
    read_profile(&nearest, &local)
}

fn read_manifest(path: &Path) -> Result<toml::Value, SoldrError> {
    let body = std::fs::read_to_string(path).map_err(|source| SoldrError::ManifestRead {
        kind: "Cargo.toml",
        path: path.to_path_buf(),
        source,
    })?;
    toml::from_str(&body).map_err(|error| SoldrError::ManifestParse {
        kind: "Cargo.toml",
        path: path.to_path_buf(),
        detail: error.to_string(),
    })
}

fn read_profile(
    path: &Path,
    manifest: &toml::Value,
) -> Result<Option<(CanonicalProfile, PathBuf)>, SoldrError> {
    let metadata = |section: &str| manifest.get(section)?.get("metadata")?.get("soldr");
    let soldr = metadata("workspace").or_else(|| metadata("package"));
    let Some(mut cargo) = soldr.and_then(|m| m.get("cargo")).cloned() else {
        return Ok(None);
    };
    // soldr#5574: bootstrap compatibility bridge for self-hosting repos built
    // by `soldr <= 0.9.70`, whose `AlternateProfile` had `deny_unknown_fields`
    // without `default-features` / `exclude`. Entries under the sibling table
    // `[workspace.metadata.soldr.cargo-alternates.<name>]` are merged into
    // `cargo.alternates` before validation, so older bootstrap binaries ignore
    // them while newer binaries enforce the exact same typed schema.
    if let Some(extra_alternates) = soldr.and_then(|m| m.get("cargo-alternates")) {
        merge_extra_alternates(&mut cargo, extra_alternates)?;
    }
    CanonicalProfile::parse(cargo).map(|profile| Some((profile, path.to_path_buf())))
}

fn merge_extra_alternates(cargo: &mut toml::Value, extra: &toml::Value) -> Result<(), SoldrError> {
    let extra_table = extra
        .as_table()
        .ok_or_else(|| SoldrError::InvalidConfiguration {
            message: "cargo-alternates: expected a table of named alternates".into(),
        })?;
    let cargo_table = cargo
        .as_table_mut()
        .ok_or_else(|| SoldrError::InvalidConfiguration {
            message: "canonical cargo profile: expected a table".into(),
        })?;
    let alternates_entry = cargo_table
        .entry("alternates")
        .or_insert_with(|| toml::Value::Table(toml::map::Map::new()));
    let alternates_table =
        alternates_entry
            .as_table_mut()
            .ok_or_else(|| SoldrError::InvalidConfiguration {
                message: "canonical cargo profile: alternates must be a table".into(),
            })?;
    for (name, value) in extra_table {
        if alternates_table.contains_key(name) {
            return Err(SoldrError::InvalidConfiguration {
                message: format!(
                    "canonical cargo profile: duplicate alternate {name:?} in cargo.alternates and cargo-alternates"
                ),
            });
        }
        alternates_table.insert(name.clone(), value.clone());
    }
    Ok(())
}

#[cfg(test)]
#[path = "cargo_metadata_canonical_tests.rs"]
mod tests;
