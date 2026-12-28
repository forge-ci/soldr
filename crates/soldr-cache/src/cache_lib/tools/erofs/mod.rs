//! Typed `mkfs.erofs` transcoder and OverlayFS mount planner (soldr#4708,
//! soldr#5519, soldr#5524, soldr#5661).

mod manifest;

use std::fs::File;
use std::io;
use std::path::{Path, PathBuf};
use std::process::{ExitStatus, Stdio};
use std::time::Duration;

use kernal_api::archive::streaming;
use soldr_core::core::tools::async_transport::{AsyncCommandPolicy, CancellationToken};

pub use manifest::{
    ErofsDeadline, ErofsOptions, ErofsZstdLevel, OverlayMountSpec, OverlaySpecError,
};
use manifest::{ErofsManifest, ErofsRequest};

use crate::cache_lib::tools::{
    execute_async_with_policy, execute_with_stdin_async, stderr_excerpt, SafePath, SafePathError,
    ToolManifest as _, ToolRunError,
};

/// Host capability result returned by [`ErofsTool::probe_support`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ErofsCapability {
    /// Linux host with `mkfs.erofs` available on `PATH`.
    Available { version: String },
    /// Host cannot build EROFS images; callers fall back to reflinks.
    Unavailable { reason: String },
}

/// Receipt emitted by [`ErofsTool::transcode_pax_tar_zst`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ErofsImageReceipt {
    pub image_path: PathBuf,
    pub image_bytes: u64,
    pub zstd_level: ErofsZstdLevel,
}

/// Structured failure from [`ErofsTool`].
#[derive(Debug, thiserror::Error)]
pub enum ErofsError {
    #[error("EROFS is unsupported on this host: {reason}")]
    UnsupportedHost { reason: String },
    #[error("invalid EROFS input: {reason}")]
    InvalidInput { reason: String },
    #[error("mkfs.erofs not found on PATH")]
    MissingTool,
    #[error("mkfs.erofs timed out after {timeout:?}")]
    TimedOut { timeout: Duration },
    #[error("mkfs.erofs command was cancelled")]
    Cancelled,
    #[error("mkfs.erofs failed ({status}): {stderr}")]
    Exit { status: ExitStatus, stderr: String },
    #[error("corrupt PAX .tar.zst input: {source}")]
    CorruptArchive {
        #[source]
        source: io::Error,
    },
    #[error("mkfs.erofs I/O failure: {source}")]
    Io {
        #[source]
        source: io::Error,
    },
}

impl From<SafePathError> for ErofsError {
    fn from(error: SafePathError) -> Self {
        Self::InvalidInput {
            reason: error.to_string(),
        }
    }
}

impl From<ToolRunError> for ErofsError {
    fn from(error: ToolRunError) -> Self {
        match error {
            ToolRunError::MissingTool { .. } => Self::MissingTool,
            ToolRunError::TimedOut { timeout, .. } => Self::TimedOut { timeout },
            ToolRunError::Cancelled { .. } => Self::Cancelled,
            ToolRunError::Io { source, .. } => Self::Io { source },
        }
    }
}

/// Typed `mkfs.erofs` client backed by [`ErofsManifest`].
pub struct ErofsTool {
    options: ErofsOptions,
    cancellation: Option<CancellationToken>,
    #[cfg(test)]
    program_override: Option<PathBuf>,
}

impl ErofsTool {
    #[must_use]
    pub fn new(options: ErofsOptions) -> Self {
        Self {
            options,
            cancellation: None,
            #[cfg(test)]
            program_override: None,
        }
    }

    #[must_use]
    pub fn with_cancellation(mut self, token: CancellationToken) -> Self {
        self.cancellation = Some(token);
        self
    }

    #[cfg(test)]
    fn with_program_for_test(mut self, program: PathBuf) -> Self {
        self.program_override = Some(program);
        self
    }

    fn policy_for(&self, deadline: Duration) -> AsyncCommandPolicy {
        let mut policy = AsyncCommandPolicy::new(deadline);
        if let Some(token) = &self.cancellation {
            policy = policy.with_cancellation(token.clone());
        }
        policy
    }

    fn make_manifest(&self, options: ErofsOptions) -> ErofsManifest {
        let manifest = ErofsManifest::new(options);
        #[cfg(test)]
        let manifest = manifest.with_program(self.program_override.clone());
        manifest
    }

    /// Probe whether this host can transcode PAX `.tar.zst` archives into
    /// EROFS images (`Linux` + `mkfs.erofs --version`).
    pub async fn probe_support(&self) -> ErofsCapability {
        if crate::platform::host::facts::os() != crate::platform::host::facts::HostOs::Linux {
            return ErofsCapability::Unavailable {
                reason: "EROFS + OverlayFS is only supported on Linux hosts".into(),
            };
        }
        let manifest = self.make_manifest(ErofsOptions {
            zstd_level: self.options.zstd_level,
            deadline: ErofsDeadline::Probe,
        });
        let policy = self.policy_for(manifest.deadline());
        match execute_async_with_policy(&manifest, ErofsRequest::Version, &policy).await {
            Ok(out) if out.status.success() => {
                let version = decode_erofs_version(&out.stdout, &out.stderr);
                ErofsCapability::Available { version }
            }
            Ok(out) => ErofsCapability::Unavailable {
                reason: format!("mkfs.erofs --version exited with {}", out.status),
            },
            Err(err) => ErofsCapability::Unavailable {
                reason: format!("mkfs.erofs not available: {err}"),
            },
        }
    }

