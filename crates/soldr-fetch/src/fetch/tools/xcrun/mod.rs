//! Typed macOS `xcrun` client (soldr#5519, soldr#5524, soldr#5548).

mod manifest;

use std::path::PathBuf;
use std::process::{ExitStatus, Output};
use std::time::Duration;

pub use manifest::{AppleSdkPlatform, XcrunOptions};
use manifest::{XcrunManifest, XcrunRequest};

use crate::fetch::tools::{execute, execute_async, stderr_excerpt, FetchToolRunError};

/// Structured failure from [`XcrunTool`].
#[derive(Debug, thiserror::Error)]
pub enum XcrunError {
    #[error("xcrun is only supported on macOS hosts")]
    UnsupportedHost,
    #[error("xcrun executable not found on PATH")]
    MissingTool,
    #[error("xcrun timed out after {timeout:?}")]
    TimedOut { timeout: Duration },
    #[error("xcrun exited with {status}: {stderr}")]
    Exit { status: ExitStatus, stderr: String },
    #[error("xcrun returned empty, non-UTF-8, or missing SDK directory")]
    InvalidOutput,
    #[error("xcrun I/O error: {source}")]
    Io {
        #[source]
        source: std::io::Error,
    },
}

impl From<FetchToolRunError> for XcrunError {
    fn from(error: FetchToolRunError) -> Self {
        match error {
            FetchToolRunError::MissingTool { .. } => Self::MissingTool,
            FetchToolRunError::TimedOut { timeout, .. } => Self::TimedOut { timeout },
            FetchToolRunError::Io { source, .. } => Self::Io { source },
        }
    }
}

/// Typed `xcrun` client backed by [`XcrunManifest`].
pub struct XcrunTool {
    manifest: XcrunManifest,
}

impl XcrunTool {
    #[must_use]
    pub fn new(options: XcrunOptions) -> Self {
        Self {
            manifest: XcrunManifest::new(options),
        }
    }

    /// Resolve the local Apple SDK directory synchronously.
    pub fn show_sdk_path(&self, platform: AppleSdkPlatform) -> Result<PathBuf, XcrunError> {
        ensure_macos()?;
        let out = execute(&self.manifest, XcrunRequest::ShowSdkPath(platform))?;
        decode_sdk_dir(out)
    }

    /// Resolve the local Apple SDK directory asynchronously without blocking
    /// the Tokio executor thread (soldr#5548).
    pub async fn show_sdk_path_async(
        &self,
        platform: AppleSdkPlatform,
    ) -> Result<PathBuf, XcrunError> {
        ensure_macos()?;
        let out = execute_async(&self.manifest, XcrunRequest::ShowSdkPath(platform)).await?;
        decode_sdk_dir(out)
    }
}

fn ensure_macos() -> Result<(), XcrunError> {
    if crate::platform::host::facts::os() != crate::platform::host::facts::HostOs::MacOs {
        return Err(XcrunError::UnsupportedHost);
    }
    Ok(())
}

fn decode_sdk_dir(out: Output) -> Result<PathBuf, XcrunError> {
    if !out.status.success() {
        return Err(XcrunError::Exit {
            status: out.status,
            stderr: stderr_excerpt(&out.stderr),
        });
    }
    let path_str = String::from_utf8(out.stdout).map_err(|_| XcrunError::InvalidOutput)?;
    let trimmed = path_str.trim();
    if trimmed.is_empty() {
        return Err(XcrunError::InvalidOutput);
    }
    let path = PathBuf::from(trimmed);
    if !path.is_dir() {
        return Err(XcrunError::InvalidOutput);
    }
    Ok(path)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn xcrun_reports_unsupported_host_off_macos() {
        if crate::platform::host::facts::os() == crate::platform::host::facts::HostOs::MacOs {
            return;
        }
        let xcrun = XcrunTool::new(XcrunOptions::default());
        assert!(matches!(
            xcrun.show_sdk_path(AppleSdkPlatform::Default),
            Err(XcrunError::UnsupportedHost)
        ));
    }

    #[test]
    fn decode_sdk_dir_rejects_empty_and_missing_directories() {
        let dir = kernal_api::fs::TemporaryDirectory::new().unwrap();
        let ok_status = success_status();
        let valid = decode_sdk_dir(Output {
            status: ok_status,
            stdout: format!("{}\n", dir.path().display()).into_bytes(),
            stderr: Vec::new(),
        })
        .unwrap();
        assert_eq!(valid, dir.path());

        let missing = decode_sdk_dir(Output {
            status: ok_status,
            stdout: b"/definitely/nonexistent/soldr-sdk-5519\n".to_vec(),
            stderr: Vec::new(),
        });
        assert!(matches!(missing, Err(XcrunError::InvalidOutput)));
    }

    fn success_status() -> ExitStatus {
        std::process::Command::new(std::env::current_exe().unwrap())
            .arg("--list")
            .output()
            .unwrap()
            .status
    }
}
