//! Typed `curl` external downloader client (soldr#5519, soldr#5524, soldr#5548,
//! soldr#5661).
//!
//! Prefer `kernal_api::http::Client` in production Rust paths; use this
//! adapter where an external `curl` invocation is explicitly required.

mod manifest;

use std::path::Path;
use std::process::{ExitStatus, Output};
use std::time::Duration;

use soldr_core::core::tools::async_transport::{AsyncCommandPolicy, CancellationToken};

use manifest::{CurlManifest, CurlRequest};
pub use manifest::{CurlOptions, CurlRetries, MaxRedirects};

use crate::fetch::tools::{
    execute_async_with_policy, sha256_file, stderr_excerpt, FetchToolRunError, HttpUrl,
    SafeToolPath, SafeToolPathError, Sha256Hex, ToolManifest as _,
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
    #[error("curl command was cancelled")]
    Cancelled,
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
            FetchToolRunError::Cancelled { .. } => Self::Cancelled,
            FetchToolRunError::Io { source, .. } => Self::Io { source },
        }
    }
}

/// Typed `curl` client backed by [`CurlManifest`].
pub struct CurlTool {
    manifest: CurlManifest,
    deadline_override: Option<Duration>,
    cancellation: Option<CancellationToken>,
}

impl CurlTool {
    pub fn new(options: CurlOptions) -> Result<Self, CurlError> {
        let manifest = CurlManifest::new(options).map_err(|reason| CurlError::InvalidInput {
            reason: reason.to_owned(),
        })?;
        Ok(Self {
            manifest,
            deadline_override: None,
            cancellation: None,
        })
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

    #[cfg(test)]
    fn with_program_for_test(mut self, program: std::path::PathBuf) -> Self {
        self.manifest = self.manifest.with_program(program);
        self
    }

    fn policy(&self) -> AsyncCommandPolicy {
        let mut policy = AsyncCommandPolicy::new(
            self.deadline_override
                .unwrap_or_else(|| self.manifest.deadline()),
        );
        if let Some(token) = &self.cancellation {
            policy = policy.with_cancellation(token.clone());
        }
        policy
    }

    pub async fn version(&self) -> Result<String, CurlError> {
        let policy = self.policy();
        let out = execute_async_with_policy(&self.manifest, CurlRequest::Version, &policy).await?;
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

    pub async fn download(
        &self,
        url: &HttpUrl,
        output: &Path,
        expected_sha256: Option<&Sha256Hex>,
    ) -> Result<CurlDownloadReceipt, CurlError> {
        let safe_output = SafeToolPath::parse_non_flag(output)?;
        let policy = self.policy();
        let out = execute_async_with_policy(
            &self.manifest,
            CurlRequest::Download {
                url,
                output: &safe_output,
            },
            &policy,
        )
        .await?;
        finalize_curl_download(out, output, expected_sha256)
    }

    pub async fn head(&self, url: &HttpUrl) -> Result<String, CurlError> {
        let policy = self.policy();
        let out =
            execute_async_with_policy(&self.manifest, CurlRequest::Head { url }, &policy).await?;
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

    fn write_hanging_curl_script(dir: &Path, pid_file: &Path) -> std::path::PathBuf {
        let script = dir.join("fake-curl.sh");
        let body = format!(
            "#!/bin/sh\nsleep 30 &\nCHILD=$!\nprintf '%s\\n' \"$CHILD\" > \"{}\"\nwait \"$CHILD\"\n",
            pid_file.display()
        );
        std::fs::write(&script, body).expect("write fake curl script");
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
        panic!("timed out waiting for fake curl grandchild pid file");
    }

    async fn assert_pid_not_alive(pid: u32) {
        let proc_dir = std::path::PathBuf::from(format!("/proc/{pid}"));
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
        panic!("grandchild pid {pid} survived async curl teardown (orphan leak)");
    }

    #[kernal_api::rt::tokio::test(crate = "kernal_api::rt::tokio")]
    async fn curl_download_cancellation_terminates_process_group_with_no_orphan() {
        if crate::platform::host::facts::os() != crate::platform::host::facts::HostOs::Linux {
            return;
        }
        let dir = kernal_api::fs::TemporaryDirectory::new().expect("tempdir");
        let pid_file = dir.path().join("curl-cancel.pid");
        let fake_curl = write_hanging_curl_script(dir.path(), &pid_file);

        let token = CancellationToken::new();
        let tool = CurlTool::new(CurlOptions::default())
            .expect("curl options")
            .with_deadline(Duration::from_secs(30))
            .with_cancellation(token.clone())
            .with_program_for_test(fake_curl);

        let url = HttpUrl::parse("https://example.com/slow.tar.zst").expect("url");
        let out_path = dir.path().join("slow.tar.zst");

        let cancel_task = {
            let pid_file = pid_file.clone();
            let token = token.clone();
            kernal_api::rt::tokio::spawn(async move {
                let pid = wait_for_pid_file(&pid_file).await;
                token.cancel();
                pid
            })
        };

        let result = tool.download(&url, &out_path, None).await;
        let grandchild_pid = cancel_task.await.expect("cancel task");
        assert!(
            matches!(result, Err(CurlError::Cancelled)),
            "expected CurlError::Cancelled, got {result:?}"
        );
        assert_pid_not_alive(grandchild_pid).await;
    }

    #[kernal_api::rt::tokio::test(crate = "kernal_api::rt::tokio")]
    async fn curl_download_timeout_terminates_process_group_with_no_orphan() {
        if crate::platform::host::facts::os() != crate::platform::host::facts::HostOs::Linux {
            return;
        }
        let dir = kernal_api::fs::TemporaryDirectory::new().expect("tempdir");
        let pid_file = dir.path().join("curl-timeout.pid");
        let fake_curl = write_hanging_curl_script(dir.path(), &pid_file);

        let tool = CurlTool::new(CurlOptions::default())
            .expect("curl options")
            .with_deadline(Duration::from_millis(350))
            .with_program_for_test(fake_curl);

        let url = HttpUrl::parse("https://example.com/timeout.tar.zst").expect("url");
        let out_path = dir.path().join("timeout.tar.zst");

        let result = tool.download(&url, &out_path, None).await;
        assert!(
            matches!(result, Err(CurlError::TimedOut { .. })),
            "expected CurlError::TimedOut, got {result:?}"
        );
        if let Ok(text) = std::fs::read_to_string(&pid_file) {
            if let Ok(grandchild_pid) = text.trim().parse::<u32>() {
                assert_pid_not_alive(grandchild_pid).await;
            }
        }
    }
}
