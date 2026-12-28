//! Typed `btrfs` subvolume client (soldr#5519, soldr#5524).

mod manifest;

use std::path::Path;
use std::process::ExitStatus;
use std::time::Duration;

pub use manifest::{BtrfsDeadline, BtrfsOptions, BtrfsSnapshotMode};
use manifest::{BtrfsManifest, BtrfsRequest};

use crate::cache_lib::tools::{
    execute_async, stderr_excerpt, SafePath, SafePathError, ToolRunError,
};

/// Decoded metadata from `btrfs subvolume show <path>`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BtrfsSubvolumeInfo {
    pub name: Option<String>,
    pub uuid: Option<String>,
    pub is_readonly: bool,
}

/// Structured failure from [`BtrfsTool`].
#[derive(Debug, thiserror::Error)]
pub enum BtrfsError {
    #[error("btrfs subvolume operations are only supported on Linux")]
    UnsupportedHost,
    #[error("invalid btrfs path: {reason}")]
    InvalidPath { reason: String },
    #[error("btrfs executable not found on PATH")]
    MissingTool,
    #[error("btrfs command timed out after {timeout:?}")]
    TimedOut { timeout: Duration },
    #[error("btrfs command was cancelled")]
    Cancelled,
    #[error("btrfs {operation} failed ({status}): {stderr}")]
    Exit {
        operation: &'static str,
        status: ExitStatus,
        stderr: String,
    },
    #[error("btrfs {operation} produced malformed or non-UTF-8 output")]
    InvalidOutput { operation: &'static str },
    #[error("btrfs I/O error: {source}")]
    Io {
        #[source]
        source: std::io::Error,
    },
}

impl From<SafePathError> for BtrfsError {
    fn from(error: SafePathError) -> Self {
        Self::InvalidPath {
            reason: error.to_string(),
        }
    }
}

impl From<ToolRunError> for BtrfsError {
    fn from(error: ToolRunError) -> Self {
        match error {
            ToolRunError::MissingTool { .. } => Self::MissingTool,
            ToolRunError::TimedOut { timeout, .. } => Self::TimedOut { timeout },
            ToolRunError::Cancelled { .. } => Self::Cancelled,
            ToolRunError::Io { source, .. } => Self::Io { source },
        }
    }
}

/// Typed `btrfs` client backed by [`BtrfsManifest`].
pub struct BtrfsTool {
    manifest: BtrfsManifest,
}

impl BtrfsTool {
    #[must_use]
    pub fn new(options: BtrfsOptions) -> Self {
        Self {
            manifest: BtrfsManifest::new(options),
        }
    }

    pub async fn version(&self) -> Result<String, BtrfsError> {
        ensure_linux()?;
        let out = execute_async(&self.manifest, BtrfsRequest::Version).await?;
        if !out.status.success() {
            return Err(BtrfsError::Exit {
                operation: "--version",
                status: out.status,
                stderr: stderr_excerpt(&out.stderr),
            });
        }
        let text = String::from_utf8(out.stdout).map_err(|_| BtrfsError::InvalidOutput {
            operation: "--version",
        })?;
        text.lines()
            .find(|l| !l.trim().is_empty())
            .map(|l| l.trim().to_owned())
            .ok_or(BtrfsError::InvalidOutput {
                operation: "--version",
            })
    }

    pub async fn create_snapshot(
        &self,
        source: &Path,
        destination: &Path,
        mode: BtrfsSnapshotMode,
    ) -> Result<(), BtrfsError> {
        ensure_linux()?;
        let source = SafePath::parse_non_flag(source)?;
        let destination = SafePath::parse_non_flag(destination)?;
        let out = execute_async(
            &self.manifest,
            BtrfsRequest::CreateSnapshot {
                source: &source,
                destination: &destination,
                mode,
            },
        )
        .await?;
        if !out.status.success() {
            return Err(BtrfsError::Exit {
                operation: "subvolume snapshot",
                status: out.status,
                stderr: stderr_excerpt(&out.stderr),
            });
        }
        Ok(())
    }

