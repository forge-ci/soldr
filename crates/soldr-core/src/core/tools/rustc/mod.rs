//! Typed `rustc` compiler probes and decoded identity responses.

mod manifest;

use std::ffi::OsStr;
use std::path::{Path, PathBuf};
use std::process::{ExitStatus, Output};

use crate::core::tools::async_transport::{AsyncCommandPolicy, CancellationToken};
use crate::core::tools::ToolManifest as _;
use crate::core::{RustcVersionLine, SoldrError};

use manifest::Request;
pub use manifest::{RustcDeadline, RustcExecutable, RustcOptions};

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct RustcMajorMinor {
    pub major: u32,
    pub minor: u32,
}

impl RustcMajorMinor {
    pub fn parse(stdout: &str) -> Result<Self, RustcError> {
        let version_token = stdout
            .split_whitespace()
            .nth(1)
            .ok_or(RustcError::InvalidOutput("missing rustc version token"))?;
        let core = version_token.split('-').next().unwrap_or(version_token);
        let mut parts = core.split('.');
        let major = parts
            .next()
            .and_then(|s| s.parse::<u32>().ok())
            .ok_or(RustcError::InvalidOutput("invalid rustc major version"))?;
        let minor = parts
            .next()
            .and_then(|s| s.parse::<u32>().ok())
            .ok_or(RustcError::InvalidOutput("invalid rustc minor version"))?;
        Ok(Self { major, minor })
    }
}

/// Decoded output of `rustc -vV`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct RustcVerboseVersion {
    pub raw: String,
    pub version_line: String,
    pub release: Option<String>,
    pub commit_hash: Option<String>,
    pub host: Option<String>,
}

impl RustcVerboseVersion {
    pub fn parse(raw: &str) -> Result<Self, RustcError> {
        let trimmed = raw.trim();
        if trimmed.is_empty() {
            return Err(RustcError::InvalidOutput("empty rustc -vV output"));
        }
        let version_line = trimmed
            .lines()
            .next()
            .map(str::trim)
            .unwrap_or_default()
            .to_owned();
        let field = |prefix: &str| {
            trimmed
                .lines()
                .find_map(|line| line.strip_prefix(prefix).map(str::trim))
                .filter(|value| !value.is_empty())
                .map(str::to_owned)
        };
        Ok(Self {
            raw: trimmed.to_owned(),
            version_line,
            release: field("release:"),
            commit_hash: field("commit-hash:"),
            host: field("host:"),
        })
    }

    pub fn is_nightly(&self) -> bool {
        self.raw.contains("nightly")
    }

    pub fn release_and_commit(&self) -> Result<(&str, &str), RustcError> {
        match (self.release.as_deref(), self.commit_hash.as_deref()) {
            (Some(release), Some(commit)) if commit.len() == 40 => Ok((release, commit)),
            _ => Err(RustcError::InvalidOutput(
                "compiler identity lacks a release or full commit hash",
            )),
        }
    }

    pub fn release_and_host(&self) -> Result<(&str, &str), RustcError> {
        match (self.release.as_deref(), self.host.as_deref()) {
            (Some(release), Some(host)) => Ok((release, host)),
            _ => Err(RustcError::InvalidOutput(
                "compiler identity lacks a release or host triple",
            )),
        }
    }
}

#[derive(Debug)]
pub enum RustcError {
    InvalidOutput(&'static str),
    Run(SoldrError),
    Exit { status: ExitStatus, stderr: String },
}

impl std::fmt::Display for RustcError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::InvalidOutput(reason) => write!(f, "malformed rustc output: {reason}"),
            Self::Run(error) => error.fmt(f),
            Self::Exit { status, stderr } => {
                if stderr.is_empty() {
                    write!(f, "rustc failed ({status})")
                } else {
                    write!(f, "rustc failed ({status}): {stderr}")
                }
            }
        }
    }
}

impl std::error::Error for RustcError {}

pub struct Rustc<'a> {
    manifest: manifest::Manifest<'a>,
    cancellation: Option<CancellationToken>,
}

impl<'a> Rustc<'a> {
    pub fn new(executable: &'a Path) -> Self {
        Self::with_options(RustcOptions {
            executable: RustcExecutable::Path(executable),
            ..RustcOptions::default()
        })
    }

    pub fn from_os_str(executable: &'a OsStr) -> Self {
        Self::with_options(RustcOptions {
            executable: RustcExecutable::OsStr(executable),
            ..RustcOptions::default()
        })
    }

    pub fn ambient() -> Self {
        Self::with_options(RustcOptions::default())
    }

