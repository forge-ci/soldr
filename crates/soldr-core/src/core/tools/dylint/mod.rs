//! Typed `dylint-driver` and `cargo-dylint` operations.

mod manifest;

use std::ffi::{OsStr, OsString};
use std::path::{Path, PathBuf};
use std::process::{ExitStatus, Output};
use std::time::Duration;

use crate::core::tools::async_transport::{AsyncCommandPolicy, CancellationToken};
use crate::core::tools::cargo::{FeatureSelection, OfflinePolicy, PackageScope, TargetFilter};
use crate::core::tools::{ToolManifest as _, ToolchainHomePolicy};
use crate::core::{EnvKey, SoldrError};

/// Validated runtime loader search-path entry (`PATH`, `LD_LIBRARY_PATH`, or
/// `DYLD_LIBRARY_PATH`) applied by [`DylintDriver`] before spawning
/// `dylint-driver` (`soldr#5729`).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct DylintDriverRuntimeEnv {
    key: EnvKey,
    value: OsString,
}

impl DylintDriverRuntimeEnv {
    /// Prepend `directories` ahead of any existing process value of `key`,
    /// returning a validated environment entry ready for `DylintDriverOptions`.
    pub fn prepend_paths(key: EnvKey, directories: &[&Path]) -> Result<Self, SoldrError> {
        let existing = key.get_os();
        let existing_dirs = existing
            .as_deref()
            .map(std::env::split_paths)
            .into_iter()
            .flatten();
        let joined_entries: Vec<OsString> = directories
            .iter()
            .map(|dir| dir.as_os_str().to_os_string())
            .chain(existing_dirs.map(PathBuf::into_os_string))
            .collect();
        let joined =
            std::env::join_paths(joined_entries.iter().map(Path::new)).map_err(|error| {
                SoldrError::InvalidConfiguration {
                    message: format!("failed to construct Dylint {}: {error}", key.name()),
                }
            })?;
        Ok(Self { key, value: joined })
    }

    #[must_use]
    pub const fn key(&self) -> EnvKey {
        self.key
    }

    #[must_use]
    pub fn value(&self) -> &OsStr {
        &self.value
    }
}

#[derive(Clone, Copy, Debug)]
pub struct DylintDriverOptions<'a> {
    pub executable: &'a Path,
    pub deadline: Duration,
    pub runtime_env: Option<&'a DylintDriverRuntimeEnv>,
}

impl<'a> DylintDriverOptions<'a> {
    pub fn new(executable: &'a Path) -> Self {
        Self {
            executable,
            deadline: crate::platform::wait::PROBE,
            runtime_env: None,
        }
    }
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum DriverRequest {
    Version,
}

#[derive(Clone, Debug, PartialEq, Eq)]
pub struct DylintDriverBanner {
    pub raw: String,
    pub version_line: String,
}

impl DylintDriverBanner {
    pub fn parse(raw: &str) -> Result<Self, DylintError> {
        let trimmed = raw.trim();
        let version_line = trimmed
            .lines()
            .next()
            .map(str::trim)
            .filter(|line| !line.is_empty())
            .ok_or(DylintError::InvalidOutput("empty dylint-driver -V output"))?;
        Ok(Self {
            raw: trimmed.to_owned(),
            version_line: version_line.to_owned(),
        })
    }
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum CargoDylintExecutable<'a> {
    #[default]
    Ambient,
    Path(&'a Path),
}

#[derive(Clone, Copy, Debug)]
pub struct CargoDylintOptions<'a> {
    pub executable: CargoDylintExecutable<'a>,
    pub working_dir: Option<&'a Path>,
    pub homes: ToolchainHomePolicy<'a>,
    pub deadline: Duration,
}

impl Default for CargoDylintOptions<'_> {
    fn default() -> Self {
        Self {
            executable: CargoDylintExecutable::Ambient,
            working_dir: None,
            homes: ToolchainHomePolicy::Inherit,
            deadline: crate::platform::wait::LONG_CHILD,
        }
    }
}

#[derive(Clone, Debug, Default)]
pub struct DylintRunRequest<'a> {
    pub libs: &'a [String],
    pub all_libs: bool,
    pub lib_paths: &'a [PathBuf],
    pub no_build: bool,
    pub no_metadata: bool,
    pub package_scope: PackageScope<'a>,
    pub target_filter: TargetFilter<'a>,
    pub target: Option<&'a str>,
    pub features: FeatureSelection,
    pub offline: OfflinePolicy,
    pub manifest_path: Option<&'a Path>,
}

