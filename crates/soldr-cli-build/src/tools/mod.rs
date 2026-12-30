//! Sealed typed external tool manifests for build, Python, uv, Soldr, prooft,
//! and release/packaging operations (soldr#5518, soldr#5524, soldr#5661).
//!
//! Callers pass validated constructor options and closed enum requests; only
//! each tool's private `manifest.rs` renders executable names, fixed flags,
//! configuration syntax, environment policies, and timeouts.

use std::ffi::OsString;
use std::fmt;
use std::path::PathBuf;
use std::process::{Command, ExitStatus, Output};
use std::time::Duration;

use soldr_core::core::tools::async_transport::{
    execute_command_async, execute_status_async as transport_execute_status_async,
    AsyncCommandOutcome, AsyncCommandPolicy, TerminationReason,
};
use thiserror::Error;

pub mod prooft;
pub mod python;
pub mod release;
pub mod soldr;
pub mod uv;

/// Sealed per-tool invocation manifest.
///
/// Only the tool's own `manifest.rs` implements this trait and spells
/// executable names, subcommands, and fixed flags.
pub(crate) trait ToolManifest {
    type Request<'a>;
    fn render(&self, request: Self::Request<'_>) -> Command;
    fn deadline(&self) -> Duration;
    fn context(&self) -> &'static str;
}

/// Bounded asynchronous execution capturing both stdout and stderr under one
/// unified deadline covering pipe drains and process exit.
pub(crate) async fn execute_async<M: ToolManifest>(
    manifest: &M,
    request: M::Request<'_>,
) -> Result<Output, ToolError> {
    let cmd = manifest.render(request);
    let program = PathBuf::from(cmd.get_program());
    let deadline = manifest.deadline();
    let context = manifest.context();
    let policy = AsyncCommandPolicy::new(deadline);
    let outcome = execute_command_async(cmd, &policy).await;
    map_async_outcome(outcome, context, program, deadline)
}

/// Bounded asynchronous execution inheriting stdio and returning only exit status.
pub(crate) async fn execute_status_async<M: ToolManifest>(
    manifest: &M,
    request: M::Request<'_>,
) -> Result<ExitStatus, ToolError> {
    let cmd = manifest.render(request);
    let program = PathBuf::from(cmd.get_program());
    let deadline = manifest.deadline();
    let context = manifest.context();
    let policy = AsyncCommandPolicy::new(deadline);
    let outcome = transport_execute_status_async(cmd, &policy).await;
    map_async_outcome(outcome, context, program, deadline).map(|output| output.status)
}

fn map_async_outcome(
    outcome: AsyncCommandOutcome,
    context: &'static str,
    program: PathBuf,
    deadline: Duration,
) -> Result<Output, ToolError> {
    match outcome.reason {
        TerminationReason::Completed(status) => Ok(Output {
            status,
            stdout: outcome.stdout,
            stderr: outcome.stderr,
        }),
        TerminationReason::TimedOut => Err(ToolError::Timeout { context, deadline }),
        TerminationReason::Cancelled => Err(ToolError::Cancelled { context }),
        TerminationReason::SpawnFailed(std::io::ErrorKind::NotFound) => {
            Err(ToolError::NotFound { context, program })
        }
        TerminationReason::SpawnFailed(kind) => Err(ToolError::Io {
            context,
            source: std::io::Error::new(kind, format!("failed to spawn {}", program.display())),
        }),
        TerminationReason::OutputLimitExceeded { stream } => Err(ToolError::Io {
            context,
            source: std::io::Error::other(format!("async command {stream} exceeded output limit")),
        }),
        TerminationReason::IoFailed(kind) => Err(ToolError::Io {
            context,
            source: std::io::Error::new(kind, "async command pipe I/O failed"),
        }),
    }
}

/// Structured error surface for all build/release/lint tool adapters.
///
/// Distinguishes missing executables, timeouts, unexpected non-zero exits
/// (preserving stdout-only diagnostics when stderr is empty), malformed tool
/// outputs, and invalid caller inputs without stringly `SoldrError::Other`.
#[derive(Debug, Error)]
pub enum ToolError {
    #[error("{context}: executable not found: {}", program.display())]
    NotFound {
        context: &'static str,
        program: PathBuf,
    },
    #[error("{context}: timed out after {}s", deadline.as_secs())]
    Timeout {
        context: &'static str,
        deadline: Duration,
    },
    #[error("{context}: cancelled")]
    Cancelled { context: &'static str },
    #[error(
        "{context}: exited with {status}: {}",
        Self::format_exit_detail(stdout, stderr)
    )]
    UnexpectedExit {
        context: &'static str,
        status: ExitStatus,
        stdout: String,
        stderr: String,
    },
    #[error("{context}: malformed output: {detail}")]
    MalformedOutput {
        context: &'static str,
        detail: String,
    },
    #[error("invalid {field}: {detail}")]
    InvalidInput { field: &'static str, detail: String },
    #[error("{context}: I/O error: {source}")]
    Io {
        context: &'static str,
        #[source]
        source: std::io::Error,
    },
}

impl ToolError {
    /// Return the primary diagnostic text from a failed exit, preserving
    /// stdout-only errors when stderr is empty (e.g. prooft/uv failures).
    pub fn diagnostic_detail(&self) -> String {
        match self {
            Self::UnexpectedExit { stdout, stderr, .. } => Self::format_exit_detail(stdout, stderr),
            Self::NotFound { .. }
            | Self::Timeout { .. }
            | Self::Cancelled { .. }
            | Self::MalformedOutput { .. }
            | Self::InvalidInput { .. }
            | Self::Io { .. } => self.to_string(),
        }
    }

