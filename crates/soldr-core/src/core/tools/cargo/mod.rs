//! Typed Cargo requests and decoded metadata responses.

pub mod manifest;

use std::ffi::OsString;
use std::path::Path;
use std::process::{Command, ExitStatus};
use std::time::Duration;

use serde::de::DeserializeOwned;

use crate::core::tools::async_transport::AsyncCommandPolicy;
use crate::core::tools::rustup::ToolchainSelector;
use crate::core::tools::{ToolManifest as _, ToolchainHomePolicy};
use crate::core::{NormalizedPath, SoldrError, WrapperEnvAction};

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum CargoExecutable<'a> {
    #[default]
    Ambient,
    Path(&'a Path),
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum CargoEnvKind<'a> {
    Probe {
        scrub_rustflags: bool,
    },
    ChildCargo {
        wrapper: WrapperEnvAction<'a>,
        scrub_cache_lifecycle: bool,
    },
}

impl Default for CargoEnvKind<'_> {
    fn default() -> Self {
        Self::Probe {
            scrub_rustflags: false,
        }
    }
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum CargoDeadline {
    #[default]
    Probe,
    Metadata,
    Custom(Duration),
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum ToolchainInvocation<'a> {
    Env(ToolchainSelector<'a>),
    PlusArg(ToolchainSelector<'a>),
}

#[derive(Clone, Copy, Debug, Default)]
pub struct CargoOptions<'a> {
    pub executable: CargoExecutable<'a>,
    pub env_kind: CargoEnvKind<'a>,
    pub working_dir: Option<&'a Path>,
    pub homes: ToolchainHomePolicy<'a>,
    pub toolchain: Option<ToolchainInvocation<'a>>,
    pub rustc_override: Option<&'a Path>,
    pub deadline: CargoDeadline,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum PackageScope<'a> {
    #[default]
    Default,
    Workspace {
        exclude: &'a [String],
    },
    Packages(&'a [String]),
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum TargetFilter<'a> {
    #[default]
    Default,
    AllTargets,
    LibOnly,
    LibAndBins,
    Bin(&'a str),
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct FeatureSelection {
    pub all_features: bool,
    pub no_default_features: bool,
    pub features: Vec<String>,
}

impl FeatureSelection {
    /// Extract Cargo feature-selection flags from raw CLI args before `--`.
    pub fn from_cargo_args(args: &[String]) -> Self {
        let parsed = crate::cargo_args::CargoInvocation::parse(args);
        Self {
            all_features: parsed.features.all_features,
            no_default_features: parsed.features.no_default_features,
            features: parsed.features.features,
        }
    }
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum BuildProfile<'a> {
    #[default]
    Default,
    Release,
    Named(&'a str),
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum OfflinePolicy {
    #[default]
    Online,
    Offline,
    Locked,
    OfflineLocked,
    Frozen,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum MetadataFormat {
    #[default]
    V1,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum MessageFormat {
    Human,
    Short,
    Json,
    JsonDiagnosticRenderedAnsi,
}

/// Validated Cargo `--config <KEY=VALUE|PATH.toml>` override entry.
///
/// Rejects empty inputs, leading `-` (flag smuggling), NUL/CR/LF control
/// characters, and bare tokens that are neither a `KEY=VALUE` assignment nor a
/// `.toml` file path.
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub struct CargoConfigOverride(String);

impl CargoConfigOverride {
    pub fn parse(raw: impl AsRef<str>) -> Result<Self, &'static str> {
        let raw = raw.as_ref();
        if raw.trim().is_empty() || raw.starts_with('-') || raw.contains(['\0', '\r', '\n']) {
            return Err(
                "cargo --config override must be non-empty, not start with `-`, and contain no NUL/newlines",
            );
        }
        let is_kv = raw
            .split_once('=')
            .is_some_and(|(k, v)| !k.trim().is_empty() && !v.trim().is_empty());
        let is_toml_path = raw.ends_with(".toml");
        if !is_kv && !is_toml_path {
            return Err(
                "cargo --config override must be a `KEY=VALUE` pair or `.toml` config path",
            );
        }
        Ok(Self(raw.to_owned()))
    }

    #[must_use]
    pub fn as_str(&self) -> &str {
        &self.0
    }
}

#[derive(Clone, Debug, Default)]
pub struct MetadataRequest {
    pub format: MetadataFormat,
    pub no_deps: bool,
    pub offline: OfflinePolicy,
    pub manifest_path: Option<NormalizedPath>,
    pub filter_platforms: Vec<String>,
    pub features: FeatureSelection,
    pub config_overrides: Vec<CargoConfigOverride>,
}

impl MetadataRequest {
    /// Build a `--no-deps --format-version 1` metadata probe carrying over the
    /// manifest, offline/lock, feature, platform-filter, and `--config` flags
    /// from an outer Cargo invocation via [`crate::cargo_args::CargoInvocation`]
    /// (stopping at `--`).
    #[must_use]
    pub fn no_deps_from_cargo_args(args: &[String]) -> Self {
        let parsed = crate::cargo_args::CargoInvocation::parse(args);
        let offline = if parsed.offline.frozen {
            OfflinePolicy::Frozen
        } else if parsed.offline.offline && parsed.offline.locked {
            OfflinePolicy::OfflineLocked
        } else if parsed.offline.offline {
            OfflinePolicy::Offline
        } else if parsed.offline.locked {
            OfflinePolicy::Locked
        } else {
            OfflinePolicy::Online
        };
        let config_overrides = parsed
            .config_overrides
            .into_iter()
            .filter_map(|raw| CargoConfigOverride::parse(raw).ok())
            .collect();
        Self {
            format: MetadataFormat::V1,
            no_deps: true,
            offline,
            manifest_path: parsed.manifest_path.map(NormalizedPath::from),
            filter_platforms: parsed.filter_platforms,
            features: FeatureSelection {
                all_features: parsed.features.all_features,
                no_default_features: parsed.features.no_default_features,
                features: parsed.features.features,
            },
            config_overrides,
        }
    }
}

#[derive(Clone, Debug, Default)]
pub struct BuildRequest<'a> {
    pub package_scope: PackageScope<'a>,
    pub target_filter: TargetFilter<'a>,
    pub target: Option<&'a str>,
    pub profile: BuildProfile<'a>,
    pub features: FeatureSelection,
    pub offline: OfflinePolicy,
    pub target_dir: Option<&'a Path>,
    pub manifest_path: Option<&'a Path>,
    pub message_format: Option<MessageFormat>,
    pub config_overrides: &'a [CargoConfigOverride],
}

impl BuildRequest<'_> {
    pub fn release() -> Self {
        Self {
            profile: BuildProfile::Release,
            ..Self::default()
        }
    }
}

#[derive(Clone, Debug, Default)]
pub struct CheckRequest<'a> {
    pub package_scope: PackageScope<'a>,
    pub target_filter: TargetFilter<'a>,
    pub target: Option<&'a str>,
    pub features: FeatureSelection,
    pub offline: OfflinePolicy,
    pub manifest_path: Option<&'a Path>,
    pub message_format: Option<MessageFormat>,
}

#[derive(Clone, Debug, Default)]
pub struct TestRequest<'a> {
    pub package_scope: PackageScope<'a>,
    pub target_filter: TargetFilter<'a>,
    pub target: Option<&'a str>,
    pub profile: BuildProfile<'a>,
    pub features: FeatureSelection,
    pub offline: OfflinePolicy,
    pub no_run: bool,
    pub manifest_path: Option<&'a Path>,
    pub forwarded_args: &'a [String],
}

#[derive(Clone, Debug, Default)]
pub struct ClippyRequest<'a> {
    pub package_scope: PackageScope<'a>,
    pub target_filter: TargetFilter<'a>,
    pub target: Option<&'a str>,
    pub features: FeatureSelection,
    pub offline: OfflinePolicy,
    pub manifest_path: Option<&'a Path>,
    pub message_format: Option<MessageFormat>,
    pub clippy_args: &'a [String],
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum InstallCrateSpec<'a> {
    Name(&'a str),
    NameAtVersion { name: &'a str, version: &'a str },
    Path(&'a Path),
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum InstallProfile {
    #[default]
    Release,
    Debug,
}

#[derive(Clone, Debug)]
pub struct InstallRequest<'a> {
    pub crate_spec: InstallCrateSpec<'a>,
    pub version: Option<&'a str>,
    pub target: Option<&'a str>,
    pub locked: bool,
    pub profile: InstallProfile,
    pub bins: &'a [String],
    pub no_default_features: bool,
    pub features: Option<String>,
    pub root: Option<&'a Path>,
    pub force: bool,
}

#[derive(Clone, Debug, Default)]
pub struct FetchRequest<'a> {
    pub locked: bool,
    pub target: Option<&'a str>,
    pub manifest_path: Option<&'a Path>,
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct LocateProjectRequest {
    pub workspace: bool,
    pub plain: bool,
}

impl LocateProjectRequest {
    pub const WORKSPACE_PLAIN: Self = Self {
        workspace: true,
        plain: true,
    };
}

#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub struct CargoGcCleanRequest {
    pub max_src_age: Option<String>,
    pub max_crate_age: Option<String>,
    pub max_index_age: Option<String>,
    pub max_git_co_age: Option<String>,
    pub max_git_db_age: Option<String>,
    pub max_download_age: Option<String>,
    pub max_src_size: Option<String>,
    pub max_crate_size: Option<String>,
    pub max_git_size: Option<String>,
    pub max_download_size: Option<String>,
    pub dry_run: bool,
}

impl CargoGcCleanRequest {
    pub fn rendered_args(&self) -> Vec<String> {
        manifest::render_gc_clean_args(self)
    }
}

#[derive(Clone, Debug)]
pub enum CargoRequest<'a> {
    Metadata(MetadataRequest),
    Build(BuildRequest<'a>),
    Check(CheckRequest<'a>),
    Test(TestRequest<'a>),
    Clippy(ClippyRequest<'a>),
    Install(InstallRequest<'a>),
    Fetch(FetchRequest<'a>),
    LocateProject(LocateProjectRequest),
    GcClean(&'a CargoGcCleanRequest),
}

#[derive(Debug)]
pub enum CargoToolError {
    Run(SoldrError),
    Exit { status: ExitStatus, stderr: String },
    MalformedMetadata(serde_json::Error),
}

impl std::fmt::Display for CargoToolError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Run(error) => error.fmt(f),
            Self::Exit { status, stderr } => {
                if stderr.is_empty() {
                    write!(f, "cargo failed ({status})")
                } else {
                    write!(f, "cargo failed ({status}): {stderr}")
                }
            }
            Self::MalformedMetadata(error) => write!(f, "malformed cargo metadata JSON: {error}"),
        }
    }
}

impl std::error::Error for CargoToolError {}

pub struct Cargo<'a> {
    manifest: manifest::Manifest<'a>,
}

impl<'a> Cargo<'a> {
    pub fn ambient() -> Self {
        Self::with_options(CargoOptions::default())
    }

    pub fn new(executable: &'a Path) -> Self {
        Self::with_options(CargoOptions {
            executable: CargoExecutable::Path(executable),
            ..CargoOptions::default()
        })
    }

    pub fn with_options(options: CargoOptions<'a>) -> Self {
        Self {
            manifest: manifest::Manifest::new(options),
        }
    }

    pub fn render_request(&self, request: CargoRequest<'_>) -> Command {
        self.manifest.render(request)
    }

    pub fn rendered_args(&self, request: CargoRequest<'_>) -> Vec<OsString> {
        manifest::rendered_args(&self.manifest.render(request))
    }

    pub async fn metadata_raw(&self, request: MetadataRequest) -> Result<Vec<u8>, CargoToolError> {
        let policy = AsyncCommandPolicy::new(self.manifest.deadline());
        let output = crate::core::tools::execute_async(
            &self.manifest,
            CargoRequest::Metadata(request),
            &policy,
        )
        .await
        .map_err(CargoToolError::Run)?;
        if !output.status.success() {
            return Err(CargoToolError::Exit {
                status: output.status,
                stderr: String::from_utf8_lossy(&output.stderr).trim().to_owned(),
            });
        }
        Ok(output.stdout)
    }

    pub async fn metadata_json<T: DeserializeOwned>(
        &self,
        request: MetadataRequest,
    ) -> Result<T, CargoToolError> {
        let bytes = self.metadata_raw(request).await?;
        serde_json::from_slice(&bytes).map_err(CargoToolError::MalformedMetadata)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn feature_selection_extracts_before_separator_and_ignores_after() {
        let args: Vec<String> = [
            "test",
            "--no-default-features",
            "--features",
            "alpha",
            "--features=beta,gamma",
            "--",
            "--all-features",
            "--features",
            "ignored",
        ]
        .into_iter()
        .map(String::from)
        .collect();
        let parsed = FeatureSelection::from_cargo_args(&args);
        assert!(!parsed.all_features);
        assert!(parsed.no_default_features);
        assert_eq!(parsed.features, vec!["alpha", "beta,gamma"]);
    }

    /// forge-ci/soldr#5753: `FeatureSelection::from_cargo_args` must parse
    /// short `-F <feat>`, `-F=<feat>`, and attached `-F<feat>` before `--`.
    #[test]
    fn issue_5753_feature_selection_parses_short_f_forms() {
        let args: Vec<String> = [
            "build",
            "-F",
            "alpha",
            "-Fbeta,gamma",
            "-F=delta",
            "--",
            "-F",
            "ignored",
            "-Fignored2",
        ]
        .into_iter()
        .map(String::from)
        .collect();
        let parsed = FeatureSelection::from_cargo_args(&args);
        assert_eq!(parsed.features, vec!["alpha", "beta,gamma", "delta"]);
    }

    #[test]
    fn metadata_json_reports_malformed_json_and_synthetic_exit_distinctly() {
        crate::core::tools::block_on_single_thread(async {
            let dir = kernal_api::fs::TemporaryDirectory::new().unwrap();
            let bad_json = crate::core::tool_output::write_fake_tool(
                dir.path(),
                "fake-cargo-bad-json",
                "{not valid json",
                "",
                0,
            );
            let err = Cargo::new(&bad_json)
                .metadata_json::<serde_json::Value>(MetadataRequest::default())
                .await
                .unwrap_err();
            assert!(matches!(err, CargoToolError::MalformedMetadata(_)));

            let fail_bin = crate::core::tool_output::write_fake_tool(
                dir.path(),
                "fake-cargo-fail",
                "",
                "offline failure",
                101,
            );
            let err = Cargo::new(&fail_bin)
                .metadata_raw(MetadataRequest {
                    offline: OfflinePolicy::Offline,
                    ..MetadataRequest::default()
                })
                .await
                .unwrap_err();
            match err {
                CargoToolError::Exit { status, stderr } => {
                    assert_eq!(status.code(), Some(101));
                    assert!(stderr.contains("offline failure"));
                }
                other @ (CargoToolError::Run(_) | CargoToolError::MalformedMetadata(_)) => {
                    panic!("expected Exit, got {other:?}")
                }
            }
        });
    }
}
