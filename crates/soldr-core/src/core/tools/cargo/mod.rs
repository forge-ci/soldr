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
use crate::core::{SoldrError, WrapperEnvAction};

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
        let mut selection = Self::default();
        let mut index = 0;
        while index < args.len() {
            let arg = &args[index];
            if arg == "--" {
                break;
            }
            if arg == "--all-features" {
                selection.all_features = true;
            } else if arg == "--no-default-features" {
                selection.no_default_features = true;
            } else if arg == "--features" {
                if let Some(value) = args.get(index + 1) {
                    selection.features.push(value.clone());
                    index += 1;
                }
            } else if let Some(value) = arg.strip_prefix("--features=") {
                selection.features.push(value.to_owned());
            }
            index += 1;
        }
        selection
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

#[derive(Clone, Debug, Default)]
pub struct MetadataRequest<'a> {
    pub format: MetadataFormat,
    pub no_deps: bool,
    pub offline: OfflinePolicy,
    pub manifest_path: Option<&'a Path>,
    pub filter_platform: Option<&'a str>,
    pub features: FeatureSelection,
    pub config_overrides: Vec<String>,
}

impl<'a> MetadataRequest<'a> {
    /// Build a `--no-deps --format-version 1` metadata probe carrying over the
    /// manifest, offline/lock, feature, platform-filter, and `--config` flags
    /// from an outer Cargo invocation (stopping at `--`).
    #[must_use]
    pub fn no_deps_from_cargo_args(args: &'a [String]) -> Self {
        let mut req = Self {
            format: MetadataFormat::V1,
            no_deps: true,
            ..Self::default()
        };
        let mut locked = false;
        let mut offline = false;
        let mut frozen = false;
        let mut iter = args.iter();
        while let Some(arg) = iter.next() {
            if arg == "--" {
                break;
            }
            match arg.as_str() {
                "--locked" => locked = true,
                "--offline" => offline = true,
                "--frozen" => frozen = true,
                "--all-features" => req.features.all_features = true,
                "--no-default-features" => req.features.no_default_features = true,
                "--manifest-path" => {
                    if let Some(value) = iter.next() {
                        req.manifest_path = Some(Path::new(value.as_str()));
                    }
                }
                "--filter-platform" => {
                    if let Some(value) = iter.next() {
                        req.filter_platform = Some(value.as_str());
                    }
                }
                "--features" => {
                    if let Some(value) = iter.next() {
                        req.features.features.push(value.clone());
                    }
                }
                "--config" => {
                    if let Some(value) = iter.next() {
                        req.config_overrides.push(value.clone());
                    }
                }
                other => {
                    if let Some(value) = other.strip_prefix("--manifest-path=") {
                        req.manifest_path = Some(Path::new(value));
                    } else if let Some(value) = other.strip_prefix("--filter-platform=") {
                        req.filter_platform = Some(value);
                    } else if let Some(value) = other.strip_prefix("--features=") {
                        req.features.features.push(value.to_owned());
                    } else if let Some(value) = other.strip_prefix("--config=") {
                        req.config_overrides.push(value.to_owned());
                    }
                }
            }
        }
        req.offline = if frozen {
            OfflinePolicy::Frozen
        } else if offline && locked {
            OfflinePolicy::OfflineLocked
        } else if offline {
            OfflinePolicy::Offline
        } else if locked {
            OfflinePolicy::Locked
        } else {
            OfflinePolicy::Online
        };
        req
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
    Metadata(MetadataRequest<'a>),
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

    pub async fn metadata_raw(
        &self,
        request: MetadataRequest<'_>,
    ) -> Result<Vec<u8>, CargoToolError> {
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
        request: MetadataRequest<'_>,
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
