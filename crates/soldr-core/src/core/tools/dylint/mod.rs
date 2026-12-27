//! Typed `dylint-driver` and `cargo-dylint` operations.

pub mod manifest;

use std::path::{Path, PathBuf};
use std::process::{Command, ExitStatus};
use std::time::Duration;

use crate::core::tools::async_transport::AsyncCommandPolicy;
use crate::core::tools::cargo::{FeatureSelection, OfflinePolicy, PackageScope, TargetFilter};
use crate::core::tools::{ToolManifest as _, ToolchainHomePolicy};
use crate::core::SoldrError;

#[derive(Clone, Copy, Debug)]
pub struct DylintDriverOptions<'a> {
    pub executable: &'a Path,
    pub deadline: Duration,
}

impl<'a> DylintDriverOptions<'a> {
    pub fn new(executable: &'a Path) -> Self {
        Self {
            executable,
            deadline: crate::platform::wait::PROBE,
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
    pub extra_cargo_args: &'a [String],
}

#[derive(Clone, Debug, Default)]
pub struct DylintListRequest<'a> {
    pub libs: &'a [String],
    pub all_libs: bool,
    pub lib_paths: &'a [PathBuf],
}

#[derive(Clone, Debug)]
pub enum CargoDylintRequest<'a> {
    Run(DylintRunRequest<'a>),
    List(DylintListRequest<'a>),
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
}

impl<'a> DylintDriver<'a> {
    pub fn new(executable: &'a Path) -> Self {
        Self {
            manifest: manifest::DriverManifest::new(DylintDriverOptions::new(executable)),
        }
    }

    pub fn with_options(options: DylintDriverOptions<'a>) -> Self {
        Self {
            manifest: manifest::DriverManifest::new(options),
        }
    }

    pub fn render_version_probe(&self) -> Command {
        self.manifest.render(DriverRequest::Version)
    }

    pub async fn probe_version(&self) -> Result<DylintDriverBanner, DylintError> {
        let policy = AsyncCommandPolicy::new(self.manifest.deadline());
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
        }
    }

    pub fn render_request(&self, request: CargoDylintRequest<'_>) -> Command {
        self.manifest.render(request)
    }
}

pub fn render_driver_version_probe(executable: &Path) -> Command {
    manifest::render_driver_version_probe(executable)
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
                "dylint-driver 6.6.0",
                "",
                0,
            );
            let banner = DylintDriver::new(&ok).probe_version().await.unwrap();
            assert_eq!(banner.version_line, "dylint-driver 6.6.0");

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
        });
    }
}
