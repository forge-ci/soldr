//! Typed client for `uv` and `uvx` invocations (soldr#5518).

mod manifest;

use std::process::{Command, ExitStatus};

use crate::tools::{
    execute_async, execute_status_async, RenderedArgv, ToolError, ToolManifest as _,
};

pub use manifest::{
    BaselineMode, NonFlagPath, PackageReq, PinnedToolOp, PrecheckScope, RuffSelectMode, UvOptions,
    UvRequest,
};

/// Typed client for `uv` and `uvx` tool operations.
pub struct UvTool {
    manifest: manifest::Manifest,
}

impl UvTool {
    pub fn new(options: UvOptions) -> Self {
        Self {
            manifest: manifest::Manifest::new(options),
        }
    }

    pub fn plan_command(&self, request: UvRequest<'_>) -> Command {
        self.manifest.render(request)
    }

    pub fn plan_argv(&self, request: UvRequest<'_>) -> RenderedArgv {
        RenderedArgv::from_command(&self.manifest.render(request))
    }

    pub async fn run_status(&self, request: UvRequest<'_>) -> Result<ExitStatus, ToolError> {
        execute_status_async(&self.manifest, request).await
    }

    /// Probe `uv --version` and parse the version token (`uv X.Y.Z ...`).
    pub async fn probe_version(&self) -> Result<String, ToolError> {
        let output = execute_async(&self.manifest, UvRequest::Version).await?;
        if !output.status.success() {
            return Err(ToolError::UnexpectedExit {
                context: "uv --version",
                status: output.status,
                stdout: String::from_utf8_lossy(&output.stdout).into_owned(),
                stderr: String::from_utf8_lossy(&output.stderr).into_owned(),
            });
        }
        let stdout = String::from_utf8_lossy(&output.stdout);
        parse_uv_version(&stdout).ok_or_else(|| ToolError::MalformedOutput {
            context: "uv --version",
            detail: format!("expected `uv <semver>`, got {stdout:?}"),
        })
    }
}

/// Parse `uv 0.6.14 (commit date)` -> `Some("0.6.14")`.
pub fn parse_uv_version(raw: &str) -> Option<String> {
    let token = raw.trim().strip_prefix("uv ")?.split_whitespace().next()?;
    semver::Version::parse(token).ok()?;
    Some(token.to_owned())
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::tools::GitHubPin;

    #[test]
    fn parses_uv_version_and_rejects_malformed_output() {
        assert_eq!(
            parse_uv_version("uv 0.7.12 (abcdef 2026-01-01)\n"),
            Some("0.7.12".to_owned())
        );
        assert_eq!(parse_uv_version("uvx 0.7.12\n"), None);
        assert_eq!(parse_uv_version("uv not-semver\n"), None);
    }

    #[test]
    fn plan_argv_normalizes_redundant_local_gate_prefix() {
        let tool = UvTool::new(UvOptions::default());
        let pin = GitHubPin::parse("o/r@abc").expect("pin");
        let forwarded = vec![
            "local-gate".to_owned(),
            "--lane".to_owned(),
            "rust".to_owned(),
        ];
        let argv = tool
            .plan_argv(UvRequest::UvxCiLintLocalGate {
                pin: &pin,
                forwarded_args: &forwarded,
            })
            .to_utf8_argv()
            .expect("utf8");
        assert_eq!(
            argv,
            [
                "uvx",
                "--with",
                "pyyaml",
                "--from",
                "git+https://github.com/o/r@abc",
                "ci-lint",
                "local-gate",
                "run",
                "--lane",
                "rust",
            ]
        );
    }
}
