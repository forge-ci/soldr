//! Typed async `rustfmt` client (`soldr#5724`, meta `soldr#5511`).
//!
//! All executable resolution, fixed flags, and `--` path separation are
//! rendered exclusively by [`manifest`].

pub mod manifest;

use std::ffi::OsStr;
use std::path::Path;
use std::process::{Command, ExitStatus};
use std::time::Duration;

use crate::core::tools::async_transport::{AsyncCommandPolicy, CancellationToken, OutputLimits};
use crate::core::tools::ToolManifest as _;
use crate::core::SoldrError;

pub use manifest::{
    RustfmtCheckFlags, RustfmtColor, RustfmtDeadline, RustfmtExecutable, RustfmtOptions,
    RustfmtRequest,
};

/// Typed outcome of a `rustfmt --check` invocation.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum RustfmtCheckOutcome {
    /// All checked files already match formatting rules (exit code 0).
    Formatted,
    /// One or more files require formatting (exit code 1).
    NeedsFormatting { stdout: String, stderr: String },
}

/// Errors returned by [`RustfmtTool`] operations.
#[derive(Debug)]
pub enum RustfmtError {
    Run(SoldrError),
    Exit {
        status: ExitStatus,
        stdout: String,
        stderr: String,
    },
    InvalidOutput(&'static str),
}

impl std::fmt::Display for RustfmtError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Run(error) => error.fmt(f),
            Self::Exit { status, stderr, .. } => {
                if stderr.is_empty() {
                    write!(f, "rustfmt failed ({status})")
                } else {
                    write!(f, "rustfmt failed ({status}): {stderr}")
                }
            }
            Self::InvalidOutput(reason) => write!(f, "malformed rustfmt output: {reason}"),
        }
    }
}

impl std::error::Error for RustfmtError {}

/// Typed async client for `rustfmt` operations.
pub struct RustfmtTool<'a> {
    manifest: manifest::Manifest<'a>,
    deadline_override: Option<Duration>,
    cancellation: Option<CancellationToken>,
    output_limits: OutputLimits,
}

impl<'a> RustfmtTool<'a> {
    #[must_use]
    pub fn new(executable: &'a Path) -> Self {
        Self::with_options(RustfmtOptions {
            executable: RustfmtExecutable::Path(executable),
            ..RustfmtOptions::default()
        })
    }

    #[must_use]
    pub fn with_options(options: RustfmtOptions<'a>) -> Self {
        Self {
            manifest: manifest::Manifest::new(options),
            deadline_override: None,
            cancellation: None,
            output_limits: OutputLimits::default(),
        }
    }

    #[must_use]
    pub fn with_deadline(mut self, deadline: Duration) -> Self {
        self.deadline_override = Some(deadline);
        self
    }

    #[must_use]
    pub fn with_cancellation(mut self, token: CancellationToken) -> Self {
        self.cancellation = Some(token);
        self
    }

    #[must_use]
    pub fn with_output_limits(mut self, limits: OutputLimits) -> Self {
        self.output_limits = limits;
        self
    }

    #[must_use]
    pub fn binary(&self) -> &OsStr {
        self.manifest.binary()
    }

    /// Purely render a typed [`RustfmtRequest`] into a policy-enforced [`Command`].
    #[must_use]
    pub fn plan_command(&self, request: RustfmtRequest<'_>) -> Command {
        self.manifest.render(request)
    }

    fn build_policy(&self) -> AsyncCommandPolicy {
        let mut policy = AsyncCommandPolicy::new(
            self.deadline_override
                .unwrap_or_else(|| self.manifest.deadline()),
        )
        .with_output_limits(self.output_limits);
        if let Some(token) = &self.cancellation {
            policy = policy.with_cancellation(token.clone());
        }
        policy
    }

    /// Run `rustfmt --version` asynchronously and return the trimmed version line.
    pub async fn version(&self) -> Result<String, RustfmtError> {
        let policy = self.build_policy();
        let output =
            crate::core::tools::execute_async(&self.manifest, RustfmtRequest::Version, &policy)
                .await
                .map_err(RustfmtError::Run)?;
        if !output.status.success() {
            return Err(RustfmtError::Exit {
                status: output.status,
                stdout: String::from_utf8_lossy(&output.stdout).trim().to_owned(),
                stderr: String::from_utf8_lossy(&output.stderr).trim().to_owned(),
            });
        }
        let text = String::from_utf8(output.stdout)
            .map_err(|_| RustfmtError::InvalidOutput("non-UTF-8 stdout from rustfmt"))?;
        let trimmed = text.trim();
        if trimmed.is_empty() {
            return Err(RustfmtError::InvalidOutput(
                "rustfmt --version emitted empty output",
            ));
        }
        Ok(trimmed.to_owned())
    }

    /// Run `rustfmt --check` asynchronously over `files` with `flags`.
    ///
    /// Classifies exit code `0` as [`RustfmtCheckOutcome::Formatted`], exit
    /// code `1` as [`RustfmtCheckOutcome::NeedsFormatting`], and any other
    /// exit status as [`RustfmtError::Exit`].
    pub async fn check_files(
        &self,
        flags: RustfmtCheckFlags<'_>,
        files: &[&Path],
    ) -> Result<RustfmtCheckOutcome, RustfmtError> {
        let policy = self.build_policy();
        let output = crate::core::tools::execute_async(
            &self.manifest,
            RustfmtRequest::CheckFiles { flags, files },
            &policy,
        )
        .await
        .map_err(RustfmtError::Run)?;
        if output.status.success() {
            return Ok(RustfmtCheckOutcome::Formatted);
        }
        let stdout = String::from_utf8_lossy(&output.stdout).into_owned();
        let stderr = String::from_utf8_lossy(&output.stderr).into_owned();
        if output.status.code() == Some(1) {
            return Ok(RustfmtCheckOutcome::NeedsFormatting { stdout, stderr });
        }
        Err(RustfmtError::Exit {
            status: output.status,
            stdout,
            stderr: stderr.trim().to_owned(),
        })
    }
}

