//! Typed platform tool operations behind sealed invocation manifests (soldr#5520).
//!
//! Every external container, shell, process, and host operation in this module
//! follows the contract from soldr#5511 / #5524 / #5548:
//!
//! 1. Immutable, validated inputs and closed enums at construction/request time.
//! 2. A private, exhaustive per-tool [`PlatformManifest`] that alone translates
//!    structured requests into an OS-native [`InvocationPlan`].
//! 3. Bounded async execution through [`CommandRunner`] / [`SystemRunner`] with
//!    process-group isolation, cancellation cleanup, and secret redaction.
//! 4. Immediate typed decoding of outputs and operation-specific exit semantics.

pub mod container;
mod exec;
pub mod host;
mod host_parsers;
pub mod process;
pub mod shell;
pub mod systemd;

#[cfg(test)]
#[path = "ops_tests.rs"]
mod tests;

use std::ffi::{OsStr, OsString};
use std::fmt;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::Arc;
use std::time::Duration;

use crate::platform::host::facts::HostOs;

pub use exec::{CommandRunner, SystemRunner};

/// Privilege and mutation classification for every rendered invocation plan.
///
/// Separates read-only host probes from local mutations and privileged
/// elevation requests so callers and audits can distinguish them statically.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum PrivilegeClass {
    /// Side-effect-free host or container inspection.
    ReadOnlyProbe,
    /// Local state or process mutation under the caller's existing privilege.
    LocalMutation,
    /// Explicit privilege elevation (e.g., Windows UAC `RunAs` relaunch).
    PrivilegedElevation,
}

/// Standard stream handling policy for a rendered invocation.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum StreamPolicy {
    /// Close stdin and capture both stdout and stderr with bounded pipe drains.
    Capture,
    /// Inherit the parent's stdio streams (used for interactive or elevated runs).
    Inherit,
}

/// Validated environment variable name (non-empty, ASCII identifier-safe, no
/// `'='`, whitespace, or NUL).
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub struct EnvVarName(String);

impl EnvVarName {
    /// Validate an environment variable name for child process injection.
    pub fn parse(raw: &str) -> Result<Self, CommandError> {
        let valid = !raw.is_empty()
            && raw.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'_')
            && !raw.as_bytes()[0].is_ascii_digit();
        if !valid {
            return Err(CommandError::InvalidInput {
                context: "environment variable name",
                detail: format!("invalid environment variable name `{raw}`"),
            });
        }
        Ok(Self(raw.to_owned()))
    }

    /// Borrow the validated variable name.
    #[must_use]
    pub fn as_str(&self) -> &str {
        &self.0
    }
}

/// Opaque secret string whose `Debug` and `Display` representations never leak
/// the underlying bytes.
#[derive(Clone, PartialEq, Eq)]
pub struct SecretValue(String);

impl SecretValue {
    /// Wrap a secret value so it is redacted from diagnostics and plans.
    #[must_use]
    pub fn new(raw: impl Into<String>) -> Self {
        Self(raw.into())
    }

    /// Expose the raw secret strictly at the boundary that needs it.
    #[must_use]
    pub fn expose(&self) -> &str {
        &self.0
    }
}

impl fmt::Debug for SecretValue {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("[REDACTED]")
    }
}

impl fmt::Display for SecretValue {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("[REDACTED]")
    }
}

/// One environment variable value attached to an [`InvocationPlan`].
#[derive(Clone, PartialEq, Eq)]
pub enum EnvVarValue {
    /// Non-sensitive OS-native value.
    Plain(OsString),
    /// Sensitive value masked in redacted plan summaries and error excerpts.
    Secret(SecretValue),
}

impl EnvVarValue {
    /// Construct a plain value from any OS-native string.
    #[must_use]
    pub fn plain(value: impl Into<OsString>) -> Self {
        Self::Plain(value.into())
    }

    /// Construct a redacted secret value.
    #[must_use]
    pub fn secret(value: SecretValue) -> Self {
        Self::Secret(value)
    }