    fn format_exit_detail(stdout: &str, stderr: &str) -> String {
        let stderr_trimmed = stderr.trim();
        let stdout_trimmed = stdout.trim();
        match (stdout_trimmed.is_empty(), stderr_trimmed.is_empty()) {
            (true, true) => "no output on stdout or stderr".to_owned(),
            (true, false) => stderr_trimmed.to_owned(),
            (false, true) => stdout_trimmed.to_owned(),
            (false, false) => format!("stderr:\n{stderr_trimmed}\nstdout:\n{stdout_trimmed}"),
        }
    }
}

/// Bounded timeout class for tool invocations.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum TimeoutProfile {
    #[default]
    Probe,
    WholeCommand,
    LongChild,
}

impl TimeoutProfile {
    pub(crate) fn duration(self) -> Duration {
        match self {
            Self::Probe => crate::platform::wait::PROBE,
            Self::WholeCommand => crate::platform::wait::WHOLE_COMMAND,
            Self::LongChild => crate::platform::wait::LONG_CHILD,
        }
    }
}

/// Network access policy for package/tool resolvers (`uv`, `uvx`, `prooft`,
/// wheel/sdist builds).
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum OfflinePolicy {
    #[default]
    Online,
    Offline,
}

/// Supported Python minor versions for pinned `uv run --python` lanes.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum PythonVersion {
    Py310,
    Py311,
    Py312,
    Py313,
}

impl PythonVersion {
    pub(crate) const fn as_str(self) -> &'static str {
        match self {
            Self::Py310 => "3.10",
            Self::Py311 => "3.11",
            Self::Py312 => "3.12",
            Self::Py313 => "3.13",
        }
    }
}

/// Validated exact package pin (`name==semver`).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ExactPin {
    name: String,
    version: semver::Version,
}

impl ExactPin {
    pub fn new(name: impl Into<String>, version: semver::Version) -> Result<Self, ToolError> {
        let name = name.into();
        if name.is_empty()
            || name.starts_with('-')
            || !name
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_' | b'.'))
        {
            return Err(ToolError::InvalidInput {
                field: "package pin name",
                detail: format!("invalid package name {name:?}"),
            });
        }
        Ok(Self { name, version })
    }

    pub fn parse_version(name: impl Into<String>, version: &str) -> Result<Self, ToolError> {
        let parsed = version
            .parse::<semver::Version>()
            .map_err(|err| ToolError::InvalidInput {
                field: "package pin version",
                detail: format!("expected exact SemVer for pin, got {version:?}: {err}"),
            })?;
        Self::new(name, parsed)
    }

