//! Typed external tool adapters for `soldr-fetch` (soldr#5511, soldr#5519,
//! soldr#5524, soldr#5548, soldr#5661).
//!
//! Each external tool owns a private `manifest` module implementing
//! [`ToolManifest`]. Only that manifest spells executable names, fixed flags,
//! option syntax, and output switches. Every subprocess routes through
//! [`soldr_core::core::ManagedCommand`] with an explicit
//! [`soldr_core::core::ChildEnvPolicy`] and a single wall-clock deadline via
//! [`soldr_core::core::tools::async_transport::execute_command_async`] (or
//! [`soldr_core::core::tools::async_transport::execute_status_async`] for
//! inherited-stdio progress commands), so caller cancellation immediately
//! terminates the owned child process group.

use std::ffi::OsStr;
use std::io::{self, Read};
use std::path::{Path, PathBuf};
use std::process::{Command, ExitStatus, Output};
use std::time::Duration;

use kernal_api::hash::Sha256Hasher;
use soldr_core::core::tools::async_transport::{
    execute_command_async, execute_status_async as transport_execute_status_async,
    AsyncCommandOutcome, AsyncCommandPolicy, TerminationReason,
};

pub mod aria2;
pub mod binary_probe;
pub mod curl;
pub mod rustup_init;
pub mod uv_env;
pub mod xcrun;

const MAX_STDERR_EXCERPT_BYTES: usize = 512;

/// Implement per tool, not per caller. The request type belongs to the
/// manifest so one tool cannot receive another tool's flags (soldr#5524).
pub(crate) trait ToolManifest {
    type Request<'a>;

    fn render(&self, request: Self::Request<'_>) -> Command;
    fn deadline(&self) -> Duration;
    fn context(&self) -> &'static str;
}

/// Low-level execution failure from [`execute_async`] or [`execute_status_async`].
#[derive(Debug, thiserror::Error)]
pub enum FetchToolRunError {
    #[error("{context}: executable not found on PATH")]
    MissingTool { context: &'static str },
    #[error("{context}: timed out after {timeout:?}")]
    TimedOut {
        context: &'static str,
        timeout: Duration,
    },
    #[error("{context}: cancelled")]
    Cancelled { context: &'static str },
    #[error("{context}: {source}")]
    Io {
        context: &'static str,
        #[source]
        source: io::Error,
    },
}

/// Execute a manifest request asynchronously through `async_transport` with
/// bounded capture, monotonic deadline, and drop-safe process-group cleanup.
pub(crate) async fn execute_async<M: ToolManifest>(
    manifest: &M,
    request: M::Request<'_>,
) -> Result<Output, FetchToolRunError> {
    let policy = AsyncCommandPolicy::new(manifest.deadline());
    execute_async_with_policy(manifest, request, &policy).await
}

pub(crate) async fn execute_async_with_policy<M: ToolManifest>(
    manifest: &M,
    request: M::Request<'_>,
    policy: &AsyncCommandPolicy,
) -> Result<Output, FetchToolRunError> {
    let cmd = manifest.render(request);
    let context = manifest.context();
    let outcome = execute_command_async(cmd, policy).await;
    map_async_outcome(outcome, context, policy.deadline)
}

/// Execute a manifest request asynchronously inheriting stdio so live progress
/// remains visible, while enforcing monotonic deadline and drop-safe process
/// group cleanup.
pub(crate) async fn execute_status_async<M: ToolManifest>(
    manifest: &M,
    request: M::Request<'_>,
    policy: &AsyncCommandPolicy,
) -> Result<ExitStatus, FetchToolRunError> {
    let cmd = manifest.render(request);
    let context = manifest.context();
    let outcome = transport_execute_status_async(cmd, policy).await;
    map_async_outcome(outcome, context, policy.deadline).map(|output| output.status)
}

fn map_async_outcome(
    outcome: AsyncCommandOutcome,
    context: &'static str,
    timeout: Duration,
) -> Result<Output, FetchToolRunError> {
    match outcome.reason {
        TerminationReason::Completed(status) => Ok(Output {
            status,
            stdout: outcome.stdout,
            stderr: outcome.stderr,
        }),
        TerminationReason::TimedOut => Err(FetchToolRunError::TimedOut { context, timeout }),
        TerminationReason::Cancelled => Err(FetchToolRunError::Cancelled { context }),
        TerminationReason::SpawnFailed(io::ErrorKind::NotFound) => {
            Err(FetchToolRunError::MissingTool { context })
        }
        TerminationReason::SpawnFailed(kind) => Err(FetchToolRunError::Io {
            context,
            source: io::Error::new(kind, "failed to spawn external tool"),
        }),
        TerminationReason::OutputLimitExceeded { stream } => Err(FetchToolRunError::Io {
            context,
            source: io::Error::other(format!("async command {stream} exceeded output limit")),
        }),
        TerminationReason::IoFailed(kind) => Err(FetchToolRunError::Io {
            context,
            source: io::Error::new(kind, "async command pipe I/O failed"),
        }),
    }
}

/// Validated OS-native path safe for external tool manifests.
#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct SafeToolPath(PathBuf);

#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum SafeToolPathError {
    #[error("path must not be empty")]
    Empty,
    #[error("path must not contain interior NUL bytes")]
    InteriorNul,
    #[error("path {path:?} starts with '-' and is rejected for this tool position")]
    LeadingDash { path: String },
}

impl SafeToolPath {
    pub fn parse(path: impl AsRef<Path>) -> Result<Self, SafeToolPathError> {
        let raw = path.as_ref();
        if raw.as_os_str().is_empty() {
            return Err(SafeToolPathError::Empty);
        }
        if raw.as_os_str().to_string_lossy().contains('\0') {
            return Err(SafeToolPathError::InteriorNul);
        }
        Ok(Self(raw.to_path_buf()))
    }

