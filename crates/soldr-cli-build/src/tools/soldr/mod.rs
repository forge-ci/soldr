//! Typed client for self-invoked `soldr` subprocesses (soldr#5518).
//!
//! All executable names, fixed flags, and environment policies are rendered
//! exclusively by [`manifest`].

mod manifest;

use std::path::Path;
use std::process::Command;

use semver::Version;

use crate::tools::{execute_async, RenderedArgv, ToolError, ToolManifest as _};

pub use manifest::{CacheMode, EnvTrust, SoldrOptions, SoldrRequest, WrapperPolicy};

/// Repository- or binary-bound client for self-invoked `soldr` operations.
pub struct SoldrTool {
    manifest: manifest::Manifest,
}

impl SoldrTool {
    pub fn new(options: SoldrOptions) -> Self {
        Self {
            manifest: manifest::Manifest::new(options),
        }
    }

    pub fn binary(&self) -> &Path {
        self.manifest.binary()
    }

    /// Render a typed [`SoldrRequest`] into a policy-enforced [`Command`].
    pub fn plan_command(&self, request: SoldrRequest<'_>) -> Command {
        self.manifest.render(request)
    }

    /// Render a typed [`SoldrRequest`] into pure OS-native argv for inspection
    /// or serialization into attestation plans.
    pub fn plan_argv(&self, request: SoldrRequest<'_>) -> RenderedArgv {
        RenderedArgv::from_command(&self.manifest.render(request))
    }

    /// Probe `<binary> --version` and parse a strict SemVer version.
    pub async fn probe_version(&self) -> Result<Version, ToolError> {
        let output = execute_async(&self.manifest, SoldrRequest::VersionProbe).await?;
        if !output.status.success() {
            return Err(ToolError::UnexpectedExit {
                context: "soldr --version",
                status: output.status,
                stdout: String::from_utf8_lossy(&output.stdout).into_owned(),
                stderr: String::from_utf8_lossy(&output.stderr).into_owned(),
            });
        }
        let stdout = String::from_utf8_lossy(&output.stdout);
        parse_soldr_version(&stdout).ok_or_else(|| ToolError::MalformedOutput {
            context: "soldr --version",
            detail: format!("could not parse `soldr <semver>` from {stdout:?}"),
        })
    }

    /// Run `soldr prepare --target <target>` with bounded timeout.
    pub async fn prepare_target(&self, target: &str) -> Result<(), ToolError> {
        if target.trim().is_empty() || target.starts_with('-') || target.contains('\0') {
            return Err(ToolError::InvalidInput {
                field: "target triple",
                detail: format!("invalid target triple {target:?}"),
            });
        }
        let output = execute_async(&self.manifest, SoldrRequest::PrepareTarget { target }).await?;
        if !output.status.success() {
            return Err(ToolError::UnexpectedExit {
                context: "soldr prepare --target",
                status: output.status,
                stdout: String::from_utf8_lossy(&output.stdout).into_owned(),
                stderr: String::from_utf8_lossy(&output.stderr).into_owned(),
            });
        }
        Ok(())
    }

    /// Run `soldr --no-cache cargo metadata --format-version 1 --no-deps` and
    /// validate its UTF-8 JSON object payload before returning raw JSON bytes.
    pub async fn cargo_metadata_no_deps_json(&self) -> Result<Vec<u8>, ToolError> {
        let output = execute_async(&self.manifest, SoldrRequest::CargoMetadataNoDeps).await?;
        if !output.status.success() {
            return Err(ToolError::UnexpectedExit {
                context: "soldr cargo metadata",
                status: output.status,
                stdout: String::from_utf8_lossy(&output.stdout).into_owned(),
                stderr: String::from_utf8_lossy(&output.stderr).into_owned(),
            });
        }
        let text =
            std::str::from_utf8(&output.stdout).map_err(|err| ToolError::MalformedOutput {
                context: "soldr cargo metadata",
                detail: format!("non-UTF-8 output: {err}"),
            })?;
        let trimmed = text.trim();
        if !trimmed.starts_with('{') || !trimmed.ends_with('}') {
            return Err(ToolError::MalformedOutput {
                context: "soldr cargo metadata",
                detail: "expected JSON object from cargo metadata".to_owned(),
            });
        }
        Ok(output.stdout)
    }
}

/// Parse `soldr X.Y.Z` or `soldr vX.Y.Z` from version output.
pub fn parse_soldr_version(output: &str) -> Option<Version> {
    output.lines().find_map(|line| {
        let version = line.trim().strip_prefix("soldr ")?.trim_start_matches('v');
        Version::parse(version).ok()
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_plain_and_v_prefixed_versions() {
        assert_eq!(
            parse_soldr_version("soldr 0.9.70\n"),
            Some(Version::parse("0.9.70").expect("valid"))
        );
        assert_eq!(
            parse_soldr_version("soldr v1.2.3-rc.1\n"),
            Some(Version::parse("1.2.3-rc.1").expect("valid"))
        );
        assert_eq!(parse_soldr_version("cargo 1.2.3\n"), None);
        assert_eq!(parse_soldr_version("soldr invalid\n"), None);
    }

    #[kernal_api::rt::tokio::test(crate = "kernal_api::rt::tokio")]
    async fn prepare_target_rejects_flag_shaped_target_before_spawning() {
        let tool = SoldrTool::new(SoldrOptions::new("/nonexistent/soldr"));
        let err = tool
            .prepare_target("--all")
            .await
            .expect_err("flag rejected");
        assert!(matches!(err, ToolError::InvalidInput { .. }));
    }

    #[test]
    fn plan_argv_renders_canonical_fmt_check() {
        let tool = SoldrTool::new(SoldrOptions::new("soldr"));
        let argv = tool
            .plan_argv(SoldrRequest::CargoFmtCheck)
            .to_utf8_argv()
            .expect("utf8");
        assert_eq!(argv, ["soldr", "cargo", "fmt", "--all", "--", "--check"]);
    }
}