    pub fn name(&self) -> &str {
        &self.name
    }

    pub fn version(&self) -> &semver::Version {
        &self.version
    }

    pub(crate) fn requirement_spec(&self) -> String {
        format!("{}=={}", self.name, self.version)
    }
}

/// Validated HTTPS wheel URL for pinned GitHub Release tool installs (e.g. pyrighter).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct WheelUrl {
    url: String,
}

impl WheelUrl {
    pub fn parse(raw: &str) -> Result<Self, ToolError> {
        if !raw.starts_with("https://")
            || !raw.ends_with(".whl")
            || raw.bytes().any(|b| b.is_ascii_whitespace() || b == 0)
        {
            return Err(ToolError::InvalidInput {
                field: "wheel URL",
                detail: format!("expected an https://...whl URL, got {raw:?}"),
            });
        }
        Ok(Self {
            url: raw.to_owned(),
        })
    }

    pub fn for_pyrighter_release(version: &semver::Version) -> Self {
        Self {
            url: format!(
                "https://github.com/forge-ci/pyrighter/releases/download/v{version}/pyrighter-{version}-py3-none-any.whl"
            ),
        }
    }

    pub fn as_str(&self) -> &str {
        &self.url
    }
}

/// Source specification for a pinned Python tool (`name==semver` or an HTTPS wheel URL).
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum ToolSource {
    Exact(ExactPin),
    Wheel(WheelUrl),
}

impl ToolSource {
    pub(crate) fn requirement_spec(&self) -> String {
        match self {
            Self::Exact(pin) => pin.requirement_spec(),
            Self::Wheel(wheel) => wheel.as_str().to_owned(),
        }
    }
}

/// Validated GitHub repository pin (`owner/repo@ref`).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct GitHubPin {
    repo: String,
    reference: String,
}

impl GitHubPin {
    pub fn parse(raw: &str) -> Result<Self, ToolError> {
        let Some((repo, reference)) = raw.split_once('@') else {
            return Err(ToolError::InvalidInput {
                field: "GitHub pin",
                detail: format!("expected `<owner>/<repo>@<ref>`, got {raw:?}"),
            });
        };
        let Some((owner, name)) = repo.split_once('/') else {
            return Err(ToolError::InvalidInput {
                field: "GitHub pin",
                detail: format!("missing `/` in repository `{repo}`"),
            });
        };
        if owner.is_empty()
            || name.is_empty()
            || name.contains('/')
            || reference.is_empty()
            || raw.bytes().any(|b| b.is_ascii_whitespace() || b == 0)
        {
            return Err(ToolError::InvalidInput {
                field: "GitHub pin",
                detail: format!("malformed pin `{raw}`"),
            });
        }
        Ok(Self {
            repo: repo.to_owned(),
            reference: reference.to_owned(),
        })
    }

    pub fn repo(&self) -> &str {
        &self.repo
    }

    pub fn reference(&self) -> &str {
        &self.reference
    }

    pub(crate) fn git_https_url(&self) -> String {
        format!("git+https://github.com/{}@{}", self.repo, self.reference)
    }
}

/// Credential newtype whose `Debug` and `Display` always redact its value so
/// publish/signing tokens can never leak into logs, plans, or error strings.
#[derive(Clone, PartialEq, Eq)]
pub struct SecretToken(String);

impl SecretToken {
    pub fn new(raw: impl Into<String>) -> Result<Self, ToolError> {
        let value = raw.into();
        if value.trim().is_empty() || value.contains('\0') {
            return Err(ToolError::InvalidInput {
                field: "secret token",
                detail: "token must be non-empty and free of NUL bytes".to_owned(),
            });
        }
        Ok(Self(value))
    }

    pub(crate) fn expose_for_transport(&self) -> &str {
        &self.0
    }
}

impl fmt::Debug for SecretToken {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("SecretToken(<redacted>)")
    }
}

impl fmt::Display for SecretToken {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str("<redacted>")
    }
}

