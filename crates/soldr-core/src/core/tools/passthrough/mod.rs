//! Explicit reviewed passthrough boundary (`soldr#5662`).
//!
//! Covers the legitimate non-fixed-tool subprocess categories (Cargo front door,
//! linkers/compilers, multicall shims, remote test harnesses, toolchain
//! trampolines, broker daemon, and `soldr exec`/external user commands) behind
//! a registered [`PassthroughManifest`].
//!
//! Fixed tools with dedicated typed manifests (declared with
//! `passthrough_policy = "forbidden_fixed_tool"` in
//! `crates/soldr-core/src/core/tools/registry.json`) are rejected at validation
//! time so `Passthrough` can never be used to smuggle them.

pub mod manifest;

use std::ffi::{OsStr, OsString};
use std::path::Path;
use std::process::{Command, Output};
use std::time::Duration;

use crate::core::tools::async_transport::{
    execute_command_async, AsyncCommandOutcome, AsyncCommandPolicy,
};
use crate::core::tools::ToolManifest as _;
use crate::core::{ChildEnvPolicy, SoldrError};

pub use manifest::PassthroughManifest;

/// Fixed-tool stems rejected outside the reviewed delegation cases.
///
/// Kept in strict 1:1 parity with `forbidden_fixed_tool` entries in
/// `crates/soldr-core/src/core/tools/registry.json` (guarded by
/// `tools::registry::tests` and `guards::tool_registry_guard`).
pub const FORBIDDEN_FIXED_TOOLS: &[&str] = &[
    "7z",
    "aria2c",
    "az",
    "bash",
    "btrfs",
    "cargo-dylint",
    "chmod",
    "cmd",
    "curl",
    "dash",
    "df",
    "docker",
    "du",
    "dylint-driver",
    "env",
    "file",
    "forge-artifact",
    "fsutil",
    "gdb",
    "gh",
    "git",
    "java",
    "ldd",
    "llvm-nm",
    "llvm-objcopy",
    "llvm-readelf",
    "llvm-strip",
    "llvm-symbolizer",
    "maturin",
    "mkfs.erofs",
    "objcopy",
    "open",
    "perf",
    "podman",
    "powershell",
    "prooft",
    "ps",
    "pwsh",
    "readelf",
    "reg",
    "rundll32",
    "rustup",
    "rustup-init",
    "secret-tool",
    "sh",
    "strip",
    "sudo",
    "sysctl",
    "systemctl",
    "systemd-run",
    "tailscale",
    "tailscaled",
    "tar",
    "taskkill",
    "tasklist",
    "taskset",
    "twine",
    "uv",
    "uvx",
    "vm_stat",
    "vswhere",
    "xcrun",
    "xdg-open",
    "zsh",
    "zstd",
];

/// Catalogued fetched front-door tools legitimately launched with arbitrary
/// user arguments via `soldr <tool> [args...]` (`PassthroughKind::FetchedToolFrontDoor`).
/// All other fixed tools (including shells, `git`, `docker`, `curl`, etc.)
/// remain unconditionally rejected even on `FetchedToolFrontDoor`.
pub(super) const FETCHED_FRONT_DOOR_ALLOWED_TOOLS: &[&str] = &["maturin", "cargo-dylint"];

/// Closed classification of every reviewed passthrough boundary in Soldr.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
pub enum PassthroughKind {
    CargoFrontDoor,
    LinkerOrCompiler,
    MulticallDispatch,
    RemoteTestHarness,
    ToolchainTrampoline,
    BrokerDaemon,
    UserExec,
    FetchedToolFrontDoor,
    PythonTestRunner,
    LintExtra,
    TestCapacityRunner,
    VerdictProbe,
    NextestTestBinary,
    AgentHealthProbe,
}