#[derive(Clone, Debug, Default)]
pub struct DylintListRequest<'a> {
    pub libs: &'a [String],
    pub all_libs: bool,
    pub lib_paths: &'a [PathBuf],
}

/// Typed probe invocations for validating a PATH-supplied `cargo-dylint` binary
/// (`soldr#5012`, `soldr#5716`).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum CargoDylintProbe {
    DylintVersion,
    BareVersion,
    Help,
}

#[derive(Clone, Debug)]
pub enum CargoDylintRequest<'a> {
    Run(DylintRunRequest<'a>),
    List(DylintListRequest<'a>),
    Probe(CargoDylintProbe),
}

#[derive(Debug)]
pub enum DylintError {
    InvalidOutput(&'static str),
    Run(SoldrError),
    Exit { status: ExitStatus, stderr: String },
}

impl std::fmt::Display for DylintError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::InvalidOutput(reason) => write!(f, "malformed Dylint output: {reason}"),
            Self::Run(error) => error.fmt(f),
            Self::Exit { status, stderr } => {
                if stderr.is_empty() {
                    write!(f, "Dylint failed ({status})")
                } else {
                    write!(f, "Dylint failed ({status}): {stderr}")
                }
            }
        }
    }
}

impl std::error::Error for DylintError {}

pub struct DylintDriver<'a> {
    manifest: manifest::DriverManifest<'a>,
    cancellation: Option<CancellationToken>,
}

impl<'a> DylintDriver<'a> {
    pub fn new(executable: &'a Path) -> Self {
        Self {
            manifest: manifest::DriverManifest::new(DylintDriverOptions::new(executable)),
            cancellation: None,
        }
    }

    pub fn with_options(options: DylintDriverOptions<'a>) -> Self {
        Self {
            manifest: manifest::DriverManifest::new(options),
            cancellation: None,
        }
    }

    #[must_use]
    pub fn with_cancellation(mut self, token: CancellationToken) -> Self {
        self.cancellation = Some(token);
        self
    }

    pub async fn probe_version(&self) -> Result<DylintDriverBanner, DylintError> {
        let mut policy = AsyncCommandPolicy::new(self.manifest.deadline());
        if let Some(token) = &self.cancellation {
            policy = policy.with_cancellation(token.clone());
        }
        let out =
            crate::core::tools::execute_async(&self.manifest, DriverRequest::Version, &policy)
                .await
                .map_err(DylintError::Run)?;
        if !out.status.success() {
            return Err(DylintError::Exit {
                status: out.status,
                stderr: String::from_utf8_lossy(&out.stderr).trim().to_owned(),
            });
        }
        let stdout = String::from_utf8(out.stdout)
            .map_err(|_| DylintError::InvalidOutput("non-UTF-8 stdout from dylint-driver"))?;
        DylintDriverBanner::parse(&stdout)
    }
}

pub struct CargoDylint<'a> {
    manifest: manifest::CargoDylintManifest<'a>,
    cancellation: Option<CancellationToken>,
}

impl<'a> CargoDylint<'a> {
    pub fn new(executable: &'a Path) -> Self {
        Self::with_options(CargoDylintOptions {
            executable: CargoDylintExecutable::Path(executable),
            ..CargoDylintOptions::default()
        })
    }

    pub fn with_options(options: CargoDylintOptions<'a>) -> Self {
        Self {
            manifest: manifest::CargoDylintManifest::new(options),
            cancellation: None,
        }
    }

    #[must_use]
    pub fn with_cancellation(mut self, token: CancellationToken) -> Self {
        self.cancellation = Some(token);
        self
    }

    fn policy(&self) -> AsyncCommandPolicy {
        let mut policy = AsyncCommandPolicy::new(self.manifest.deadline());
        if let Some(token) = &self.cancellation {
            policy = policy.with_cancellation(token.clone());
        }
        policy
    }

    pub async fn probe(
        &self,
        probe: CargoDylintProbe,
        context: &str,
        stderr: &mut Vec<u8>,
    ) -> Result<Output, SoldrError> {
        crate::core::tool_output::capture_small_tool_with_sinks_async(
            self.manifest.render(CargoDylintRequest::Probe(probe)),
            context,
            Some(self.manifest.deadline()),
            crate::core::tool_output::ToolSinks::process(stderr),
        )
        .await
    }

