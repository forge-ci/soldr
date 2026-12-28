//! Typed external tool adapters for `soldr-cache` (soldr#5511, soldr#5519,
//! soldr#5524, soldr#5661).
//!
//! Each external tool owns a private `manifest` module implementing
//! [`ToolManifest`]. Only that manifest may spell executable names, fixed
//! flags, option syntax, and output format switches, and every subprocess
//! routes through [`soldr_core::core::ManagedCommand`] with an explicit
//! [`soldr_core::core::ChildEnvPolicy`] and a single wall-clock deadline via
//! [`soldr_core::core::tools::async_transport::execute_command_async`].

use std::ffi::{OsStr, OsString};
use std::io;
use std::path::{Path, PathBuf};
use std::process::{Command, Output, Stdio};
use std::time::Duration;

use soldr_core::core::tools::async_transport::{
    execute_command_async, execute_command_with_stdin_async, AsyncCommandOutcome,
    AsyncCommandPolicy, TerminationReason,
};

pub mod archive;
pub mod btrfs;
pub mod erofs;
pub mod native;

#[cfg(test)]
pub(crate) mod fs_fixture;

/// Maximum bytes preserved from child stderr in structured tool error messages.
const MAX_STDERR_EXCERPT_BYTES: usize = 512;

/// Implement per tool, not per caller. The request type belongs to the
/// manifest so one tool cannot receive another tool's flags (soldr#5524).
pub(crate) trait ToolManifest {
    type Request<'a>;

    fn render(&self, request: Self::Request<'_>) -> Command;
    fn deadline(&self) -> Duration;
    fn context(&self) -> &'static str;
}

/// Low-level execution failure from [`execute_async`]. Tool adapters map this
/// into their domain error enum so callers can distinguish missing tools,
/// timeouts, cancellation, and unexpected I/O failures without string matching.
#[derive(Debug, thiserror::Error)]
pub enum ToolRunError {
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

pub(crate) async fn execute_async<M: ToolManifest>(
    manifest: &M,
    request: M::Request<'_>,
) -> Result<Output, ToolRunError> {
    let policy = AsyncCommandPolicy::new(manifest.deadline());
    execute_async_with_policy(manifest, request, &policy).await
}

pub(crate) async fn execute_async_with_policy<M: ToolManifest>(
    manifest: &M,
    request: M::Request<'_>,
    policy: &AsyncCommandPolicy,
) -> Result<Output, ToolRunError> {
    let cmd = manifest.render(request);
    let context = manifest.context();
    let outcome = execute_command_async(cmd, policy).await;
    map_async_outcome(outcome, context, policy.deadline)
}

pub(crate) async fn execute_with_stdin_async<M: ToolManifest>(
    manifest: &M,
    request: M::Request<'_>,
    stdin: Stdio,
    policy: &AsyncCommandPolicy,
) -> Result<Output, ToolRunError> {
    let cmd = manifest.render(request);
    let context = manifest.context();
    let outcome = execute_command_with_stdin_async(cmd, stdin, policy).await;
    map_async_outcome(outcome, context, policy.deadline)
}

fn map_async_outcome(
    outcome: AsyncCommandOutcome,
    context: &'static str,
    timeout: Duration,
) -> Result<Output, ToolRunError> {
    match outcome.reason {
        TerminationReason::Completed(status) => Ok(Output {
            status,
            stdout: outcome.stdout,
            stderr: outcome.stderr,
        }),
        TerminationReason::TimedOut => Err(ToolRunError::TimedOut { context, timeout }),
        TerminationReason::Cancelled => Err(ToolRunError::Cancelled { context }),
        TerminationReason::SpawnFailed(io::ErrorKind::NotFound) => {
            Err(ToolRunError::MissingTool { context })
        }
        TerminationReason::SpawnFailed(kind) => Err(ToolRunError::Io {
            context,
            source: io::Error::new(kind, "failed to spawn external tool"),
        }),
        TerminationReason::OutputLimitExceeded { stream } => Err(ToolRunError::Io {
            context,
            source: io::Error::other(format!("async command {stream} exceeded output limit")),
        }),
        TerminationReason::IoFailed(kind) => Err(ToolRunError::Io {
            context,
            source: io::Error::new(kind, "async command pipe I/O failed"),
        }),
    }
}

/// Validated non-empty OS-native path safe to pass to an external tool
/// manifest without NUL bytes or lossy UTF-8 conversion.
#[derive(Clone, Debug, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub struct SafePath(PathBuf);

/// Validation failure when constructing a [`SafePath`].
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum SafePathError {
    #[error("path must not be empty")]
    Empty,
    #[error("path must not contain interior NUL bytes")]
    InteriorNul,
    #[error("path {path:?} starts with '-' and is rejected for this tool position")]
    LeadingDash { path: String },
}

impl SafePath {
    /// Validate any non-empty, NUL-free OS-native path (may start with `-` when
    /// the owning manifest separates options with `--`).
    pub fn parse(path: impl AsRef<Path>) -> Result<Self, SafePathError> {
        let raw = path.as_ref();
        if raw.as_os_str().is_empty() {
            return Err(SafePathError::Empty);
        }
        if os_str_contains_nul(raw.as_os_str()) {
            return Err(SafePathError::InteriorNul);
        }
        Ok(Self(raw.to_path_buf()))
    }