    pub fn with_options(options: RustcOptions<'a>) -> Self {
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

    fn policy(&self) -> AsyncCommandPolicy {
        let mut policy = AsyncCommandPolicy::new(self.manifest.deadline());
        if let Some(token) = &self.cancellation {
            policy = policy.with_cancellation(token.clone());
        }
        policy
    }

    async fn output(&self, request: Request) -> Result<Output, RustcError> {
        let policy = self.policy();
        crate::core::tools::execute_async(&self.manifest, request, &policy)
            .await
            .map_err(RustcError::Run)
    }

    async fn text(&self, request: Request) -> Result<String, RustcError> {
        let output = self.output(request).await?;
        if !output.status.success() {
            return Err(RustcError::Exit {
                status: output.status,
                stderr: String::from_utf8_lossy(&output.stderr).trim().to_owned(),
            });
        }
        String::from_utf8(output.stdout)
            .map_err(|_| RustcError::InvalidOutput("non-UTF-8 stdout from rustc"))
    }

    /// Execute `rustc -V` and return the raw captured [`Output`] for diagnostic
    /// sinks (`tool_output::rustc_version_line_validated_with_sinks`).
    pub async fn version_line_output(&self) -> Result<Output, RustcError> {
        self.output(Request::VersionLine).await
    }

    /// Execute `rustc -vV` and return the raw captured [`Output`] for
    /// diagnostic sinks (`trampoline::rustc_identity_with_sinks`).
    pub async fn verbose_version_output(&self) -> Result<Output, RustcError> {
        self.output(Request::VerboseVersion).await
    }

    pub async fn version_line(&self) -> Result<RustcVersionLine, RustcError> {
        let stdout = self.text(Request::VersionLine).await?;
        RustcVersionLine::parse(&stdout)
            .map_err(|_| RustcError::InvalidOutput("rustc -V printed no version line"))
    }

    pub async fn major_minor(&self) -> Result<RustcMajorMinor, RustcError> {
        let stdout = self.text(Request::VersionLine).await?;
        RustcMajorMinor::parse(&stdout)
    }

    pub async fn verbose_version(&self) -> Result<RustcVerboseVersion, RustcError> {
        let stdout = self.text(Request::VerboseVersion).await?;
        RustcVerboseVersion::parse(&stdout)
    }

    pub async fn sysroot(&self) -> Result<PathBuf, RustcError> {
        let stdout = self.text(Request::PrintSysroot).await?;
        let trimmed = stdout.trim();
        if trimmed.is_empty() {
            return Err(RustcError::InvalidOutput(
                "rustc --print sysroot emitted an empty path",
            ));
        }
        Ok(PathBuf::from(trimmed))
    }

    pub async fn host_tuple(&self) -> Result<String, RustcError> {
        let stdout = self.text(Request::PrintHostTuple).await?;
        let trimmed = stdout.trim();
        if trimmed.is_empty() {
            return Err(RustcError::InvalidOutput(
                "rustc --print host-tuple emitted an empty triple",
            ));
        }
        Ok(trimmed.to_owned())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_verbose_version_fields_and_rejects_malformed() {
        let sample = concat!(
            "rustc 1.100.1 (0123456789 2026-10-01)\n",
            "binary: rustc\n",
            "commit-hash: 0123456789abcdef0123456789abcdef01234567\n",
            "host: x86_64-unknown-linux-gnu\n",
            "release: 1.100.1\n",
        );
        let parsed = RustcVerboseVersion::parse(sample).unwrap();
        assert_eq!(parsed.version_line, "rustc 1.100.1 (0123456789 2026-10-01)");
        assert_eq!(
            parsed.release_and_commit().unwrap(),
            ("1.100.1", "0123456789abcdef0123456789abcdef01234567")
        );
        assert_eq!(
            parsed.release_and_host().unwrap(),
            ("1.100.1", "x86_64-unknown-linux-gnu")
        );
        assert!(!parsed.is_nightly());

        let short_commit =
            RustcVerboseVersion::parse("rustc 1.100.1\nrelease: 1.100.1\ncommit-hash: abc\n")
                .unwrap();
        assert!(short_commit.release_and_commit().is_err());
        assert!(RustcVerboseVersion::parse("   \n").is_err());
    }

    #[test]
    fn parses_major_minor_for_stable_and_nightly() {
        assert_eq!(
            RustcMajorMinor::parse("rustc 1.100.1 (abc 2026-10-01)").unwrap(),
            RustcMajorMinor {
                major: 1,
                minor: 100
            }
        );
        assert_eq!(
            RustcMajorMinor::parse("rustc 1.95.0-nightly (abc 2026-01-01)").unwrap(),
            RustcMajorMinor {
                major: 1,
                minor: 95
            }
        );
        assert!(RustcMajorMinor::parse("garbage").is_err());
    }

    #[test]
    fn synthetic_fake_rustc_succeeds_and_reports_exit_errors() {
        crate::core::tools::block_on_single_thread(async {
            let dir = kernal_api::fs::TemporaryDirectory::new().unwrap();
            let ok_bin = crate::core::tool_output::write_fake_tool(
                dir.path(),
                "fake-rustc-ok",
                "x86_64-unknown-linux-gnu",
                "",
                0,
            );
            let rustc = Rustc::new(&ok_bin);
            assert_eq!(
                rustc.host_tuple().await.unwrap(),
                "x86_64-unknown-linux-gnu"
            );

            let fail_bin = crate::core::tool_output::write_fake_tool(
                dir.path(),
                "fake-rustc-fail",
                "",
                "broken compiler",
                2,
            );
            let err = Rustc::new(&fail_bin).sysroot().await.unwrap_err();
            match err {
                RustcError::Exit { status, stderr } => {
                    assert_eq!(status.code(), Some(2));
                    assert!(stderr.contains("broken compiler"));
                }
                other @ (RustcError::InvalidOutput(_) | RustcError::Run(_)) => {
                    panic!("expected Exit error, got {other:?}")
                }
            }

            let token = CancellationToken::new();
            token.cancel();
            let cancelled = Rustc::new(&ok_bin)
                .with_cancellation(token)
                .version_line()
                .await
                .unwrap_err();
            assert!(matches!(cancelled, RustcError::Run(_)));
        });
    }
}
