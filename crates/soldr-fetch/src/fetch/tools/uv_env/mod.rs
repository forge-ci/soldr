//! Typed `uv` isolated environment client (soldr#5519, soldr#5524, soldr#5548,
//! soldr#5661).

mod manifest;

use std::path::Path;
use std::process::ExitStatus;
use std::time::Duration;

use soldr_core::core::tools::async_transport::AsyncCommandPolicy;
use soldr_core::core::SoldrPaths;

pub use manifest::{PyPiRequirement, PythonVersion};
use manifest::{UvEnvManifest, UvEnvRequest};

use crate::fetch::tools::{
    execute_status_async, FetchToolRunError, SafeToolPath, SafeToolPathError, ToolManifest,
};

/// Structured failure from [`UvEnvTool`].
#[derive(Debug, thiserror::Error)]
pub enum UvEnvError {
    #[error("{label}: invalid input: {reason}")]
    InvalidInput { label: &'static str, reason: String },
    #[error("{label}: failed to spawn {uv}: {source}")]
    Spawn {
        label: &'static str,
        uv: String,
        #[source]
        source: std::io::Error,
    },
    #[error("{label}: timed out after {timeout:?} (uv: {uv})")]
    TimedOut {
        label: &'static str,
        timeout: Duration,
        uv: String,
    },
    #[error("{label}: cancelled (uv: {uv})")]
    Cancelled { label: &'static str, uv: String },
    #[error("{label} exited with {status} (uv: {uv})")]
    Exit {
        label: &'static str,
        status: ExitStatus,
        uv: String,
    },
}

/// Typed `uv` environment provisioner backed by [`UvEnvManifest`].
pub struct UvEnvTool {
    uv_display: String,
    manifest: UvEnvManifest,
}

impl UvEnvTool {
    #[must_use]
    pub fn new(uv_exe: &Path, paths: &SoldrPaths) -> Self {
        Self {
            uv_display: uv_exe.display().to_string(),
            manifest: UvEnvManifest::new(uv_exe, paths),
        }
    }

    /// Create an isolated venv inheriting stdout/stderr so download progress
    /// remains visible.
    pub async fn create_venv(
        &self,
        python: &PythonVersion,
        env_dir: &Path,
    ) -> Result<(), UvEnvError> {
        let safe_dir = SafeToolPath::parse_non_flag(env_dir).map_err(|e: SafeToolPathError| {
            UvEnvError::InvalidInput {
                label: "uv venv",
                reason: e.to_string(),
            }
        })?;
        self.run_inherited_async(
            UvEnvRequest::CreateVenv {
                python,
                env_dir: &safe_dir,
            },
            "uv venv",
        )
        .await
    }

    /// Install one pinned PyPI package into an isolated venv inheriting
    /// stdout/stderr so download progress remains visible.
    pub async fn pip_install(
        &self,
        env_python: &Path,
        requirement: &PyPiRequirement,
    ) -> Result<(), UvEnvError> {
        let safe_py =
            SafeToolPath::parse_non_flag(env_python).map_err(|e: SafeToolPathError| {
                UvEnvError::InvalidInput {
                    label: "uv pip install",
                    reason: e.to_string(),
                }
            })?;
        self.run_inherited_async(
            UvEnvRequest::PipInstall {
                env_python: &safe_py,
                requirement,
            },
            "uv pip install",
        )
        .await
    }

    async fn run_inherited_async(
        &self,
        request: UvEnvRequest<'_>,
        label: &'static str,
    ) -> Result<(), UvEnvError> {
        let policy = AsyncCommandPolicy::new(self.manifest.deadline());
        let status = execute_status_async(&self.manifest, request, &policy)
            .await
            .map_err(|err| match err {
                FetchToolRunError::MissingTool { .. } => UvEnvError::Spawn {
                    label,
                    uv: self.uv_display.clone(),
                    source: std::io::Error::new(
                        std::io::ErrorKind::NotFound,
                        "uv executable not found",
                    ),
                },
                FetchToolRunError::TimedOut { timeout, .. } => UvEnvError::TimedOut {
                    label,
                    timeout,
                    uv: self.uv_display.clone(),
                },
                FetchToolRunError::Cancelled { .. } => UvEnvError::Cancelled {
                    label,
                    uv: self.uv_display.clone(),
                },
                FetchToolRunError::Io { source, .. } => UvEnvError::Spawn {
                    label,
                    uv: self.uv_display.clone(),
                    source,
                },
            })?;
        if !status.success() {
            return Err(UvEnvError::Exit {
                label,
                status,
                uv: self.uv_display.clone(),
            });
        }
        Ok(())
    }

    #[cfg(test)]
    pub(crate) fn render_venv_for_test(
        &self,
        python: &PythonVersion,
        env_dir: &Path,
    ) -> std::process::Command {
        let safe_dir = SafeToolPath::parse_non_flag(env_dir).expect("valid test env_dir");
        self.manifest.render(UvEnvRequest::CreateVenv {
            python,
            env_dir: &safe_dir,
        })
    }
}