#[cfg(test)]
mod tests {
    use std::path::PathBuf;

    use super::*;
    use crate::platform::host::facts::{os as host_os, HostOs};

    fn write_sleeping_fake_rustfmt(dir: &Path, name: &str) -> PathBuf {
        match host_os() {
            HostOs::Linux | HostOs::MacOs => {
                let path = dir.join(name);
                std::fs::write(&path, "#!/bin/sh\nsleep 15\n").expect("write sleeping tool");
                crate::platform::fs::permissions::make_executable(&path)
                    .expect("chmod sleeping tool");
                path
            }
            HostOs::Windows => {
                let path = dir.join(format!("{name}.bat"));
                std::fs::write(&path, "@echo off\r\nping -n 16 127.0.0.1 >nul\r\n")
                    .expect("write sleeping tool");
                path
            }
        }
    }

    #[test]
    fn check_files_classifies_formatted_diff_and_unexpected_exit_on_single_thread_rt() {
        crate::core::tools::block_on_single_thread(async {
            let dir = kernal_api::fs::TemporaryDirectory::new().unwrap();
            let sample_path = dir.path().join("lib.rs");
            let sample = [sample_path.as_path()];
            let flags = RustfmtCheckFlags {
                edition: Some("2021"),
                skip_children: true,
                color: Some(RustfmtColor::Never),
            };

            let ok_bin =
                crate::core::tool_output::write_fake_tool(dir.path(), "fake-rustfmt-ok", "", "", 0);
            let outcome = RustfmtTool::new(&ok_bin)
                .check_files(flags, &sample)
                .await
                .expect("formatted check succeeds");
            assert_eq!(outcome, RustfmtCheckOutcome::Formatted);

            let diff_bin = crate::core::tool_output::write_fake_tool(
                dir.path(),
                "fake-rustfmt-diff",
                "Diff in lib.rs",
                "",
                1,
            );
            let outcome = RustfmtTool::new(&diff_bin)
                .check_files(flags, &sample)
                .await
                .expect("diff exit 1 classified");
            match outcome {
                RustfmtCheckOutcome::NeedsFormatting { stdout, .. } => {
                    assert!(stdout.contains("Diff in lib.rs"));
                }
                RustfmtCheckOutcome::Formatted => panic!("expected NeedsFormatting"),
            }

            let crash_bin = crate::core::tool_output::write_fake_tool(
                dir.path(),
                "fake-rustfmt-crash",
                "",
                "syntax error",
                2,
            );
            let err = RustfmtTool::new(&crash_bin)
                .check_files(flags, &sample)
                .await
                .expect_err("exit 2 must error");
            match err {
                RustfmtError::Exit { status, stderr, .. } => {
                    assert_eq!(status.code(), Some(2));
                    assert!(stderr.contains("syntax error"));
                }
                other @ (RustfmtError::Run(_) | RustfmtError::InvalidOutput(_)) => {
                    panic!("expected Exit, got {other:?}")
                }
            }
        });
    }

    #[test]
    fn check_files_enforces_deadline_timeout_and_cancellation() {
        crate::core::tools::block_on_single_thread(async {
            let dir = kernal_api::fs::TemporaryDirectory::new().unwrap();
            let slow_bin = write_sleeping_fake_rustfmt(dir.path(), "fake-rustfmt-slow");
            let sample_path = dir.path().join("lib.rs");
            let sample = [sample_path.as_path()];

            // Pre-cancelled token refuses to spawn and returns promptly.
            let token = CancellationToken::new();
            token.cancel();
            let cancel_err = RustfmtTool::new(&slow_bin)
                .with_cancellation(token)
                .check_files(RustfmtCheckFlags::default(), &sample)
                .await
                .expect_err("cancelled rustfmt must fail");
            match cancel_err {
                RustfmtError::Run(err) => {
                    assert!(
                        err.to_string().to_ascii_lowercase().contains("cancel"),
                        "expected cancellation error, got: {err}"
                    );
                }
                other @ (RustfmtError::Exit { .. } | RustfmtError::InvalidOutput(_)) => {
                    panic!("expected Run cancellation error, got {other:?}")
                }
            }

            // Tight deadline terminates the sleeping tool and reports timeout.
            let timeout_err = RustfmtTool::new(&slow_bin)
                .with_deadline(Duration::from_millis(80))
                .check_files(RustfmtCheckFlags::default(), &sample)
                .await
                .expect_err("timed-out rustfmt must fail");
            match timeout_err {
                RustfmtError::Run(err) => {
                    assert!(
                        err.to_string().to_ascii_lowercase().contains("timed out")
                            || err.to_string().to_ascii_lowercase().contains("timeout"),
                        "expected timeout error, got: {err}"
                    );
                }
                other @ (RustfmtError::Exit { .. } | RustfmtError::InvalidOutput(_)) => {
                    panic!("expected Run timeout error, got {other:?}")
                }
            }
        });
    }
}