impl PassthroughKind {
    #[must_use]
    pub fn as_str(self) -> &'static str {
        match self {
            Self::CargoFrontDoor => "cargo-front-door",
            Self::LinkerOrCompiler => "linker-or-compiler",
            Self::MulticallDispatch => "multicall-dispatch",
            Self::RemoteTestHarness => "remote-test-harness",
            Self::ToolchainTrampoline => "toolchain-trampoline",
            Self::BrokerDaemon => "broker-daemon",
            Self::UserExec => "user-exec",
            Self::FetchedToolFrontDoor => "fetched-tool-front-door",
            Self::PythonTestRunner => "python-test-runner",
            Self::LintExtra => "lint-extra",
            Self::TestCapacityRunner => "test-capacity-runner",
            Self::VerdictProbe => "verdict-probe",
            Self::NextestTestBinary => "nextest-test-binary",
            Self::AgentHealthProbe => "agent-health-probe",
        }
    }

    /// Whether this passthrough category refuses hardcoded fixed-tool names
    /// (`git`, `sh`, `bash`, `rustup`, `docker`, `zstd`, etc.). Operator-configured
    /// categories whose program string comes verbatim from repository metadata or
    /// Cargo's test runner still enforce non-empty/NUL-free validation and
    /// immutable single-call rendering inside [`PassthroughManifest`].
    #[must_use]
    pub const fn forbids_fixed_tools(self) -> bool {
        match self {
            Self::CargoFrontDoor
            | Self::LinkerOrCompiler
            | Self::MulticallDispatch
            | Self::RemoteTestHarness
            | Self::ToolchainTrampoline
            | Self::BrokerDaemon
            | Self::UserExec
            | Self::FetchedToolFrontDoor
            | Self::NextestTestBinary
            | Self::AgentHealthProbe => true,
            Self::PythonTestRunner
            | Self::LintExtra
            | Self::TestCapacityRunner
            | Self::VerdictProbe => false,
        }
    }

    pub(crate) fn context(self) -> &'static str {
        match self {
            Self::CargoFrontDoor => "cargo front-door passthrough",
            Self::LinkerOrCompiler => "linker/compiler passthrough",
            Self::MulticallDispatch => "multicall dispatch passthrough",
            Self::RemoteTestHarness => "remote test harness passthrough",
            Self::ToolchainTrampoline => "toolchain trampoline passthrough",
            Self::BrokerDaemon => "broker daemon launch",
            Self::UserExec => "user command passthrough",
            Self::FetchedToolFrontDoor => "fetched tool front-door passthrough",
            Self::PythonTestRunner => "python test runner passthrough",
            Self::LintExtra => "lint extra tool passthrough",
            Self::TestCapacityRunner => "test capacity runner passthrough",
            Self::VerdictProbe => "verdict identity probe passthrough",
            Self::NextestTestBinary => "nextest test binary passthrough",
            Self::AgentHealthProbe => "agent health probe passthrough",
        }
    }
}

impl std::fmt::Display for PassthroughKind {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(self.as_str())
    }
}

/// Validation failure when constructing a [`DelegatedBinary`].
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum PassthroughError {
    EmptyProgram,
    NullByteInProgram,
    ForbiddenFixedTool {
        kind: PassthroughKind,
        tool: &'static str,
        program: String,
    },
}

impl std::fmt::Display for PassthroughError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::EmptyProgram => f.write_str("passthrough binary path must not be empty"),
            Self::NullByteInProgram => {
                f.write_str("passthrough binary path must not contain NUL bytes")
            }
            Self::ForbiddenFixedTool {
                kind,
                tool,
                program,
            } => write!(
                f,
                "passthrough kind `{kind}` refuses fixed tool `{tool}` (`{program}`); \
                 use its dedicated typed ToolManifest or platform shell owner instead"
            ),
        }
    }
}

impl std::error::Error for PassthroughError {}

impl From<PassthroughError> for SoldrError {
    fn from(error: PassthroughError) -> Self {
        Self::CommandFailed {
            message: error.to_string(),
        }
    }
}

/// A validated executable path permitted to cross the [`PassthroughCommand`]
/// boundary under a closed [`PassthroughKind`].
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct DelegatedBinary {
    kind: PassthroughKind,
    program: OsString,
}

impl DelegatedBinary {
    /// Validate `program` for `kind`, rejecting empty paths, embedded NULs, and
    /// all known fixed-tool names.
    pub fn new(
        kind: PassthroughKind,
        program: impl AsRef<OsStr>,
    ) -> Result<Self, PassthroughError> {
        let program = program.as_ref();
        manifest::validate_program(kind, program)?;
        Ok(Self {
            kind,
            program: program.to_os_string(),
        })
    }

    /// Alias for [`Self::new`].
    pub fn parse(
        kind: PassthroughKind,
        program: impl AsRef<OsStr>,
    ) -> Result<Self, PassthroughError> {
        Self::new(kind, program)
    }

    #[must_use]
    pub fn kind(&self) -> PassthroughKind {
        self.kind
    }

    #[must_use]
    pub fn program(&self) -> &OsStr {
        self.program.as_os_str()
    }

    #[must_use]
    pub fn as_path(&self) -> &Path {
        Path::new(&self.program)
    }
}

/// Typed representation of caller-forwarded arguments rendered inside
/// [`PassthroughManifest`].
#[derive(Clone, Copy, Debug, Default)]
pub enum ForwardedArgv<'a> {
    #[default]
    None,
    Strings(&'a [String]),
    OsStrings(&'a [OsString]),
    StrSlices(&'a [&'a str]),
    PrefixAndStrings {
        prefix: &'a [String],
        suffix: &'a [String],
    },
}

/// Request payload rendered by [`PassthroughManifest`].
#[derive(Debug)]
pub struct PassthroughRequest<'a> {
    pub env_policy: ChildEnvPolicy<'a>,
    pub forwarded: ForwardedArgv<'a>,
    pub working_dir: Option<&'a Path>,
}

/// Typed passthrough command builder backed by [`PassthroughManifest`].
#[derive(Clone, Debug)]
pub struct PassthroughCommand {
    manifest: PassthroughManifest,
}

impl PassthroughCommand {
    #[must_use]
    pub fn new(binary: DelegatedBinary) -> Self {
        Self {
            manifest: PassthroughManifest::new(binary),
        }
    }