    /// Stream a PAX `.tar.zst` snapshot archive through pure-Rust zstd
    /// decoding into `mkfs.erofs --tar=f -zzstd,level=<L> <erofs_out>`.
    pub async fn transcode_pax_tar_zst(
        &self,
        archive_path: &Path,
        erofs_out: &Path,
    ) -> Result<ErofsImageReceipt, ErofsError> {
        if let ErofsCapability::Unavailable { reason } = self.probe_support().await {
            return Err(ErofsError::UnsupportedHost { reason });
        }
        let output_image = SafePath::parse_non_flag(erofs_out)?;
        let out_parent = output_image
            .as_path()
            .parent()
            .filter(|p| !p.as_os_str().is_empty())
            .unwrap_or_else(|| Path::new("."));
        std::fs::create_dir_all(out_parent).map_err(|source| ErofsError::Io { source })?;

        let mut tar_spool = kernal_api::fs::TemporaryFileBuilder::new()
            .prefix(".erofs-pax-")
            .suffix(".tar")
            .in_directory(out_parent)
            .map_err(|source| ErofsError::Io { source })?;
        let archive_file = crate::platform::fs::page_cache::PageCacheFile::new(
            File::open(archive_path).map_err(|source| ErofsError::Io { source })?,
        );
        let mut decoder = streaming::ZstdDecoder::new(archive_file)
            .map_err(|source| ErofsError::CorruptArchive { source })?;
        io::copy(&mut decoder, &mut tar_spool)
            .map_err(|source| ErofsError::CorruptArchive { source })?;
        let tar_reader = tar_spool
            .reopen()
            .map_err(|source| ErofsError::Io { source })?;

        let manifest = self.make_manifest(self.options);
        let policy = self.policy_for(manifest.deadline());
        let output = execute_with_stdin_async(
            &manifest,
            ErofsRequest::TranscodeTarStdin {
                output_image: &output_image,
            },
            Stdio::from(tar_reader),
            &policy,
        )
        .await?;
        drop(tar_spool);

        if !output.status.success() {
            return Err(ErofsError::Exit {
                status: output.status,
                stderr: stderr_excerpt(&output.stderr),
            });
        }
        let image_bytes = std::fs::metadata(output_image.as_path())
            .map_err(|source| ErofsError::Io { source })?
            .len();
        Ok(ErofsImageReceipt {
            image_path: output_image.as_path().to_path_buf(),
            image_bytes,
            zstd_level: self.options.zstd_level,
        })
    }
}

