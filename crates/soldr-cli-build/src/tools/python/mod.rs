//! Typed client for Python interpreter invocations (soldr#5518).

mod manifest;

use std::ffi::OsString;
use std::process::{Command, ExitStatus};

use soldr_core::core::EnvKey;

use crate::tools::{
    execute_async, execute_status_async, RenderedArgv, TimeoutProfile, ToolError, ToolManifest as _,
};

pub use manifest::{BundleBinsStageRequest, PythonModule, PythonOptions, PythonRequest};

/// Parsed Python version reported by `python --version`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PythonVersionInfo {
    pub major: u32,
    pub minor: u32,
    pub patch: u32,
}

/// Typed client for Python interpreter operations.
pub struct PythonTool {
    manifest: manifest::Manifest,
}

impl PythonTool {
    pub fn new(options: PythonOptions) -> Self {
        Self {
            manifest: manifest::Manifest::new(options),
        }
    }

    pub fn plan_command(&self, request: PythonRequest<'_>) -> Command {
        self.manifest.render(request)
    }

    pub fn plan_argv(&self, request: PythonRequest<'_>) -> RenderedArgv {
        RenderedArgv::from_command(&self.manifest.render(request))
    }

    /// Probe `python --version` and decode `Python X.Y.Z`.
    pub async fn probe_version(&self) -> Result<PythonVersionInfo, ToolError> {
        let output = execute_async(&self.manifest, PythonRequest::Version).await?;
        if !output.status.success() {
            return Err(ToolError::UnexpectedExit {
                context: "python --version",
                status: output.status,
                stdout: String::from_utf8_lossy(&output.stdout).into_owned(),
                stderr: String::from_utf8_lossy(&output.stderr).into_owned(),
            });
        }
        let combined = if output.stdout.is_empty() {
            String::from_utf8_lossy(&output.stderr)
        } else {
            String::from_utf8_lossy(&output.stdout)
        };
        parse_python_version(&combined).ok_or_else(|| ToolError::MalformedOutput {
            context: "python --version",
            detail: format!("could not parse `Python X.Y.Z` from {combined:?}"),
        })
    }

    /// Execute a request inheriting stdio and returning its exit status.
    pub async fn run_status(&self, request: PythonRequest<'_>) -> Result<ExitStatus, ToolError> {
        execute_status_async(&self.manifest, request).await
    }
}

/// Ordered interpreter candidates: `$PYO3_PYTHON` (when non-empty), `python3`,
/// then `python`.
pub fn default_interpreter_candidates() -> Vec<OsString> {
    let mut candidates = Vec::new();
    if let Some(explicit) = EnvKey::Pyo3Python
        .get_os()
        .filter(|value| !value.is_empty())
    {
        candidates.push(explicit);
    }
    candidates.push(OsString::from("python3"));
    candidates.push(OsString::from("python"));
    candidates
}

/// Stage `bundle-bins` by trying each Python interpreter candidate in order.
/// Continues only when an interpreter is missing (`NotFound`); fails fast on
/// non-zero exit, timeout, or other I/O errors so primary errors are never lost.
pub async fn stage_bundle_bins_with_candidates(
    candidates: &[OsString],
    request: BundleBinsStageRequest<'_>,
) -> Result<(), ToolError> {
    for candidate in candidates {
        let tool = PythonTool::new(
            PythonOptions::new(candidate.clone())
                .with_self_spawn_edge(true)
                .with_timeout(TimeoutProfile::LongChild),
        );
        match tool
            .run_status(PythonRequest::StageBundleBins(request))
            .await
        {
            Ok(status) if status.success() => return Ok(()),
            Ok(status) => {
                let argv = tool
                    .plan_argv(PythonRequest::StageBundleBins(request))
                    .to_utf8_argv()
                    .unwrap_or_else(|_| vec![candidate.to_string_lossy().into_owned()]);
                return Err(ToolError::UnexpectedExit {
                    context: "python _bundle_bins.py stage",
                    status,
                    stdout: String::new(),
                    stderr: format!("command `{}` failed", argv.join(" ")),
                });
            }
            Err(ToolError::NotFound { .. }) => continue,
            Err(
                err @ (ToolError::Timeout { .. }
                | ToolError::Cancelled { .. }
                | ToolError::UnexpectedExit { .. }
                | ToolError::MalformedOutput { .. }
                | ToolError::InvalidInput { .. }
                | ToolError::Io { .. }),
            ) => return Err(err),
        }
    }
    Err(ToolError::NotFound {
        context: "python _bundle_bins.py stage",
        program: std::path::PathBuf::from("python3"),
    })
}

/// Parse `Python X.Y.Z` (or `Python X.Y.Zrc1`) from `python --version`.
pub fn parse_python_version(raw: &str) -> Option<PythonVersionInfo> {
    let token = raw
        .trim()
        .strip_prefix("Python ")?
        .split_whitespace()
        .next()?;
    let mut parts = token.split('.');
    let major = parts.next()?.parse::<u32>().ok()?;
    let minor = parts.next()?.parse::<u32>().ok()?;
    let patch_raw = parts.next()?;
    let patch_digits: String = patch_raw.chars().take_while(char::is_ascii_digit).collect();
    let patch = patch_digits.parse::<u32>().ok()?;
    Some(PythonVersionInfo {
        major,
        minor,
        patch,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_standard_and_prerelease_python_versions() {
        assert_eq!(
            parse_python_version("Python 3.13.2\n"),
            Some(PythonVersionInfo {
                major: 3,
                minor: 13,
                patch: 2
            })
        );
        assert_eq!(
            parse_python_version("Python 3.12.0rc1\n"),
            Some(PythonVersionInfo {
                major: 3,
                minor: 12,
                patch: 0
            })
        );
        assert_eq!(parse_python_version("PyPy 7.3\n"), None);
        assert_eq!(parse_python_version("Python not-a-version\n"), None);
    }

    #[kernal_api::rt::tokio::test(crate = "kernal_api::rt::tokio")]
    async fn missing_candidates_return_not_found() {
        let missing = [OsString::from("soldr-nonexistent-python-binary-5518")];
        let req = BundleBinsStageRequest {
            script: std::path::Path::new("/tmp/s.py"),
            wheel: std::path::Path::new("/tmp/a.whl"),
            pyproject: std::path::Path::new("/tmp/pyproject.toml"),
            soldr: std::path::Path::new("/bin/soldr"),
            manifest_path: None,
            target: None,
            profile_args: &[],
        };
        let err = stage_bundle_bins_with_candidates(&missing, req)
            .await
            .expect_err("must fail");
        assert!(matches!(err, ToolError::NotFound { .. }));
    }
}