    pub fn parse_non_flag(path: impl AsRef<Path>) -> Result<Self, SafeToolPathError> {
        let parsed = Self::parse(path)?;
        if parsed.0.to_string_lossy().starts_with('-') {
            return Err(SafeToolPathError::LeadingDash {
                path: parsed.0.display().to_string(),
            });
        }
        Ok(parsed)
    }

    #[must_use]
    pub fn as_path(&self) -> &Path {
        &self.0
    }

    #[must_use]
    pub fn as_os_str(&self) -> &OsStr {
        self.0.as_os_str()
    }
}

/// Validated `http://` or `https://` URL safe to pass to downloader manifests.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct HttpUrl(String);

#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum HttpUrlError {
    #[error("URL must not be empty")]
    Empty,
    #[error("URL must not start with '-' or contain control/whitespace characters")]
    UnsafeCharacters,
    #[error("URL must use http:// or https:// scheme (got {scheme:?})")]
    UnsupportedScheme { scheme: String },
    #[error("invalid URL: {reason}")]
    Parse { reason: String },
}

impl HttpUrl {
    pub fn parse(raw: &str) -> Result<Self, HttpUrlError> {
        if raw.is_empty() {
            return Err(HttpUrlError::Empty);
        }
        if raw.starts_with('-') || raw.chars().any(|c| c.is_control() || c.is_whitespace()) {
            return Err(HttpUrlError::UnsafeCharacters);
        }
        let parsed = url::Url::parse(raw).map_err(|err| HttpUrlError::Parse {
            reason: err.to_string(),
        })?;
        match parsed.scheme() {
            "http" | "https" => Ok(Self(raw.to_owned())),
            other => Err(HttpUrlError::UnsupportedScheme {
                scheme: other.to_owned(),
            }),
        }
    }