    pub fn from_program(
        kind: PassthroughKind,
        program: impl AsRef<OsStr>,
    ) -> Result<Self, PassthroughError> {
        Ok(Self::new(DelegatedBinary::new(kind, program)?))
    }

    #[must_use]
    pub fn with_deadline(mut self, deadline: Duration) -> Self {
        self.manifest = self.manifest.with_deadline(deadline);
        self
    }

    #[must_use]
    pub fn binary(&self) -> &DelegatedBinary {
        self.manifest.binary()
    }

    #[must_use]
    pub fn render_request(&self, request: PassthroughRequest<'_>) -> Command {
        self.manifest.render(request)
    }

    #[must_use]
    pub fn render_empty(&self, env_policy: ChildEnvPolicy<'_>) -> Command {
        self.render_request(PassthroughRequest {
            env_policy,
            forwarded: ForwardedArgv::None,
            working_dir: None,
        })
    }

    #[must_use]
    pub fn render_strings(&self, env_policy: ChildEnvPolicy<'_>, forwarded: &[String]) -> Command {
        self.render_request(PassthroughRequest {
            env_policy,
            forwarded: ForwardedArgv::Strings(forwarded),
            working_dir: None,
        })
    }

    #[must_use]
    pub fn render_os_strings(
        &self,
        env_policy: ChildEnvPolicy<'_>,
        forwarded: &[OsString],
    ) -> Command {
        self.render_request(PassthroughRequest {
            env_policy,
            forwarded: ForwardedArgv::OsStrings(forwarded),
            working_dir: None,
        })
    }

    #[must_use]
    pub fn render_str_slices(&self, env_policy: ChildEnvPolicy<'_>, forwarded: &[&str]) -> Command {
        self.render_request(PassthroughRequest {
            env_policy,
            forwarded: ForwardedArgv::StrSlices(forwarded),
            working_dir: None,
        })
    }

    #[must_use]
    pub fn render_prefixed_strings(
        &self,
        env_policy: ChildEnvPolicy<'_>,
        prefix: &[String],
        suffix: &[String],
    ) -> Command {
        self.render_request(PassthroughRequest {
            env_policy,
            forwarded: ForwardedArgv::PrefixAndStrings { prefix, suffix },
            working_dir: None,
        })
    }

    pub fn render_command(
        kind: PassthroughKind,
        program: impl AsRef<OsStr>,
        request: PassthroughRequest<'_>,
    ) -> Result<Command, PassthroughError> {
        Ok(Self::from_program(kind, program)?.render_request(request))
    }

    pub async fn output(&self, request: PassthroughRequest<'_>) -> Result<Output, SoldrError> {
        let policy = AsyncCommandPolicy::new(self.manifest.deadline());
        crate::core::tools::execute_async(&self.manifest, request, &policy).await
    }

    /// Execute `args` asynchronously under [`ChildEnvPolicy::Probe`] and an
    /// explicit [`AsyncCommandPolicy`], returning the full
    /// [`AsyncCommandOutcome`] including partial stdout/stderr and process-tree
    /// cleanup metadata. The returned future is `Send` because the rendered
    /// `Command` is produced before the first `.await`.
    pub async fn execute_probe_strings(
        &self,
        args: &[String],
        policy: &AsyncCommandPolicy,
    ) -> AsyncCommandOutcome {
        let command = self.manifest.render(PassthroughRequest {
            env_policy: ChildEnvPolicy::Probe,
            forwarded: ForwardedArgv::Strings(args),
            working_dir: None,
        });
        execute_command_async(command, policy).await
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn synthetic_fake_delegated_binary_executes_async() {
        crate::core::tools::block_on_single_thread(async {
            let dir = kernal_api::fs::TemporaryDirectory::new().unwrap();
            let bin = crate::core::tool_output::write_fake_tool(
                dir.path(),
                "fake-delegated-compiler",
                "fake-compiler 1.0.0",
                "",
                0,
            );
            let passthrough =
                PassthroughCommand::from_program(PassthroughKind::LinkerOrCompiler, &bin)
                    .expect("delegated binary accepted");
            let output = passthrough
                .output(PassthroughRequest {
                    env_policy: ChildEnvPolicy::Probe,
                    forwarded: ForwardedArgv::StrSlices(&["--version"]),
                    working_dir: None,
                })
                .await
                .expect("passthrough output");
            assert!(output.status.success());
            assert_eq!(
                String::from_utf8_lossy(&output.stdout).trim(),
                "fake-compiler 1.0.0"
            );
        });
    }

    #[test]
    fn from_program_rejects_fixed_tools_and_converts_to_soldr_error() {
        let err = PassthroughCommand::from_program(PassthroughKind::UserExec, "git")
            .expect_err("git must be rejected");
        let soldr_err: SoldrError = err.into();
        assert!(matches!(soldr_err, SoldrError::CommandFailed { .. }));
        assert!(soldr_err.to_string().contains("fixed tool `git`"));
    }
}