/// Pure, OS-native argv rendered by a tool's `ToolManifest`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct RenderedArgv {
    pub program: OsString,
    pub args: Vec<OsString>,
}

impl RenderedArgv {
    pub(crate) fn from_command(cmd: &Command) -> Self {
        Self {
            program: cmd.get_program().to_os_string(),
            args: cmd.get_args().map(ToOwned::to_owned).collect(),
        }
    }

    /// Convert to UTF-8 `[program, arg1, ...]` for JSON/plan serializers.
    pub fn to_utf8_argv(&self) -> Result<Vec<String>, ToolError> {
        let mut out = Vec::with_capacity(1 + self.args.len());
        out.push(os_to_utf8(&self.program, "program")?);
        for arg in &self.args {
            out.push(os_to_utf8(arg, "argument")?);
        }
        Ok(out)
    }

    /// Convert only the arguments (excluding program) to UTF-8 strings.
    pub fn to_utf8_args(&self) -> Result<Vec<String>, ToolError> {
        self.args
            .iter()
            .map(|arg| os_to_utf8(arg, "argument"))
            .collect()
    }
}

fn os_to_utf8(value: &std::ffi::OsStr, field: &'static str) -> Result<String, ToolError> {
    value
        .to_str()
        .map(str::to_owned)
        .ok_or_else(|| ToolError::InvalidInput {
            field,
            detail: format!("non-UTF-8 OS string: {}", value.to_string_lossy()),
        })
}

/// Machine-readable registration record for each owned external tool family.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct ToolRegistration {
    pub id: &'static str,
    pub aliases: &'static [&'static str],
    pub owner_module: &'static str,
    pub operations: &'static [&'static str],
}

/// Canonical registry of all build/lint/packaging tool adapters owned by
/// `soldr-cli-build::tools` (soldr#5518, soldr#5524).
pub const BUILD_TOOL_REGISTRY: &[ToolRegistration] = &[
    ToolRegistration {
        id: "soldr",
        aliases: &["soldr", "soldr.exe"],
        owner_module: "crates/soldr-cli-build/src/tools/soldr/manifest.rs",
        operations: &[
            "version_probe",
            "global_delegate",
            "cargo_step",
            "cargo_fmt_check",
            "cargo_metadata_no_deps",
            "prepare_target",
            "gc_auto_sweep",
            "ci_test_stage",
        ],
    },
    ToolRegistration {
        id: "python",
        aliases: &["python", "python3", "python.exe", "python3.exe"],
        owner_module: "crates/soldr-cli-build/src/tools/python/manifest.rs",
        operations: &["version", "stage_bundle_bins", "run_script", "run_module"],
    },
    ToolRegistration {
        id: "uv",
        aliases: &["uv", "uvx", "uv.exe", "uvx.exe"],
        owner_module: "crates/soldr-cli-build/src/tools/uv/manifest.rs",
        operations: &[
            "version",
            "pinned_tool_run",
            "run_python_script",
            "run_pinned_with_python",
            "uvx_ci_lint_local_gate",
            "uvx_ci_lint_py_lint",
            "run_pytest",
        ],
    },
    ToolRegistration {
        id: "prooft",
        aliases: &["prooft", "prooft.exe"],
        owner_module: "crates/soldr-cli-build/src/tools/prooft/manifest.rs",
        operations: &["version", "verify", "inspect", "emit"],
    },
    ToolRegistration {
        id: "release",
        aliases: &[
            "vswhere",
            "vswhere.exe",
            "llvm-objcopy",
            "llvm-objcopy.exe",
            "maturin",
            "maturin.exe",
        ],
        owner_module: "crates/soldr-cli-build/src/tools/release/manifest.rs",
        operations: &[
            "vswhere_latest_vc_tools",
            "objcopy_dump_dwarf_section",
            "objcopy_add_dwarf_section",
            "build_sdist",
            "build_wheel",
            "publish_artifacts",
        ],
    },
];

