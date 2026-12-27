//! Typed `mkfs.erofs` transcoder and OverlayFS mount planner (soldr#4708,
//! soldr#5519, soldr#5524).

mod manifest;

use std::fs::File;
use std::io;
use std::path::{Path, PathBuf};
use std::process::ExitStatus;
use std::time::Duration;

use kernal_api::archive::streaming;

pub use manifest::{
    ErofsDeadline, ErofsOptions, ErofsZstdLevel, OverlayMountSpec, OverlaySpecError,
};
use manifest::{ErofsManifest, ErofsRequest};

use crate::cache_lib::tools::{execute, stderr_excerpt, SafePath, SafePathError, ToolRunError};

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
            ToolRunError::Io { source, .. } => Self::Io { source },
        }
    }
}

/// Typed `mkfs.erofs` client backed by [`ErofsManifest`].
pub struct ErofsTool {
    options: ErofsOptions,
}

impl ErofsTool {
    #[must_use]
    pub fn new(options: ErofsOptions) -> Self {
        Self { options }
    }

    /// Probe whether this host can transcode PAX `.tar.zst` archives into
    /// EROFS images (`Linux` + `mkfs.erofs --version`).
    #[must_use]
    pub fn probe_support(&self) -> ErofsCapability {
        if crate::platform::host::facts::os() != crate::platform::host::facts::HostOs::Linux {
            return ErofsCapability::Unavailable {
                reason: "EROFS + OverlayFS is only supported on Linux hosts".into(),
            };
        }
        let manifest = ErofsManifest::new(ErofsOptions {
            zstd_level: self.options.zstd_level,
            deadline: ErofsDeadline::Probe,
        });
        match execute(&manifest, ErofsRequest::Version) {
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
    pub fn transcode_pax_tar_zst(
        &self,
        archive_path: &Path,
        erofs_out: &Path,
    ) -> Result<ErofsImageReceipt, ErofsError> {
        if let ErofsCapability::Unavailable { reason } = self.probe_support() {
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

        let manifest = ErofsManifest::new(self.options);
        let output = execute(
            &manifest,
            ErofsRequest::TranscodeTarStdin {
                output_image: &output_image,
                tar_stdin: tar_reader,
            },
        )?;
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

    #[test]
    fn transcode_rejects_leading_dash_output_or_reports_unavailable_host() {
        let tool = ErofsTool::new(ErofsOptions::default());
        let dir = kernal_api::fs::TemporaryDirectory::new().unwrap();
        let corrupt = dir.path().join("bad.tar.zst");
        std::fs::write(&corrupt, b"not-zstd").unwrap();
        match tool.probe_support() {
            ErofsCapability::Available { .. } => {
                assert!(matches!(
                    tool.transcode_pax_tar_zst(&corrupt, Path::new("-bad.erofs")),
                    Err(ErofsError::InvalidInput { .. })
                ));
                assert!(matches!(
                    tool.transcode_pax_tar_zst(&corrupt, &dir.path().join("out.erofs")),
                    Err(ErofsError::CorruptArchive { .. })
                ));
            }
            ErofsCapability::Unavailable { .. } => {
                assert!(matches!(
                    tool.transcode_pax_tar_zst(&corrupt, &dir.path().join("out.erofs")),
                    Err(ErofsError::UnsupportedHost { .. })
                ));
            }
        }
    }
}