fn decode_erofs_version(stdout: &[u8], stderr: &[u8]) -> String {
    let text = String::from_utf8_lossy(stdout);
    let fallback = String::from_utf8_lossy(stderr);
    text.lines()
        .chain(fallback.lines())
        .find(|line| !line.trim().is_empty())
        .unwrap_or("mkfs.erofs")
        .trim()
        .to_owned()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn decode_version_prefers_stdout_and_falls_back_to_stderr() {
        assert_eq!(
            decode_erofs_version(b"mkfs.erofs 1.9.1\n", b"ignored\n"),
            "mkfs.erofs 1.9.1"
        );
        assert_eq!(
            decode_erofs_version(b"   \n", b"mkfs.erofs 1.8.0\n"),
            "mkfs.erofs 1.8.0"
        );
        assert_eq!(decode_erofs_version(b"", b""), "mkfs.erofs");
    }

    #[kernal_api::rt::tokio::test(crate = "kernal_api::rt::tokio")]
    async fn transcode_rejects_leading_dash_output_or_reports_unavailable_host() {
        let tool = ErofsTool::new(ErofsOptions::default());
        let dir = kernal_api::fs::TemporaryDirectory::new().unwrap();
        let corrupt = dir.path().join("bad.tar.zst");
        std::fs::write(&corrupt, b"not-zstd").unwrap();
        match tool.probe_support().await {
            ErofsCapability::Available { .. } => {
                assert!(matches!(
                    tool.transcode_pax_tar_zst(&corrupt, Path::new("-bad.erofs"))
                        .await,
                    Err(ErofsError::InvalidInput { .. })
                ));
                assert!(matches!(
                    tool.transcode_pax_tar_zst(&corrupt, &dir.path().join("out.erofs"))
                        .await,
                    Err(ErofsError::CorruptArchive { .. })
                ));
            }
            ErofsCapability::Unavailable { .. } => {
                assert!(matches!(
                    tool.transcode_pax_tar_zst(&corrupt, &dir.path().join("out.erofs"))
                        .await,
                    Err(ErofsError::UnsupportedHost { .. })
                ));
            }
        }
    }

    fn write_valid_zstd_tar_fixture(path: &Path) {
        use std::io::Write as _;
        let out = File::create(path).expect("create tar.zst");
        let mut encoder = streaming::ZstdEncoder::new(out, 1).expect("zstd encoder");
        encoder.write_all(&[0u8; 1024]).expect("write tar eof");
        encoder.finish().expect("finish zstd");
    }

    fn write_hanging_erofs_script(dir: &Path, pid_file: &Path) -> PathBuf {
        let script = dir.join("fake-mkfs-erofs.sh");
        let body = format!(
            "#!/bin/sh\nif [ \"$1\" = \"--version\" ]; then\n  echo 'mkfs.erofs 1.9.0-test'\n  exit 0\nfi\nsleep 30 &\nCHILD=$!\nprintf '%s\\n' \"$CHILD\" > \"{}\"\nwait \"$CHILD\"\n",
            pid_file.display()
        );
        std::fs::write(&script, body).expect("write fake erofs script");
        crate::platform::fs::permissions::make_executable(&script).expect("chmod script");
        script
    }

    async fn wait_for_pid_file(pid_file: &Path) -> u32 {
        for _ in 0..100 {
            if let Ok(text) = std::fs::read_to_string(pid_file) {
                if let Ok(pid) = text.trim().parse::<u32>() {
                    return pid;
                }
            }
            kernal_api::rt::tokio::time::sleep(Duration::from_millis(20)).await;
        }
        panic!("timed out waiting for fake erofs grandchild pid file");
    }

    async fn assert_pid_not_alive(pid: u32) {
        let proc_dir = PathBuf::from(format!("/proc/{pid}"));
        for _ in 0..50 {
            let alive = match std::fs::read_to_string(proc_dir.join("stat")) {
                Ok(stat) => !stat.contains(") Z "),
                Err(_) => false,
            };
            if !alive {
                return;
            }
            kernal_api::rt::tokio::time::sleep(Duration::from_millis(20)).await;
        }
        panic!("grandchild pid {pid} survived async erofs teardown (orphan leak)");
    }

    #[kernal_api::rt::tokio::test(crate = "kernal_api::rt::tokio")]
    async fn erofs_transcode_cancellation_terminates_process_group_with_no_orphan() {
        if crate::platform::host::facts::os() != crate::platform::host::facts::HostOs::Linux {
            return;
        }
        let dir = kernal_api::fs::TemporaryDirectory::new().expect("tempdir");
        let archive = dir.path().join("snap.tar.zst");
        write_valid_zstd_tar_fixture(&archive);
        let pid_file = dir.path().join("grandchild.pid");
        let fake_erofs = write_hanging_erofs_script(dir.path(), &pid_file);

        let token = CancellationToken::new();
        let tool = ErofsTool::new(ErofsOptions {
            zstd_level: ErofsZstdLevel::default(),
            deadline: ErofsDeadline::Custom(Duration::from_secs(30)),
        })
        .with_cancellation(token.clone())
        .with_program_for_test(fake_erofs);

        let out_path = dir.path().join("out.erofs");
        let cancel_task = {
            let pid_file = pid_file.clone();
            let token = token.clone();
            kernal_api::rt::tokio::spawn(async move {
                let pid = wait_for_pid_file(&pid_file).await;
                token.cancel();
                pid
            })
        };

        let result = tool.transcode_pax_tar_zst(&archive, &out_path).await;
        let grandchild_pid = cancel_task.await.expect("cancel task");
        assert!(
            matches!(result, Err(ErofsError::Cancelled)),
            "expected ErofsError::Cancelled, got {result:?}"
        );
        assert_pid_not_alive(grandchild_pid).await;
    }

    #[kernal_api::rt::tokio::test(crate = "kernal_api::rt::tokio")]
    async fn erofs_transcode_timeout_terminates_process_group_with_no_orphan() {
        if crate::platform::host::facts::os() != crate::platform::host::facts::HostOs::Linux {
            return;
        }
        let dir = kernal_api::fs::TemporaryDirectory::new().expect("tempdir");
        let archive = dir.path().join("snap.tar.zst");
        write_valid_zstd_tar_fixture(&archive);
        let pid_file = dir.path().join("grandchild-timeout.pid");
        let fake_erofs = write_hanging_erofs_script(dir.path(), &pid_file);

        let tool = ErofsTool::new(ErofsOptions {
            zstd_level: ErofsZstdLevel::default(),
            deadline: ErofsDeadline::Custom(Duration::from_millis(350)),
        })
        .with_program_for_test(fake_erofs);

        let out_path = dir.path().join("out-timeout.erofs");
        let result = tool.transcode_pax_tar_zst(&archive, &out_path).await;
        assert!(
            matches!(result, Err(ErofsError::TimedOut { .. })),
            "expected ErofsError::TimedOut, got {result:?}"
        );
        if let Ok(text) = std::fs::read_to_string(&pid_file) {
            if let Ok(grandchild_pid) = text.trim().parse::<u32>() {
                assert_pid_not_alive(grandchild_pid).await;
            }
        }
    }
}
