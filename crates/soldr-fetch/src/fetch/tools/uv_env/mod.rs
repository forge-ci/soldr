//! Typed `uv` isolated environment client (soldr#5519, soldr#5524, soldr#5548).

mod manifest;

use std::path::Path;
use std::process::ExitStatus;

use soldr_core::core::SoldrPaths;

pub use manifest::{PyPiRequirement, PythonVersion};
use manifest::{UvEnvManifest, UvEnvRequest};

use crate::fetch::tools::{SafeToolPath, SafeToolPathError, ToolManifest};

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
    pub fn create_venv(&self, python: &PythonVersion, env_dir: &Path) -> Result<(), UvEnvError> {
        let safe_dir = SafeToolPath::parse_non_flag(env_dir).map_err(|e: SafeToolPathError| {
            UvEnvError::InvalidInput {
                label: "uv venv",
                reason: e.to_string(),
            }
        })?;
        self.run_inherited(
            UvEnvRequest::CreateVenv {
                python,
                env_dir: &safe_dir,
            },
            "uv venv",
        )
    }

    /// Install one pinned PyPI package into an isolated venv inheriting
    /// stdout/stderr so download progress remains visible.
    pub fn pip_install(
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
        self.run_inherited(
            UvEnvRequest::PipInstall {
                env_python: &safe_py,
                requirement,
            },
            "uv pip install",
        )
    }

    /// Async wrapper for [`Self::create_venv`] avoiding executor blocking
    /// (soldr#5548).
    pub async fn create_venv_async(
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
        let cmd = self.manifest.render(UvEnvRequest::CreateVenv {
            python,
            env_dir: &safe_dir,
        });
        let timeout = self.manifest.deadline();
        let uv_display = self.uv_display.clone();
        run_status_async(cmd, timeout, "uv venv", uv_display).await
    }

    /// Async wrapper for [`Self::pip_install`] avoiding executor blocking
    /// (soldr#5548).
    pub async fn pip_install_async(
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
        let cmd = self.manifest.render(UvEnvRequest::PipInstall {
            env_python: &safe_py,
            requirement,
        });
        let timeout = self.manifest.deadline();
        let uv_display = self.uv_display.clone();
        run_status_async(cmd, timeout, "uv pip install", uv_display).await
    }

    fn run_inherited(
        &self,
        request: UvEnvRequest<'_>,
        label: &'static str,
    ) -> Result<(), UvEnvError> {
        let mut command = self.manifest.render(request);
        let status = crate::platform::wait::status_for(&mut command, self.manifest.deadline())
            .map_err(|source| UvEnvError::Spawn {
                label,
                uv: self.uv_display.clone(),
                source,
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

async fn run_status_async(
    mut command: std::process::Command,
    timeout: std::time::Duration,
    label: &'static str,
    uv_display: String,
) -> Result<(), UvEnvError> {
    let uv_for_err = uv_display.clone();
    let status = kernal_api::rt::tokio::task::spawn_blocking(move || {
        crate::platform::wait::status_for(&mut command, timeout)
    })
    .await
    .map_err(|err| UvEnvError::Spawn {
        label,
        uv: uv_for_err.clone(),
        source: std::io::Error::other(format!("blocking uv task failed: {err}")),
    })?
    .map_err(|source| UvEnvError::Spawn {
        label,
        uv: uv_for_err,
        source,
    })?;
    if !status.success() {
        return Err(UvEnvError::Exit {
            label,
            status,
            uv: uv_display,
        });
    }
    Ok(())
}