    #[must_use]
    pub fn as_str(&self) -> &str {
        &self.0
    }
}

/// Validated lowercase 64-character SHA-256 hex digest.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct Sha256Hex(String);

#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum Sha256HexError {
    #[error("SHA-256 digest must be 64 ASCII hex characters (got {len} chars)")]
    InvalidFormat { len: usize },
}

impl Sha256Hex {
    pub fn parse(raw: &str) -> Result<Self, Sha256HexError> {
        let trimmed = raw.trim();
        if trimmed.len() != 64 || !trimmed.bytes().all(|b| b.is_ascii_hexdigit()) {
            return Err(Sha256HexError::InvalidFormat { len: trimmed.len() });
        }
        Ok(Self(trimmed.to_ascii_lowercase()))
    }

    #[must_use]
    pub fn as_str(&self) -> &str {
        &self.0
    }
}

/// Compute lowercase hex SHA-256 of a file on disk.
pub(crate) fn sha256_file(path: &Path) -> io::Result<Sha256Hex> {
    let mut file = std::fs::File::open(path)?;
    let mut hasher = Sha256Hasher::new();
    let mut buf = [0u8; 64 * 1024];
    loop {
        let read = file.read(&mut buf)?;
        if read == 0 {
            break;
        }
        hasher.update(&buf[..read]);
    }
    Ok(Sha256Hex(hasher.finalize().to_hex()))
}

pub(crate) fn stderr_excerpt(stderr: &[u8]) -> String {
    let raw = String::from_utf8_lossy(stderr);
    let trimmed = raw.trim();
    if trimmed.len() <= MAX_STDERR_EXCERPT_BYTES {
        return trimmed.to_owned();
    }
    let mut end = MAX_STDERR_EXCERPT_BYTES;
    while end > 0 && !trimmed.is_char_boundary(end) {
        end -= 1;
    }
    format!("{}...(truncated)", &trimmed[..end])
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn http_url_rejects_flag_injection_file_scheme_and_whitespace() {
        assert!(matches!(HttpUrl::parse(""), Err(HttpUrlError::Empty)));
        assert!(matches!(
            HttpUrl::parse("--config=evil"),
            Err(HttpUrlError::UnsafeCharacters)
        ));
        assert!(matches!(
            HttpUrl::parse("https://example.com/a b"),
            Err(HttpUrlError::UnsafeCharacters)
        ));
        assert!(matches!(
            HttpUrl::parse("file:///etc/passwd"),
            Err(HttpUrlError::UnsupportedScheme { .. })
        ));
        assert_eq!(
            HttpUrl::parse("https://example.com/pkg.tar.zst")
                .unwrap()
                .as_str(),
            "https://example.com/pkg.tar.zst"
        );
    }

    #[test]
    fn sha256_hex_validates_length_and_normalizes_case() {
        assert!(Sha256Hex::parse("abc").is_err());
        assert!(Sha256Hex::parse(&"z".repeat(64)).is_err());
        let upper = "A".repeat(64);
        assert_eq!(Sha256Hex::parse(&upper).unwrap().as_str(), "a".repeat(64));
    }

    #[test]
    fn execute_async_classifies_missing_tool_on_single_thread_runtime() {
        struct MissingManifest;

        impl ToolManifest for MissingManifest {
            type Request<'a> = ();

            fn render(&self, _request: ()) -> Command {
                soldr_core::core::ManagedCommand::new(
                    "soldr-definitely-nonexistent-tool-5519",
                    soldr_core::core::ChildEnvPolicy::Probe,
                )
                .into_command()
            }

            fn deadline(&self) -> Duration {
                Duration::from_secs(5)
            }

            fn context(&self) -> &'static str {
                "missing tool probe"
            }
        }

        let rt = kernal_api::rt::tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        let err = rt
            .block_on(execute_async(&MissingManifest, ()))
            .expect_err("missing tool must fail");
        assert!(matches!(
            err,
            FetchToolRunError::MissingTool {
                context: "missing tool probe"
            }
        ));
    }
}