    pub(crate) fn as_os_str(&self) -> &OsStr {
        match self {
            Self::Plain(v) => v.as_os_str(),
            Self::Secret(s) => OsStr::new(s.expose()),
        }
    }

    fn redacted_display(&self) -> String {
        match self {
            Self::Plain(v) => v.to_string_lossy().into_owned(),
            Self::Secret(_) => "[REDACTED]".to_owned(),
        }
    }
}

impl fmt::Debug for EnvVarValue {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Plain(v) => f.debug_tuple("Plain").field(v).finish(),
            Self::Secret(_) => f.write_str("Secret([REDACTED])"),
        }
    }
}

/// Explicit environment inheritance policy for a rendered invocation.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub enum EnvPolicy {
    /// Inherit the parent environment unchanged.
    #[default]
    Inherit,
    /// Inherit the parent environment with explicit validated overrides.
    InheritWith(Vec<(EnvVarName, EnvVarValue)>),
    /// Start from a cleared environment and populate only the listed entries.
    Clean(Vec<(EnvVarName, EnvVarValue)>),
}

impl EnvPolicy {
    pub(crate) fn apply(&self, command: &mut Command) {
        match self {
            Self::Inherit => {}
            Self::InheritWith(entries) => {
                for (key, value) in entries {
                    crate::bootstrap_env::set_command_env(command, key.as_str(), value.as_os_str());
                }
            }
            Self::Clean(entries) => {
                crate::bootstrap_env::clear_command_env(command);
                for (key, value) in entries {
                    crate::bootstrap_env::set_command_env(command, key.as_str(), value.as_os_str());
                }
            }
        }
    }

    fn secret_literals(&self) -> Vec<&str> {
        let entries = match self {
            Self::Inherit => &[][..],
            Self::InheritWith(entries) | Self::Clean(entries) => entries.as_slice(),
        };
        entries
            .iter()
            .filter_map(|(_, value)| match value {
                EnvVarValue::Plain(_) => None,
                EnvVarValue::Secret(secret) if !secret.expose().is_empty() => Some(secret.expose()),
                EnvVarValue::Secret(_) => None,
            })
            .collect()
    }
}

/// Pure, immutable, OS-native invocation plan rendered by a tool manifest.
///
/// Separates deterministic argv/env/policy rendering from process execution so
/// manifests can be unit-tested and inspected by stub runners without spawning.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct InvocationPlan {
    program: OsString,
    args: Vec<OsString>,
    current_dir: Option<PathBuf>,
    env_policy: EnvPolicy,
    deadline: Duration,
    stream_policy: StreamPolicy,
    privilege: PrivilegeClass,
    context: &'static str,
    redacted_arg_indices: Vec<usize>,
}

impl InvocationPlan {
    pub(crate) fn new(
        program: impl Into<OsString>,
        args: Vec<OsString>,
        deadline: Duration,
        stream_policy: StreamPolicy,
        privilege: PrivilegeClass,
        context: &'static str,
    ) -> Self {
        Self {
            program: program.into(),
            args,
            current_dir: None,
            env_policy: EnvPolicy::Inherit,
            deadline,
            stream_policy,
            privilege,
            context,
            redacted_arg_indices: Vec::new(),
        }
    }

    pub(crate) fn with_current_dir(mut self, dir: Option<PathBuf>) -> Self {
        self.current_dir = dir;
        self
    }

    pub(crate) fn with_env_policy(mut self, policy: EnvPolicy) -> Self {
        self.env_policy = policy;
        self
    }

    pub(crate) fn with_redacted_arg_indices(mut self, indices: Vec<usize>) -> Self {
        self.redacted_arg_indices = indices;
        self
    }

    /// Executable program name or path.
    #[must_use]
    pub fn program(&self) -> &OsStr {
        self.program.as_os_str()
    }

    /// Ordered OS-native argument vector.
    #[must_use]
    pub fn args(&self) -> &[OsString] {
        &self.args
    }

