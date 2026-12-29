//! Typed `btrfs` subvolume client with typestate handles and injectable runner
//! (soldr#5519, soldr#5524, soldr#5828).

mod manifest;
mod subvolume;

use std::path::Path;
use std::process::{ExitStatus, Output};
use std::time::Duration;

pub use manifest::{BtrfsDeadline, BtrfsOptions, BtrfsSnapshotMode};
use manifest::{BtrfsManifest, BtrfsRequest};
pub use subvolume::{
    is_subvolume, AsyncBtrfsRunner, BtrfsRunner, BtrfsRunnerFuture, BtrfsSubvolume,
    BtrfsSubvolumeHandle, ReadOnly, Writable,
};

use crate::cache_lib::tools::{
    stderr_excerpt, SafePath, SafePathError, ToolManifest, ToolRunError,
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

/// Typed `btrfs` client backed by [`BtrfsManifest`] and an injectable
/// [`BtrfsRunner`].
pub struct BtrfsTool<R = AsyncBtrfsRunner> {
    manifest: BtrfsManifest,
    runner: R,
}

impl BtrfsTool<AsyncBtrfsRunner> {
    #[must_use]
    pub fn new(options: BtrfsOptions) -> Self {
        Self {
            manifest: BtrfsManifest::new(options),
            runner: AsyncBtrfsRunner,
        }
    }
}

impl<R: BtrfsRunner> BtrfsTool<R> {
    #[must_use]
    pub fn with_runner(options: BtrfsOptions, runner: R) -> Self {
        Self {
            manifest: BtrfsManifest::new(options),
            runner,
        }
    }

    async fn run_request(&self, request: BtrfsRequest<'_>) -> Result<Output, BtrfsError> {
        if !self.runner.supports_current_host() {
            return Err(BtrfsError::UnsupportedHost);
        }
        let cmd = self.manifest.render(request);
        let out = self
            .runner
            .execute_manifest(cmd, self.manifest.deadline(), self.manifest.context())
            .await?;
        Ok(out)
    }

    pub async fn version(&self) -> Result<String, BtrfsError> {
        let out = self.run_request(BtrfsRequest::Version).await?;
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

    /// Create a fresh writable Btrfs subvolume at `path`.
    pub async fn create_subvolume(
        &self,
        path: &Path,
    ) -> Result<BtrfsSubvolume<Writable>, BtrfsError> {
        let safe_path = SafePath::parse_non_flag(path)?;
        let out = self
            .run_request(BtrfsRequest::CreateSubvolume { path: &safe_path })
            .await?;
        if !out.status.success() {
            return Err(BtrfsError::Exit {
                operation: "subvolume create",
                status: out.status,
                stderr: stderr_excerpt(&out.stderr),
            });
        }
        Ok(BtrfsSubvolume::new_unchecked(safe_path, None))
    }

    pub async fn create_snapshot(
        &self,
        source: &Path,
        destination: &Path,
        mode: BtrfsSnapshotMode,
    ) -> Result<(), BtrfsError> {
        let source = SafePath::parse_non_flag(source)?;
        let destination = SafePath::parse_non_flag(destination)?;
        let out = self
            .run_request(BtrfsRequest::CreateSnapshot {
                source: &source,
                destination: &destination,
                mode,
            })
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

    /// Create a read-only snapshot from any verified [`BtrfsSubvolume`].
    pub async fn create_ro_snapshot<S>(
        &self,
        source: &BtrfsSubvolume<S>,
        destination: &Path,
    ) -> Result<BtrfsSubvolume<ReadOnly>, BtrfsError> {
        let dst = SafePath::parse_non_flag(destination)?;
        let out = self
            .run_request(BtrfsRequest::CreateSnapshot {
                source: source.safe_path(),
                destination: &dst,
                mode: BtrfsSnapshotMode::ReadOnly,
            })
            .await?;
        if !out.status.success() {
            return Err(BtrfsError::Exit {
                operation: "subvolume snapshot",
                status: out.status,
                stderr: stderr_excerpt(&out.stderr),
            });
        }
        Ok(BtrfsSubvolume::new_unchecked(dst, None))
    }

    /// Create a writable snapshot from any verified [`BtrfsSubvolume`].
    pub async fn create_rw_snapshot<S>(
        &self,
        source: &BtrfsSubvolume<S>,
        destination: &Path,
    ) -> Result<BtrfsSubvolume<Writable>, BtrfsError> {
        let dst = SafePath::parse_non_flag(destination)?;
        let out = self
            .run_request(BtrfsRequest::CreateSnapshot {
                source: source.safe_path(),
                destination: &dst,
                mode: BtrfsSnapshotMode::ReadWrite,
            })
            .await?;
        if !out.status.success() {
            return Err(BtrfsError::Exit {
                operation: "subvolume snapshot",
                status: out.status,
                stderr: stderr_excerpt(&out.stderr),
            });
        }
        Ok(BtrfsSubvolume::new_unchecked(dst, None))
    }

    /// Transition a [`ReadOnly`] subvolume to [`Writable`] via
    /// `btrfs property set -ts <path> ro false` (ST-08).
    pub async fn clear_readonly(
        &self,
        subvol: BtrfsSubvolume<ReadOnly>,
    ) -> Result<BtrfsSubvolume<Writable>, BtrfsError> {
        let out = self
            .run_request(BtrfsRequest::SetReadOnly {
                path: subvol.safe_path(),
                readonly: false,
            })
            .await?;
        if !out.status.success() {
            return Err(BtrfsError::Exit {
                operation: "property set ro false",
                status: out.status,
                stderr: stderr_excerpt(&out.stderr),
            });
        }
        let (path, uuid) = subvol.into_parts();
        Ok(BtrfsSubvolume::new_unchecked(path, uuid))
    }

    /// Seal a [`Writable`] subvolume as [`ReadOnly`] via
    /// `btrfs property set -ts <path> ro true`.
    pub async fn set_readonly(
        &self,
        subvol: BtrfsSubvolume<Writable>,
    ) -> Result<BtrfsSubvolume<ReadOnly>, BtrfsError> {
        let out = self
            .run_request(BtrfsRequest::SetReadOnly {
                path: subvol.safe_path(),
                readonly: true,
            })
            .await?;
        if !out.status.success() {
            return Err(BtrfsError::Exit {
                operation: "property set ro true",
                status: out.status,
                stderr: stderr_excerpt(&out.stderr),
            });
        }
        let (path, uuid) = subvol.into_parts();
        Ok(BtrfsSubvolume::new_unchecked(path, uuid))
    }

    /// Toggle read-only mode on a path directly.
    pub async fn set_readonly_path(&self, path: &Path, readonly: bool) -> Result<(), BtrfsError> {
        let safe_path = SafePath::parse_non_flag(path)?;
        let out = self
            .run_request(BtrfsRequest::SetReadOnly {
                path: &safe_path,
                readonly,
            })
            .await?;
        if !out.status.success() {
            return Err(BtrfsError::Exit {
                operation: if readonly {
                    "property set ro true"
                } else {
                    "property set ro false"
                },
                status: out.status,
                stderr: stderr_excerpt(&out.stderr),
            });
        }
        Ok(())
    }

    pub async fn delete_subvolume(&self, path: &Path) -> Result<(), BtrfsError> {
        let path = SafePath::parse_non_flag(path)?;
        let out = self
            .run_request(BtrfsRequest::DeleteSubvolume { path: &path })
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

    /// Consume and delete a confirmed [`Writable`] subvolume.
    pub async fn delete_writable_subvolume(
        &self,
        subvol: BtrfsSubvolume<Writable>,
    ) -> Result<(), BtrfsError> {
        let out = self
            .run_request(BtrfsRequest::DeleteSubvolume {
                path: subvol.safe_path(),
            })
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

    /// Clear `ro` and delete a confirmed [`ReadOnly`] subvolume cleanly.
    pub async fn delete_readonly_subvolume(
        &self,
        subvol: BtrfsSubvolume<ReadOnly>,
    ) -> Result<(), BtrfsError> {
        let writable = self.clear_readonly(subvol).await?;
        self.delete_writable_subvolume(writable).await
    }

    pub async fn show_subvolume(&self, path: &Path) -> Result<BtrfsSubvolumeInfo, BtrfsError> {
        let path = SafePath::parse_non_flag(path)?;
        let out = self
            .run_request(BtrfsRequest::ShowSubvolume { path: &path })
            .await?;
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
        parse_subvolume_show(&text)
    }

    /// Inspect an existing subvolume and wrap it in its typestate handle.
    pub async fn inspect_subvolume(&self, path: &Path) -> Result<BtrfsSubvolumeHandle, BtrfsError> {
        let safe_path = SafePath::parse_non_flag(path)?;
        let info = self.show_subvolume(safe_path.as_path()).await?;
        if info.is_readonly {
            Ok(BtrfsSubvolumeHandle::ReadOnly(
                BtrfsSubvolume::new_unchecked(safe_path, info.uuid),
            ))
        } else {
            Ok(BtrfsSubvolumeHandle::Writable(
                BtrfsSubvolume::new_unchecked(safe_path, info.uuid),
            ))
        }
    }
}

fn parse_subvolume_show(stdout: &str) -> Result<BtrfsSubvolumeInfo, BtrfsError> {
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
            if !v.is_empty() && v != "-" {
                uuid = Some(v.to_owned());
            }
        } else if let Some(value) = trimmed.strip_prefix("Flags:") {
            is_readonly = value
                .split_whitespace()
                .any(|flag| flag.eq_ignore_ascii_case("readonly"));
        }
    }
    if name.is_none() && uuid.is_none() {
        return Err(BtrfsError::InvalidOutput {
            operation: "subvolume show",
        });
    }
    Ok(BtrfsSubvolumeInfo {
        name,
        uuid,
        is_readonly,
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::VecDeque;
    use std::process::Command;
    use std::sync::Mutex;

    struct FakeBtrfsRunner {
        recorded: Mutex<Vec<Vec<String>>>,
        responses: Mutex<VecDeque<Result<Output, ToolRunError>>>,
    }

    impl FakeBtrfsRunner {
        fn new(responses: Vec<Result<Output, ToolRunError>>) -> Self {
            Self {
                recorded: Mutex::new(Vec::new()),
                responses: Mutex::new(responses.into()),
            }
        }

        fn ok_output(stdout: &str) -> Result<Output, ToolRunError> {
            Ok(Output {
                status: ok_exit_status(),
                stdout: stdout.as_bytes().to_vec(),
                stderr: Vec::new(),
            })
        }

        fn recorded_argv(&self) -> Vec<Vec<String>> {
            self.recorded.lock().unwrap().clone()
        }
    }

    #[cfg(unix)]
    fn ok_exit_status() -> ExitStatus {
        use std::os::unix::process::ExitStatusExt as _;
        ExitStatus::from_raw(0)
    }

    #[cfg(windows)]
    fn ok_exit_status() -> ExitStatus {
        use std::os::windows::process::ExitStatusExt as _;
        ExitStatus::from_raw(0)
    }

    impl BtrfsRunner for FakeBtrfsRunner {
        fn execute_manifest<'a>(
            &'a self,
            command: Command,
            _deadline: Duration,
            _context: &'static str,
        ) -> BtrfsRunnerFuture<'a> {
            let argv: Vec<String> = command
                .get_args()
                .map(|a| a.to_string_lossy().into_owned())
                .collect();
            self.recorded.lock().unwrap().push(argv);
            let resp = self
                .responses
                .lock()
                .unwrap()
                .pop_front()
                .expect("unexpected extra btrfs command");
            Box::pin(async move { resp })
        }

        fn supports_current_host(&self) -> bool {
            true
        }
    }

    #[test]
    fn subvolume_show_decoder_extracts_name_uuid_and_readonly_flag_and_rejects_garbage() {
        let sample = "\
@snapshots/base-1
\tName: \t\t\tbase-1
\tUUID: \t\t\t12345678-1234-5678-9abc-def012345678
\tFlags: \t\t\treadonly
";
        assert_eq!(
            parse_subvolume_show(sample).unwrap(),
            BtrfsSubvolumeInfo {
                name: Some("base-1".into()),
                uuid: Some("12345678-1234-5678-9abc-def012345678".into()),
                is_readonly: true,
            }
        );

        assert!(matches!(
            parse_subvolume_show(""),
            Err(BtrfsError::InvalidOutput {
                operation: "subvolume show"
            })
        ));
        assert!(matches!(
            parse_subvolume_show("not a subvolume output\n"),
            Err(BtrfsError::InvalidOutput {
                operation: "subvolume show"
            })
        ));
    }

    #[kernal_api::rt::tokio::test(crate = "kernal_api::rt::tokio")]
    async fn typestate_lifecycle_create_snapshot_clear_readonly_and_delete() {
        let runner = FakeBtrfsRunner::new(vec![
            FakeBtrfsRunner::ok_output("Create subvolume '/mnt/btrfs/src'\n"),
            FakeBtrfsRunner::ok_output("Create a readonly snapshot\n"),
            FakeBtrfsRunner::ok_output(""),
            FakeBtrfsRunner::ok_output("Delete subvolume\n"),
        ]);
        let tool = BtrfsTool::with_runner(
            BtrfsOptions {
                deadline: BtrfsDeadline::Mutation,
            },
            runner,
        );

        let writable: BtrfsSubvolume<Writable> = tool
            .create_subvolume(Path::new("/mnt/btrfs/src"))
            .await
            .unwrap();
        let ro_snap: BtrfsSubvolume<ReadOnly> = tool
            .create_ro_snapshot(&writable, Path::new("/mnt/btrfs/base-1"))
            .await
            .unwrap();
        let rw_snap: BtrfsSubvolume<Writable> = tool.clear_readonly(ro_snap).await.unwrap();
        tool.delete_writable_subvolume(rw_snap).await.unwrap();

        assert_eq!(
            tool.runner.recorded_argv(),
            vec![
                vec!["subvolume", "create", "/mnt/btrfs/src"],
                vec![
                    "subvolume",
                    "snapshot",
                    "-r",
                    "/mnt/btrfs/src",
                    "/mnt/btrfs/base-1",
                ],
                vec!["property", "set", "-ts", "/mnt/btrfs/base-1", "ro", "false"],
                vec!["subvolume", "delete", "/mnt/btrfs/base-1"],
            ]
        );
    }

    #[kernal_api::rt::tokio::test(crate = "kernal_api::rt::tokio")]
    async fn inspect_subvolume_and_delete_readonly_subvolume_clear_ro_first() {
        let ro_show = "\
@snapshots/base-ro
\tName: \t\t\tbase-ro
\tUUID: \t\t\tabcdef01-2345-6789-abcd-ef0123456789
\tFlags: \t\t\treadonly
";
        let runner = FakeBtrfsRunner::new(vec![
            FakeBtrfsRunner::ok_output(ro_show),
            FakeBtrfsRunner::ok_output(""),
            FakeBtrfsRunner::ok_output("Delete subvolume\n"),
        ]);
        let tool = BtrfsTool::with_runner(BtrfsOptions::default(), runner);

        let handle = tool
            .inspect_subvolume(Path::new("/mnt/btrfs/base-ro"))
            .await
            .unwrap();
        let ro = match handle {
            BtrfsSubvolumeHandle::ReadOnly(ro) => ro,
            BtrfsSubvolumeHandle::Writable(_) => panic!("expected ReadOnly handle"),
        };
        assert_eq!(ro.uuid(), Some("abcdef01-2345-6789-abcd-ef0123456789"));
        tool.delete_readonly_subvolume(ro).await.unwrap();

        assert_eq!(
            tool.runner.recorded_argv(),
            vec![
                vec!["subvolume", "show", "/mnt/btrfs/base-ro"],
                vec![
                    "property",
                    "set",
                    "-ts",
                    "/mnt/btrfs/base-ro",
                    "ro",
                    "false"
                ],
                vec!["subvolume", "delete", "/mnt/btrfs/base-ro"],
            ]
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
