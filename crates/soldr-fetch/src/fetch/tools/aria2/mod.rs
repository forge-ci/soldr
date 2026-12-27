//! Typed `aria2c` downloader client (soldr#5519, soldr#5524, soldr#5548).

mod manifest;

use std::path::Path;
use std::process::ExitStatus;
use std::time::Duration;

pub use manifest::{Aria2Connections, Aria2Options, IpFamilyPolicy, OverwritePolicy, SplitSizeMiB};
use manifest::{Aria2Manifest, Aria2Request};

use crate::fetch::tools::{
    execute, execute_async, sha256_file, stderr_excerpt, FetchToolRunError, HttpUrl, SafeToolPath,
    SafeToolPathError, Sha256Hex,
};

/// Verified download receipt from [`Aria2Tool`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Aria2DownloadReceipt {
    pub bytes: u64,
    pub sha256: Sha256Hex,
}

/// Structured failure from [`Aria2Tool`].
#[derive(Debug, thiserror::Error)]
pub enum Aria2Error {
    #[error("invalid aria2c input: {reason}")]
    InvalidInput { reason: String },
    #[error("aria2c executable not found on PATH")]
    MissingTool,
    #[error("aria2c timed out after {timeout:?}")]
    TimedOut { timeout: Duration },
    #[error("aria2c failed ({status}): {stderr}")]
    Exit { status: ExitStatus, stderr: String },
    #[error("aria2c reported success but output file is missing at {path}")]
    PartialOutput { path: String },
    #[error("downloaded checksum mismatch: expected {expected}, got {actual}")]
    ChecksumMismatch { expected: String, actual: String },
    #[error("aria2c I/O error: {source}")]
    Io {
        #[source]
        source: std::io::Error,
    },
}

impl From<SafeToolPathError> for Aria2Error {
    fn from(error: SafeToolPathError) -> Self {
        Self::InvalidInput {
            reason: error.to_string(),
        }
    }
}

impl From<FetchToolRunError> for Aria2Error {
    fn from(error: FetchToolRunError) -> Self {
        match error {
            FetchToolRunError::MissingTool { .. } => Self::MissingTool,
            FetchToolRunError::TimedOut { timeout, .. } => Self::TimedOut { timeout },
            FetchToolRunError::Io { source, .. } => Self::Io { source },
        }
    }
}

/// Typed `aria2c` client backed by [`Aria2Manifest`].
pub struct Aria2Tool {
    manifest: Aria2Manifest,
}

impl Aria2Tool {
    #[must_use]
    pub fn new(options: Aria2Options) -> Self {
        Self {
            manifest: Aria2Manifest::new(options),
        }
    }

    #[must_use]
    pub fn is_available(&self) -> bool {
        let probe = Aria2Manifest::new(Aria2Options {
            deadline: crate::platform::wait::PROBE,
            ..Aria2Options::default()
        });
        execute(&probe, Aria2Request::Version)
            .map(|out| out.status.success())
            .unwrap_or(false)
    }

    pub fn download(&self, url: &HttpUrl, out: &Path) -> Result<Aria2DownloadReceipt, Aria2Error> {
        let (dir, filename) = split_download_target(out)?;
        let output = execute(
            &self.manifest,
            Aria2Request::Download {
                url,
                output_dir: &dir,
                filename: &filename,
            },
        )?;
        finalize_download(output, out, None)
    }

    pub async fn download_async(
        &self,
        url: &HttpUrl,
        out: &Path,
        expected_sha256: Option<&Sha256Hex>,
    ) -> Result<Aria2DownloadReceipt, Aria2Error> {
        let (dir, filename) = split_download_target(out)?;
        let output = execute_async(
            &self.manifest,
            Aria2Request::Download {
                url,
                output_dir: &dir,
                filename: &filename,
            },
        )
        .await?;
        finalize_download(output, out, expected_sha256)
    }
}

fn split_download_target(out: &Path) -> Result<(SafeToolPath, SafeToolPath), Aria2Error> {
    let dir = out
        .parent()
        .filter(|p| !p.as_os_str().is_empty())
        .ok_or_else(|| Aria2Error::InvalidInput {
            reason: "download output path has no parent directory".into(),
        })?;
    let filename = out.file_name().ok_or_else(|| Aria2Error::InvalidInput {
        reason: "download output path has no filename".into(),
    })?;
    Ok((
        SafeToolPath::parse_non_flag(dir)?,
        SafeToolPath::parse_non_flag(Path::new(filename))?,
    ))
}

fn finalize_download(
    output: std::process::Output,
    out: &Path,
    expected_sha256: Option<&Sha256Hex>,
) -> Result<Aria2DownloadReceipt, Aria2Error> {
    if !output.status.success() {
        return Err(Aria2Error::Exit {
            status: output.status,
            stderr: stderr_excerpt(&output.stderr),
        });
    }
    if !out.is_file() {
        return Err(Aria2Error::PartialOutput {
            path: out.display().to_string(),
        });
    }
    let file = std::fs::File::open(out).map_err(|source| Aria2Error::Io { source })?;
    let _ = file.sync_all();
    let bytes = std::fs::metadata(out)
        .map_err(|source| Aria2Error::Io { source })?
        .len();
    let sha256 = sha256_file(out).map_err(|source| Aria2Error::Io { source })?;
    if let Some(expected) = expected_sha256 {
        if expected != &sha256 {
            return Err(Aria2Error::ChecksumMismatch {
                expected: expected.as_str().to_owned(),
                actual: sha256.as_str().to_owned(),
            });
        }
    }
    Ok(Aria2DownloadReceipt { bytes, sha256 })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn split_download_target_rejects_missing_parent_and_leading_dash_filename() {
        assert!(matches!(
            split_download_target(Path::new("bare-file.bin")),
            Err(Aria2Error::InvalidInput { .. })
        ));
        assert!(matches!(
            split_download_target(Path::new("/tmp/-leading-dash.bin")),
            Err(Aria2Error::InvalidInput { .. })
        ));
        let (dir, name) = split_download_target(Path::new("/tmp/dir with spaces/a b.bin")).unwrap();
        assert_eq!(dir.as_path(), Path::new("/tmp/dir with spaces"));
        assert_eq!(name.as_path(), Path::new("a b.bin"));
    }

    #[test]
    fn finalize_download_detects_missing_file_and_checksum_mismatch() {
        let dir = kernal_api::fs::TemporaryDirectory::new().unwrap();
        let ok_status = std::process::Command::new(std::env::current_exe().unwrap())
            .arg("--list")
            .output()
            .unwrap()
            .status;
        let missing = dir.path().join("absent.bin");
        assert!(matches!(
            finalize_download(
                std::process::Output {
                    status: ok_status,
                    stdout: Vec::new(),
                    stderr: Vec::new(),
                },
                &missing,
                None,
            ),
            Err(Aria2Error::PartialOutput { .. })
        ));

        let present = dir.path().join("payload.bin");
        std::fs::write(&present, b"hello").unwrap();
        let wrong = Sha256Hex::parse(&"0".repeat(64)).unwrap();
        assert!(matches!(
            finalize_download(
                std::process::Output {
                    status: ok_status,
                    stdout: Vec::new(),
                    stderr: Vec::new(),
                },
                &present,
                Some(&wrong),
            ),
            Err(Aria2Error::ChecksumMismatch { .. })
        ));
    }
}