    /// Optional working directory for the child process.
    #[must_use]
    pub fn current_dir(&self) -> Option<&Path> {
        self.current_dir.as_deref()
    }

    /// Environment policy applied to the child process.
    #[must_use]
    pub fn env_policy(&self) -> &EnvPolicy {
        &self.env_policy
    }

    /// Finite execution deadline enforced by the runner.
    #[must_use]
    pub fn deadline(&self) -> Duration {
        self.deadline
    }

    /// Standard stream policy enforced by the runner.
    #[must_use]
    pub fn stream_policy(&self) -> StreamPolicy {
        self.stream_policy
    }

    /// Privilege and mutation class of this operation.
    #[must_use]
    pub fn privilege(&self) -> PrivilegeClass {
        self.privilege
    }

    /// Human-readable operation label for diagnostics.
    #[must_use]
    pub fn context(&self) -> &'static str {
        self.context
    }

    /// Produce a redacted view safe for logs and error diagnostics.
    #[must_use]
    pub fn redacted(&self) -> RedactedInvocation {
        let args = self
            .args
            .iter()
            .enumerate()
            .map(|(idx, arg)| {
                if self.redacted_arg_indices.contains(&idx) {
                    "[REDACTED]".to_owned()
                } else {
                    arg.to_string_lossy().into_owned()
                }
            })
            .collect();
        let env_entries = match &self.env_policy {
            EnvPolicy::Inherit => Vec::new(),
            EnvPolicy::InheritWith(entries) | EnvPolicy::Clean(entries) => entries
                .iter()
                .map(|(k, v)| (k.as_str().to_owned(), v.redacted_display()))
                .collect(),
        };
        RedactedInvocation {
            program: self.program.to_string_lossy().into_owned(),
            args,
            current_dir: self.current_dir.clone(),
            env_entries,
            deadline: self.deadline,
            stream_policy: self.stream_policy,
            privilege: self.privilege,
            context: self.context,
        }
    }

    pub(crate) fn redact_text(&self, raw: &str) -> String {
        let mut redacted = raw.to_owned();
        for secret in self.env_policy.secret_literals() {
            redacted = redacted.replace(secret, "[REDACTED]");
        }
        for &idx in &self.redacted_arg_indices {
            if let Some(arg) = self.args.get(idx) {
                let text = arg.to_string_lossy();
                if !text.is_empty() {
                    redacted = redacted.replace(text.as_ref(), "[REDACTED]");
                }
            }
        }
        redacted
    }

    pub(crate) fn to_command(&self) -> Command {
        let mut cmd = Command::new(&self.program);
        cmd.args(&self.args);
        if let Some(dir) = &self.current_dir {
            cmd.current_dir(dir);
        }
        self.env_policy.apply(&mut cmd);
        cmd
    }
}

/// Redacted, diagnostic-safe snapshot of an [`InvocationPlan`].
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct RedactedInvocation {
    /// Program name or path (lossy UTF-8 for display).
    pub program: String,
    /// Rendered arguments with sensitive positions replaced by `"[REDACTED]"`.
    pub args: Vec<String>,
    /// Working directory if explicitly configured.
    pub current_dir: Option<PathBuf>,
    /// Configured environment entries with secrets replaced by `"[REDACTED]"`.
    pub env_entries: Vec<(String, String)>,
    /// Execution deadline.
    pub deadline: Duration,
    /// Stream policy.
    pub stream_policy: StreamPolicy,
    /// Privilege classification.
    pub privilege: PrivilegeClass,
    /// Operation label.
    pub context: &'static str,
}

/// Captured outcome of executing an [`InvocationPlan`].
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct CommandOutput {
    /// Exit status code when the process terminated normally (`None` on signal).
    pub exit_code: Option<i32>,
    /// Captured standard output bytes (empty for [`StreamPolicy::Inherit`]).
    pub stdout: Vec<u8>,
    /// Captured standard error bytes (empty for [`StreamPolicy::Inherit`]).
    pub stderr: Vec<u8>,
}