    pub async fn delete_subvolume(&self, path: &Path) -> Result<(), BtrfsError> {
        ensure_linux()?;
        let path = SafePath::parse_non_flag(path)?;
        let out = execute_async(
            &self.manifest,
            BtrfsRequest::DeleteSubvolume { path: &path },
        )
        .await?;
        if !out.status.success() {
            return Err(BtrfsError::Exit {
                operation: "subvolume delete",
                status: out.status,
                stderr: stderr_excerpt(&out.stderr),
            });
        }
        Ok(())
    }

    pub async fn show_subvolume(&self, path: &Path) -> Result<BtrfsSubvolumeInfo, BtrfsError> {
        ensure_linux()?;
        let path = SafePath::parse_non_flag(path)?;
        let out =
            execute_async(&self.manifest, BtrfsRequest::ShowSubvolume { path: &path }).await?;
        if !out.status.success() {
            return Err(BtrfsError::Exit {
                operation: "subvolume show",
                status: out.status,
                stderr: stderr_excerpt(&out.stderr),
            });
        }
        let text = String::from_utf8(out.stdout).map_err(|_| BtrfsError::InvalidOutput {
            operation: "subvolume show",
        })?;
        Ok(parse_subvolume_show(&text))
    }
}

fn ensure_linux() -> Result<(), BtrfsError> {
    if crate::platform::host::facts::os() != crate::platform::host::facts::HostOs::Linux {
        return Err(BtrfsError::UnsupportedHost);
    }
    Ok(())
}

fn parse_subvolume_show(stdout: &str) -> BtrfsSubvolumeInfo {
    let mut name = None;
    let mut uuid = None;
    let mut is_readonly = false;
    for line in stdout.lines() {
        let trimmed = line.trim();
        if let Some(value) = trimmed.strip_prefix("Name:") {
            let v = value.trim();
            if !v.is_empty() {
                name = Some(v.to_owned());
            }
        } else if let Some(value) = trimmed.strip_prefix("UUID:") {
            let v = value.trim();
            if !v.is_empty() {
                uuid = Some(v.to_owned());
            }
        } else if let Some(value) = trimmed.strip_prefix("Flags:") {
            is_readonly = value
                .split_whitespace()
                .any(|flag| flag.eq_ignore_ascii_case("readonly"));
        }
    }
    BtrfsSubvolumeInfo {
        name,
        uuid,
        is_readonly,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn subvolume_show_decoder_extracts_name_uuid_and_readonly_flag() {
        let sample = "\
@snapshots/base-1
\tName: \t\t\tbase-1
\tUUID: \t\t\t12345678-1234-5678-9abc-def012345678
\tFlags: \t\t\treadonly
";
        assert_eq!(
            parse_subvolume_show(sample),
            BtrfsSubvolumeInfo {
                name: Some("base-1".into()),
                uuid: Some("12345678-1234-5678-9abc-def012345678".into()),
                is_readonly: true,
            }
        );
    }

    #[kernal_api::rt::tokio::test(crate = "kernal_api::rt::tokio")]
    async fn btrfs_rejects_leading_dash_paths_before_spawning() {
        let tool = BtrfsTool::new(BtrfsOptions::default());
        if crate::platform::host::facts::os() == crate::platform::host::facts::HostOs::Linux {
            assert!(matches!(
                tool.create_snapshot(
                    Path::new("-src"),
                    Path::new("/tmp/dst"),
                    BtrfsSnapshotMode::ReadOnly,
                )
                .await,
                Err(BtrfsError::InvalidPath { .. })
            ));
            assert!(matches!(
                tool.delete_subvolume(Path::new("-evil")).await,
                Err(BtrfsError::InvalidPath { .. })
            ));
        } else {
            assert!(matches!(
                tool.delete_subvolume(Path::new("/tmp/subvol")).await,
                Err(BtrfsError::UnsupportedHost)
            ));
        }
    }
}