    pub async fn run(&self, request: DylintRunRequest<'_>) -> Result<Output, DylintError> {
        let policy = self.policy();
        crate::core::tools::execute_async(&self.manifest, CargoDylintRequest::Run(request), &policy)
            .await
            .map_err(DylintError::Run)
    }

    pub async fn list(&self, request: DylintListRequest<'_>) -> Result<Output, DylintError> {
        let policy = self.policy();
        crate::core::tools::execute_async(
            &self.manifest,
            CargoDylintRequest::List(request),
            &policy,
        )
        .await
        .map_err(DylintError::Run)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn synthetic_fake_driver_banner_parses_and_surfaces_failures() {
        crate::core::tools::block_on_single_thread(async {
            let dir = kernal_api::fs::TemporaryDirectory::new().unwrap();
            let ok = crate::core::tool_output::write_fake_tool(
                dir.path(),
                "fake-dylint-driver",
                "dylint-driver 6.8.0",
                "",
                0,
            );
            let runtime_env =
                DylintDriverRuntimeEnv::prepend_paths(EnvKey::LdLibraryPath, &[dir.path()])
                    .expect("runtime env");
            let banner = DylintDriver::with_options(DylintDriverOptions {
                executable: &ok,
                deadline: Duration::from_secs(5),
                runtime_env: Some(&runtime_env),
            })
            .probe_version()
            .await
            .unwrap();
            assert_eq!(banner.version_line, "dylint-driver 6.8.0");

            let fail = crate::core::tool_output::write_fake_tool(
                dir.path(),
                "fake-dylint-driver-fail",
                "",
                "missing librustc_driver",
                127,
            );
            let err = DylintDriver::new(&fail).probe_version().await.unwrap_err();
            match err {
                DylintError::Exit { status, stderr } => {
                    assert_eq!(status.code(), Some(127));
                    assert!(stderr.contains("missing librustc_driver"));
                }
                other @ (DylintError::InvalidOutput(_) | DylintError::Run(_)) => {
                    panic!("expected Exit, got {other:?}")
                }
            }

            let token = CancellationToken::new();
            token.cancel();
            let cancelled = DylintDriver::new(&ok)
                .with_cancellation(token)
                .probe_version()
                .await
                .unwrap_err();
            assert!(matches!(cancelled, DylintError::Run(_)));
        });
    }

    #[test]
    fn driver_probe_applies_runtime_env_and_enforces_bounded_deadline() {
        if crate::platform::host::facts::os() == crate::platform::host::facts::HostOs::Windows {
            return;
        }

        crate::core::tools::block_on_single_thread(async {
            let dir = kernal_api::fs::TemporaryDirectory::new().unwrap();
            let echo_env = dir.path().join("fake-dylint-env");
            std::fs::write(
                &echo_env,
                "#!/bin/sh\necho \"dylint-driver 6.8.0 $LD_LIBRARY_PATH\"\n",
            )
            .unwrap();
            crate::platform::fs::permissions::make_executable(&echo_env).unwrap();
            let sentinel = dir.path().join("sentinel-lib-dir");
            let runtime_env =
                DylintDriverRuntimeEnv::prepend_paths(EnvKey::LdLibraryPath, &[sentinel.as_path()])
                    .unwrap();
            let banner = DylintDriver::with_options(DylintDriverOptions {
                executable: &echo_env,
                deadline: Duration::from_secs(5),
                runtime_env: Some(&runtime_env),
            })
            .probe_version()
            .await
            .unwrap();
            assert!(
                banner
                    .version_line
                    .contains(&sentinel.display().to_string()),
                "expected runtime env in probe output: {:?}",
                banner.version_line
            );

            let slow = dir.path().join("fake-dylint-slow");
            std::fs::write(&slow, "#!/bin/sh\nsleep 30\n").unwrap();
            crate::platform::fs::permissions::make_executable(&slow).unwrap();
            let err = DylintDriver::with_options(DylintDriverOptions {
                executable: &slow,
                deadline: Duration::from_millis(120),
                runtime_env: None,
            })
            .probe_version()
            .await
            .unwrap_err();
            assert!(
                matches!(err, DylintError::Run(SoldrError::CommandWait { .. })),
                "expected bounded timeout Run error, got {err:?}"
            );
        });
    }
}