impl CommandOutput {
    /// True when the process exited with status code `0`.
    #[must_use]
    pub fn success(&self) -> bool {
        self.exit_code == Some(0)
    }

    /// Decode stdout strictly as UTF-8.
    pub fn stdout_utf8(&self, context: &'static str) -> Result<&str, CommandError> {
        std::str::from_utf8(&self.stdout).map_err(|_| CommandError::MalformedOutput {
            context,
            detail: "stdout is not valid UTF-8".to_owned(),
        })
    }

    /// Bounded, redacted stderr excerpt suitable for error diagnostics.
    #[must_use]
    pub fn redacted_stderr_excerpt(&self, plan: &InvocationPlan) -> String {
        const MAX_EXCERPT_CHARS: usize = 512;
        let raw = String::from_utf8_lossy(&self.stderr);
        let trimmed = raw.trim();
        let redacted = plan.redact_text(trimmed);
        let mut out = String::new();
        for ch in redacted.chars().take(MAX_EXCERPT_CHARS) {
            out.push(ch);
        }
        if redacted.chars().count() > MAX_EXCERPT_CHARS {
            out.push_str("...");
        }
        out
    }
}

/// Structured failure taxonomy for typed platform operations.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum CommandError {
    /// The target executable was not found on the host (`NotFound`).
    #[error("{context}: executable `{program}` not found on this host")]
    AbsentTool {
        /// Operation label.
        context: &'static str,
        /// Missing program spelling.
        program: String,
    },
    /// Execution exceeded its bounded deadline; the child process tree was terminated.
    #[error("{context}: timed out after {deadline:?}")]
    TimedOut {
        /// Operation label.
        context: &'static str,
        /// Configured deadline that expired.
        deadline: Duration,
    },
    /// Execution was cancelled (future dropped); the child process tree was terminated.
    #[error("{context}: operation cancelled")]
    Cancelled {
        /// Operation label.
        context: &'static str,
    },
    /// The command exited with a non-zero status that is not an expected absence.
    #[error("{context}: failed with exit code {exit_code:?}: {stderr_excerpt}")]
    UnexpectedExit {
        /// Operation label.
        context: &'static str,
        /// Exit code reported by the OS (`None` if killed by a signal).
        exit_code: Option<i32>,
        /// Bounded, secret-redacted stderr excerpt.
        stderr_excerpt: String,
    },
    /// Output could not be decoded into the expected typed response.
    #[error("{context}: malformed output: {detail}")]
    MalformedOutput {
        /// Operation label.
        context: &'static str,
        /// Decoding failure description.
        detail: String,
    },
    /// Caller supplied an invalid typed input before spawning any process.
    #[error("{context}: invalid input: {detail}")]
    InvalidInput {
        /// Operation label.
        context: &'static str,
        /// Validation failure description.
        detail: String,
    },
    /// Operation is not supported on the current host OS.
    #[error("{context}: unsupported on host OS {host}")]
    UnsupportedHost {
        /// Operation label.
        context: &'static str,
        /// Host OS where the call was attempted.
        host: HostOs,
    },
    /// Other OS I/O error launching or supervising the command.
    #[error("{context}: I/O error: {detail}")]
    Io {
        /// Operation label.
        context: &'static str,
        /// Error description.
        detail: String,
    },
}

/// Sealed per-tool invocation manifest trait.
///
/// Only the owning manifest inside `crates/soldr-platform` may implement this
/// trait and translate typed requests into [`InvocationPlan`] values.
pub(crate) trait PlatformManifest {
    type Request<'a>;
    fn render(&self, request: Self::Request<'_>) -> InvocationPlan;
}

/// Execute `plan` asynchronously via `runner` on Tokio's blocking pool so the
/// async executor thread is never blocked.
pub(crate) async fn execute_async<R: CommandRunner + 'static>(
    runner: Arc<R>,
    plan: InvocationPlan,
) -> Result<CommandOutput, CommandError> {
    exec::execute_async(runner, plan).await
}
