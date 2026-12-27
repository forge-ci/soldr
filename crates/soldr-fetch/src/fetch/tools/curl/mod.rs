//! Typed `curl` external downloader client (soldr#5519, soldr#5524, soldr#5548).
//!
//! Prefer `kernal_api::http::Client` in production Rust paths; use this
//! adapter where an external `curl` invocation is explicitly required.

mod manifest;

use std::path::Path;
use std::process::{ExitStatus, Output};
use std::time::Duration;

use manifest::{CurlManifest, CurlRequest};
pub use manifest::{CurlOptions, CurlRetries, MaxRedirects};

use crate::fetch::tools::{
    execute, execute_async, sha256_file, stderr_excerpt, FetchToolRunError, HttpUrl, SafeToolPath,
    SafeToolPathError, Sha256Hex,
};

/// Verified download receipt from [`CurlTool`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CurlDownloadReceipt {
    pub bytes: u64,
    pub sha256: Sha256Hex,
}

/// Structured failure from [`CurlTool`].
#[derive(Debug, thiserror::Error)]
pub enum CurlError {
    #[error("invalid curl option or path: {reason}")]
    InvalidInput { reason: String },
    #[error("curl executable not found on PATH")]
    MissingTool,
    #[error("curl timed out after {timeout:?}")]
    TimedOut { timeout: Duration },
    #[error("curl failed ({status}): {stderr}")]
    Exit { status: ExitStatus, stderr: String },
    #[error("curl reported success but output file is missing at {path}")]
    PartialOutput { path: String },
    #[error("downloaded checksum mismatch: expected {expected}, got {actual}")]
    ChecksumMismatch { expected: String, actual: String },
    #[error("curl returned non-UTF-8 output")]
    InvalidOutput,
    #[error("curl I/O error: {source}")]
    Io {
        #[source]
        source: std::io::Error,
    },
}

impl From<SafeToolPathError> for CurlError {
    fn from(error: SafeToolPathError) -> Self {
        Self::InvalidInput {
            reason: error.to_string(),
        }
    }
}

impl From<FetchToolRunError> for CurlError {
    fn from(error: FetchToolRunError) -> Self {
        match error {
            FetchToolRunError::MissingTool { .. } => Self::MissingTool,
            FetchToolRunError::TimedOut { timeout, .. } => Self::TimedOut { timeout },
            FetchToolRunError::Io { source, .. } => Self::Io { source },
        }
    }
}

/// Typed `curl` client backed by [`CurlManifest`].
pub struct CurlTool {
    manifest: CurlManifest,
}

impl CurlTool {
    pub fn new(options: CurlOptions) -> Result<Self, CurlError> {
        let manifest = CurlManifest::new(options).map_err(|reason| CurlError::InvalidInput {
            reason: reason.to_owned(),
        })?;
        Ok(Self { manifest })
    }

    pub fn version(&self) -> Result<String, CurlError> {
        let out = execute(&self.manifest, CurlRequest::Version)?;
        if !out.status.success() {
            return Err(CurlError::Exit {
                status: out.status,
                stderr: stderr_excerpt(&out.stderr),
            });
        }
        let text = String::from_utf8(out.stdout).map_err(|_| CurlError::InvalidOutput)?;
        text.lines()
            .find(|l| !l.trim().is_empty())
            .map(|l| l.trim().to_owned())
            .ok_or(CurlError::InvalidOutput)
    }

    pub async fn download_async(
        &self,
        url: &HttpUrl,
        output: &Path,
        expected_sha256: Option<&Sha256Hex>,
    ) -> Result<CurlDownloadReceipt, CurlError> {
        let safe_output = SafeToolPath::parse_non_flag(output)?;
        let out = execute_async(
            &self.manifest,
            CurlRequest::Download {
                url,
                output: &safe_output,
            },
        )
        .await?;
        finalize_curl_download(out, output, expected_sha256)
    }

    pub async fn head_async(&self, url: &HttpUrl) -> Result<String, CurlError> {
        let out = execute_async(&self.manifest, CurlRequest::Head { url }).await?;
        if !out.status.success() {
            return Err(CurlError::Exit {
                status: out.status,
                stderr: stderr_excerpt(&out.stderr),
            });
        }
        String::from_utf8(out.stdout).map_err(|_| CurlError::InvalidOutput)
    }
}

fn finalize_curl_download(
    out: Output,
    output_path: &Path,
    expected_sha256: Option<&Sha256Hex>,
) -> Result<CurlDownloadReceipt, CurlError> {
    if !out.status.success() {
        return Err(CurlError::Exit {
            status: out.status,
            stderr: stderr_excerpt(&out.stderr),
        });
    }
    if !output_path.is_file() {
        return Err(CurlError::PartialOutput {
            path: output_path.display().to_string(),
        });
    }
    let bytes = std::fs::metadata(output_path)
        .map_err(|source| CurlError::Io { source })?
        .len();
    let sha256 = sha256_file(output_path).map_err(|source| CurlError::Io { source })?;
    if let Some(expected) = expected_sha256 {
        if expected != &sha256 {
            return Err(CurlError::ChecksumMismatch {
                expected: expected.as_str().to_owned(),
                actual: sha256.as_str().to_owned(),
            });
        }
    }
    Ok(CurlDownloadReceipt { bytes, sha256 })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn curl_finalize_verifies_checksum_and_catches_mismatch_or_missing_output() {
        let dir = kernal_api::fs::TemporaryDirectory::new().unwrap();
        let file = dir.path().join("artifact.bin");
        std::fs::write(&file, b"soldr-curl-payload").unwrap();
        let ok_status = std::process::Command::new(std::env::current_exe().unwrap())
            .arg("--list")
            .output()
            .unwrap()
            .status;

        let actual_sha = sha256_file(&file).unwrap();
        let receipt = finalize_curl_download(
            Output {
                status: ok_status,
                stdout: Vec::new(),
                stderr: Vec::new(),
            },
            &file,
            Some(&actual_sha),
        )
        .unwrap();
        assert_eq!(receipt.bytes, b"soldr-curl-payload".len() as u64);
        assert_eq!(receipt.sha256, actual_sha);

        let bad_sha = Sha256Hex::parse(&"f".repeat(64)).unwrap();
        assert!(matches!(
            finalize_curl_download(
                Output {
                    status: ok_status,
                    stdout: Vec::new(),
                    stderr: Vec::new(),
                },
                &file,
                Some(&bad_sha),
            ),
            Err(CurlError::ChecksumMismatch { .. })
        ));
    }
}