/// Return every central Tool Registry entry whose owner or co-owner lives under
/// `crates/soldr-cli-build/src/tools/` (single source of truth, `soldr#5716`).
#[must_use]
pub fn central_build_tool_entries() -> Vec<&'static soldr_core::core::tools::registry::ToolEntry> {
    soldr_core::core::tools::registry::tools_for_owner_prefix(
        soldr_core::core::tools::registry::registry(),
        "crates/soldr-cli-build/src/tools/",
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::BTreeSet;

    #[test]
    fn registry_ids_and_aliases_are_unique_and_match_central_registry() {
        let mut ids = BTreeSet::new();
        let mut aliases = BTreeSet::new();
        let central = soldr_core::core::tools::registry::registry();
        for entry in BUILD_TOOL_REGISTRY {
            assert!(ids.insert(entry.id), "duplicate tool id {}", entry.id);
            assert!(
                !entry.operations.is_empty(),
                "tool {} must register operations",
                entry.id
            );
            for alias in entry.aliases {
                assert!(
                    aliases.insert(*alias),
                    "duplicate tool alias {alias} on {}",
                    entry.id
                );
                let central_entry =
                    soldr_core::core::tools::registry::find_tool_by_executable(central, alias)
                        .unwrap_or_else(|| {
                            panic!(
                        "BUILD_TOOL_REGISTRY alias `{alias}` on `{}` missing from central registry",
                        entry.id
                    )
                        });
                assert!(
                    central_entry.all_owners().any(|owner| owner == entry.owner_module),
                    "BUILD_TOOL_REGISTRY alias `{alias}` owner `{}` does not match central registry owners for `{}`",
                    entry.owner_module,
                    central_entry.id
                );
            }
            for op in entry.operations {
                assert!(
                    central_build_tool_entries()
                        .iter()
                        .filter(|ce| ce.all_owners().any(|o| o == entry.owner_module))
                        .any(|ce| ce.operations.iter().any(|registered| registered == op)),
                    "BUILD_TOOL_REGISTRY operation `{op}` on `{}` missing from central registry",
                    entry.id
                );
            }
        }
    }

    #[test]
    fn exact_pin_rejects_unpinned_and_flag_shaped_names() {
        assert!(ExactPin::parse_version("ruff", "0.12.12").is_ok());
        assert!(ExactPin::parse_version("--evil", "0.12.12").is_err());
        assert!(ExactPin::parse_version("ruff", "latest").is_err());
        assert!(ExactPin::parse_version("bad name", "1.0.0").is_err());
    }

    #[test]
    fn github_pin_validates_owner_repo_and_ref() {
        let pin = GitHubPin::parse("forge-ci/ci.yml@abc123").expect("valid pin");
        assert_eq!(pin.repo(), "forge-ci/ci.yml");
        assert_eq!(pin.reference(), "abc123");
        assert_eq!(
            pin.git_https_url(),
            "git+https://github.com/forge-ci/ci.yml@abc123"
        );
        assert!(GitHubPin::parse("nope").is_err());
        assert!(GitHubPin::parse("owner-only@abc").is_err());
        assert!(GitHubPin::parse("o/r@").is_err());
        assert!(GitHubPin::parse("o/r/extra@abc").is_err());
        assert!(GitHubPin::parse("o/r@a b").is_err());
    }

    #[test]
    fn secret_token_never_leaks_in_debug_or_display() {
        let secret = SecretToken::new("pypi-AgEIcHlwaS5vcmc-super-secret").expect("token");
        assert_eq!(format!("{secret}"), "<redacted>");
        assert_eq!(format!("{secret:?}"), "SecretToken(<redacted>)");
        assert!(!format!("{secret:?}").contains("super-secret"));
        assert!(SecretToken::new("   ").is_err());
        assert!(SecretToken::new("a\0b").is_err());
    }

    #[test]
    fn unexpected_exit_preserves_stdout_only_error() {
        let status = std::process::ExitStatus::default();
        let err = ToolError::UnexpectedExit {
            context: "prooft verify",
            status,
            stdout: "{\"error\":\"signature mismatch\"}\n".to_owned(),
            stderr: String::new(),
        };
        assert_eq!(
            err.diagnostic_detail(),
            "{\"error\":\"signature mismatch\"}"
        );
        assert!(err.to_string().contains("signature mismatch"));
    }
}
