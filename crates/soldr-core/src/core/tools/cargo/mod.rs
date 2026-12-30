//! Typed Cargo requests and decoded metadata responses.

mod manifest;

pub(in crate::core::tools) use manifest::{
    push_features, push_offline, push_package_scope, push_target_filter, render_gc_clean_args,
};

use std::ffi::OsString;
use std::path::Path;
use std::process::{ExitStatus, Output};
use std::time::Duration;

use serde::de::DeserializeOwned;

use crate::core::normalized_path::NormalizedPath;
use crate::core::tools::async_transport::{
    AsyncCommandPolicy, AsyncCommandStream, CancellationToken, StreamWatchdogConfig,
    WatchdogOutcome,
};
use crate::core::tools::rustup::ToolchainSelector;
use crate::core::tools::{ToolEnvOverlay, ToolManifest as _, ToolchainHomePolicy};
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
    pub env_overlay: Option<&'a ToolEnvOverlay>,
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
    InvalidOutput(&'static str),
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
            Self::InvalidOutput(reason) => write!(f, "malformed cargo output: {reason}"),
        }
    }
}

impl std::error::Error for CargoToolError {}

pub struct Cargo<'a> {
    manifest: manifest::Manifest<'a>,
    cancellation: Option<CancellationToken>,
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
            cancellation: None,
        }
    }

    #[must_use]
    pub fn with_cancellation(mut self, token: CancellationToken) -> Self {
        self.cancellation = Some(token);
        self
    }

    pub fn rendered_args(&self, request: CargoRequest<'_>) -> Vec<OsString> {
        manifest::rendered_args(&self.manifest.render(request))
    }

    fn policy(&self) -> AsyncCommandPolicy {
        let mut policy = AsyncCommandPolicy::new(self.manifest.deadline());
        if let Some(token) = &self.cancellation {
            policy = policy.with_cancellation(token.clone());
        }
        policy
    }

    async fn execute_captured(&self, request: CargoRequest<'_>) -> Result<Output, CargoToolError> {
        let policy = self.policy();
        crate::core::tools::execute_async(&self.manifest, request, &policy)
            .await
            .map_err(CargoToolError::Run)
    }

    pub async fn metadata_raw(&self, request: MetadataRequest) -> Result<Vec<u8>, CargoToolError> {
        let output = self
            .execute_captured(CargoRequest::Metadata(request))
            .await?;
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

    pub async fn locate_project(
        &self,
        request: LocateProjectRequest,
    ) -> Result<NormalizedPath, CargoToolError> {
        let output = self
            .execute_captured(CargoRequest::LocateProject(request))
            .await?;
        if !output.status.success() {
            return Err(CargoToolError::Exit {
                status: output.status,
                stderr: String::from_utf8_lossy(&output.stderr).trim().to_owned(),
            });
        }
        let stdout = std::str::from_utf8(&output.stdout)
            .map_err(|_| CargoToolError::InvalidOutput("non-UTF-8 stdout from locate-project"))?;
        let trimmed = stdout.trim_end_matches(['\r', '\n']);
        if trimmed.is_empty() {
            return Err(CargoToolError::InvalidOutput(
                "cargo locate-project emitted an empty path",
            ));
        }
        Ok(NormalizedPath::new(trimmed))
    }

    pub async fn build(&self, request: BuildRequest<'_>) -> Result<Output, CargoToolError> {
        self.execute_captured(CargoRequest::Build(request)).await
    }

    pub async fn build_status(
        &self,
        request: BuildRequest<'_>,
    ) -> Result<ExitStatus, CargoToolError> {
        let policy = self.policy();
        crate::core::tools::execute_status_async(
            &self.manifest,
            CargoRequest::Build(request),
            &policy,
        )
        .await
        .map_err(CargoToolError::Run)
    }

    pub async fn build_stream(
        &self,
        request: BuildRequest<'_>,
    ) -> Result<AsyncCommandStream, CargoToolError> {
        crate::core::tools::spawn_streaming(
            &self.manifest,
            CargoRequest::Build(request),
            self.policy(),
        )
        .map_err(CargoToolError::Run)
    }

    pub async fn build_watched(
        &self,
        request: BuildRequest<'_>,
        watchdog: &StreamWatchdogConfig,
    ) -> Result<WatchdogOutcome, CargoToolError> {
        crate::core::tools::execute_watched(
            &self.manifest,
            CargoRequest::Build(request),
            self.cancellation.clone(),
            watchdog,
        )
        .await
        .map_err(CargoToolError::Run)
    }

    pub async fn install(&self, request: InstallRequest<'_>) -> Result<Output, CargoToolError> {
        self.execute_captured(CargoRequest::Install(request)).await
    }

    pub async fn install_stream(
        &self,
        request: InstallRequest<'_>,
    ) -> Result<AsyncCommandStream, CargoToolError> {
        crate::core::tools::spawn_streaming(
            &self.manifest,
            CargoRequest::Install(request),
            self.policy(),
        )
        .map_err(CargoToolError::Run)
    }

    pub async fn install_watched(
        &self,
        request: InstallRequest<'_>,
        watchdog: &StreamWatchdogConfig,
    ) -> Result<WatchdogOutcome, CargoToolError> {
        crate::core::tools::execute_watched(
            &self.manifest,
            CargoRequest::Install(request),
            self.cancellation.clone(),
            watchdog,
        )
        .await
        .map_err(CargoToolError::Run)
    }

    pub async fn fetch(&self, request: FetchRequest<'_>) -> Result<Output, CargoToolError> {
        self.execute_captured(CargoRequest::Fetch(request)).await
    }

    pub async fn fetch_stream(
        &self,
        request: FetchRequest<'_>,
    ) -> Result<AsyncCommandStream, CargoToolError> {
        crate::core::tools::spawn_streaming(
            &self.manifest,
            CargoRequest::Fetch(request),
            self.policy(),
        )
        .map_err(CargoToolError::Run)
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
                other @ (CargoToolError::Run(_)
                | CargoToolError::MalformedMetadata(_)
                | CargoToolError::InvalidOutput(_)) => {
                    panic!("expected Exit, got {other:?}")
                }
            }
        });
    }

    #[test]
    fn locate_project_build_install_and_fetch_execute_async_with_cancel_and_exit_errors() {
        crate::core::tools::block_on_single_thread(async {
            let dir = kernal_api::fs::TemporaryDirectory::new().unwrap();
            let locate_ok = crate::core::tool_output::write_fake_tool(
                dir.path(),
                "fake-cargo-locate",
                "/workspace/Cargo.toml",
                "",
                0,
            );
            let located = Cargo::new(&locate_ok)
                .locate_project(LocateProjectRequest::WORKSPACE_PLAIN)
                .await
                .unwrap();
            assert_eq!(located.as_path(), Path::new("/workspace/Cargo.toml"));

            let locate_empty = crate::core::tool_output::write_fake_tool(
                dir.path(),
                "fake-cargo-locate-empty",
                "",
                "",
                0,
            );
            assert!(matches!(
                Cargo::new(&locate_empty)
                    .locate_project(LocateProjectRequest::WORKSPACE_PLAIN)
                    .await,
                Err(CargoToolError::InvalidOutput(_))
            ));

            let ok = crate::core::tool_output::write_fake_tool(
                dir.path(),
                "fake-cargo-ok",
                "built",
                "",
                0,
            );
            let build_out = Cargo::new(&ok)
                .build(BuildRequest::release())
                .await
                .unwrap();
            assert!(build_out.status.success());
            let install_out = Cargo::new(&ok)
                .install(InstallRequest {
                    crate_spec: InstallCrateSpec::Name("demo"),
                    version: None,
                    target: None,
                    locked: true,
                    profile: InstallProfile::Release,
                    bins: &[],
                    no_default_features: false,
                    features: None,
                    root: None,
                    force: false,
                })
                .await
                .unwrap();
            assert!(install_out.status.success());
            let fetch_out = Cargo::new(&ok)
                .fetch(FetchRequest::default())
                .await
                .unwrap();
            assert!(fetch_out.status.success());

            let stream = Cargo::new(&ok)
                .fetch_stream(FetchRequest::default())
                .await
                .unwrap();
            let outcome = stream.finish().await;
            assert!(outcome.exit_status().is_some_and(|s| s.success()));

            let token = CancellationToken::new();
            token.cancel();
            let cancelled = Cargo::new(&ok)
                .with_cancellation(token)
                .fetch(FetchRequest::default())
                .await
                .unwrap_err();
            assert!(matches!(cancelled, CargoToolError::Run(_)));
        });
    }

    #[test]
    fn cargo_async_ops_preserve_argv_env_and_bounded_deadlines() {
        if crate::platform::host::facts::os() == crate::platform::host::facts::HostOs::Windows {
            return;
        }

        crate::core::tools::block_on_single_thread(async {
            let dir = kernal_api::fs::TemporaryDirectory::new().unwrap();
            let probe = dir.path().join("fake-cargo-argv");
            std::fs::write(
                &probe,
                "#!/bin/sh\nprintf '%s|%s\n' \"$*\" \"$SOLDR_ALLOW_DYLINT_DRIVER_BUILD\"\n",
            )
            .unwrap();
            crate::platform::fs::permissions::make_executable(&probe).unwrap();

            let mut overlay = ToolEnvOverlay::new();
            overlay.set_key(crate::core::EnvKey::SoldrAllowDylintDriverBuild, "1");
            let overrides = [CargoConfigOverride::parse("net.offline=true").unwrap()];
            let out = Cargo::with_options(CargoOptions {
                executable: CargoExecutable::Path(&probe),
                env_overlay: Some(&overlay),
                ..CargoOptions::default()
            })
            .build(BuildRequest {
                profile: BuildProfile::Release,
                config_overrides: &overrides,
                ..BuildRequest::default()
            })
            .await
            .unwrap();
            let line = String::from_utf8_lossy(&out.stdout);
            assert!(
                line.contains("build --release --config net.offline=true|1"),
                "unexpected argv/env output: {line:?}"
            );

            let slow = dir.path().join("fake-cargo-slow");
            std::fs::write(&slow, "#!/bin/sh\nsleep 30\n").unwrap();
            crate::platform::fs::permissions::make_executable(&slow).unwrap();
            let timed_out = Cargo::with_options(CargoOptions {
                executable: CargoExecutable::Path(&slow),
                deadline: CargoDeadline::Custom(Duration::from_millis(120)),
                ..CargoOptions::default()
            })
            .fetch(FetchRequest::default())
            .await
            .unwrap_err();
            assert!(
                matches!(
                    timed_out,
                    CargoToolError::Run(SoldrError::CommandWait { .. })
                ),
                "expected bounded timeout Run error, got {timed_out:?}"
            );
        });
    }

    #[test]
    fn build_watchdog_detects_stall_after_child_closes_both_pipes() {
        use crate::core::installer_watchdog::InstallerWatchdogConfig;
        if crate::platform::host::facts::os() == crate::platform::host::facts::HostOs::Windows {
            return;
        }
        crate::core::tools::block_on_single_thread(async {
            let dir = kernal_api::fs::TemporaryDirectory::new().unwrap();
            let slow = dir.path().join("fake-cargo-closed-pipes");
            std::fs::write(&slow, "#!/bin/sh\nexec 1>&- 2>&-\nexec sleep 30\n").unwrap();
            crate::platform::fs::permissions::make_executable(&slow).unwrap();
            let config = StreamWatchdogConfig::capture(
                "cargo build",
                "fixture",
                InstallerWatchdogConfig::for_test(
                    Duration::from_millis(150),
                    Duration::from_secs(3),
                ),
            );
            let err = Cargo::new(&slow)
                .build_watched(BuildRequest::default(), &config)
                .await
                .unwrap_err();
            assert!(
                matches!(&err, CargoToolError::Run(SoldrError::CommandTimedOut { message }) if message.contains("stalled")),
                "{err:?}"
            );
        });
    }
}