    /// Validate a non-empty, NUL-free path that also does not start with `-`,
    /// for tools or flag positions that do not accept `--` option termination.
    pub fn parse_non_flag(path: impl AsRef<Path>) -> Result<Self, SafePathError> {
        let parsed = Self::parse(path)?;
        if parsed.has_leading_dash() {
            return Err(SafePathError::LeadingDash {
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

    /// True when the raw path begins with `-` (flag-injection hazard unless
    /// preceded by `--` or `./`).
    #[must_use]
    pub fn has_leading_dash(&self) -> bool {
        self.0.to_string_lossy().starts_with('-')
    }
}

impl AsRef<Path> for SafePath {
    fn as_ref(&self) -> &Path {
        self.as_path()
    }
}

/// Concatenate a static ASCII flag prefix (e.g. `"-o"`) with an OS-native path
/// without lossy UTF-8 conversion.
pub(crate) fn prefix_os_arg(prefix: &str, path: &SafePath) -> OsString {
    let mut out = OsString::from(prefix);
    out.push(path.as_os_str());
    out
}

/// Bounded UTF-8 stderr excerpt for structured diagnostics.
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

fn os_str_contains_nul(value: &OsStr) -> bool {
    value.to_string_lossy().contains('\0')
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn safe_path_rejects_empty_and_nul_but_preserves_spaces_and_leading_dashes() {
        assert_eq!(SafePath::parse(""), Err(SafePathError::Empty));
        assert_eq!(
            SafePath::parse("bad\0path"),
            Err(SafePathError::InteriorNul)
        );

        let spaced = SafePath::parse("/tmp/cache dir with spaces/item.tar.zst").unwrap();
        assert_eq!(
            spaced.as_path(),
            Path::new("/tmp/cache dir with spaces/item.tar.zst")
        );
        assert!(!spaced.has_leading_dash());

        let dashed = SafePath::parse("-checkpoint=1.tar").unwrap();
        assert!(dashed.has_leading_dash());
        assert!(matches!(
            SafePath::parse_non_flag("-checkpoint=1.tar"),
            Err(SafePathError::LeadingDash { .. })
        ));
    }

    #[test]
    fn stderr_excerpt_bounds_long_output_on_utf8_boundary() {
        let long = "é".repeat(400);
        let excerpt = stderr_excerpt(long.as_bytes());
        assert!(excerpt.ends_with("...(truncated)"));
        assert!(excerpt.len() <= MAX_STDERR_EXCERPT_BYTES + "...(truncated)".len());
    }
}
