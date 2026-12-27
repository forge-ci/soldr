//! Explicit typed shell passthrough, safe quoting, and fixture command classification
//! (soldr#5520, #5524).
//!
//! Shell execution is explicitly modeled rather than used as an escape hatch
//! for known tools. Pure quoting helpers live here so every caller shares one
//! audited implementation.

use std::ffi::OsString;
use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;

use super::{
    execute_async, CommandError, CommandOutput, CommandRunner, EnvPolicy, InvocationPlan,
    PlatformManifest, PrivilegeClass, StreamPolicy, SystemRunner,
};
use crate::platform::wait;

/// Supported shell dialects for explicit passthrough invocations.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum ShellDialect {
    /// POSIX `/bin/sh` (`sh -c`).
    PosixSh,
    /// GNU Bash (`bash -c` or `bash -lc`).
    Bash,
    /// Windows command processor (`cmd.exe /C`).
    CmdExe,
    /// Windows PowerShell (`powershell -NoProfile -Command` or explicit binary path).
    PowerShell,
}

/// Whether the shell runs a plain command string or a login shell command string.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default)]
pub enum ShellLoginMode {
    /// Non-login shell (`-c`).
    #[default]
    Standard,
    /// Login shell (`-lc`, POSIX/Bash only).
    Login,
}

/// Validated explicit shell passthrough command.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ShellCommand {
    dialect: ShellDialect,
    login_mode: ShellLoginMode,
    program_override: Option<PathBuf>,
    script: String,
    positional_args: Vec<OsString>,
    current_dir: Option<PathBuf>,
    env_policy: EnvPolicy,
    deadline: Duration,
    stream_policy: StreamPolicy,
}

impl ShellCommand {
    /// Construct a validated shell passthrough command.
    pub fn new(
        dialect: ShellDialect,
        script: impl Into<String>,
        deadline: Duration,
    ) -> Result<Self, CommandError> {
        let script = script.into();
        if script.trim().is_empty() || script.contains('\0') {
            return Err(CommandError::InvalidInput {
                context: "shell passthrough command",
                detail: "shell script must be non-empty and contain no NUL bytes".to_owned(),
            });
        }
        Ok(Self {
            dialect,
            login_mode: ShellLoginMode::Standard,
            program_override: None,
            script,
            positional_args: Vec::new(),
            current_dir: None,
            env_policy: EnvPolicy::Inherit,
            deadline,
            stream_policy: StreamPolicy::Capture,
        })
    }

    /// Configure login-shell mode (valid only for POSIX/Bash shells).
    pub fn with_login_mode(mut self, mode: ShellLoginMode) -> Result<Self, CommandError> {
        if mode == ShellLoginMode::Login
            && matches!(
                self.dialect,
                ShellDialect::CmdExe | ShellDialect::PowerShell
            )
        {
            return Err(CommandError::InvalidInput {
                context: "shell passthrough command",
                detail: "login mode is only supported for POSIX sh and Bash".to_owned(),
            });
        }
        self.login_mode = mode;
        Ok(self)
    }

    /// Override the shell executable path (e.g., resolved `powershell.exe` path).
    #[must_use]
    pub fn with_program_override(mut self, path: PathBuf) -> Self {
        self.program_override = Some(path);
        self
    }

    /// Append typed positional arguments passed via argv rather than string
    /// interpolation (POSIX/Bash `$1`, `$2`, ...).
    #[must_use]
    pub fn with_positional_args(mut self, args: Vec<OsString>) -> Self {
        self.positional_args = args;
        self
    }

    /// Configure working directory for the shell child.
    #[must_use]
    pub fn with_current_dir(mut self, dir: PathBuf) -> Self {
        self.current_dir = Some(dir);
        self
    }

    /// Configure child environment policy.
    #[must_use]
    pub fn with_env_policy(mut self, policy: EnvPolicy) -> Self {
        self.env_policy = policy;
        self
    }

    /// Configure standard stream handling.
    #[must_use]
    pub fn with_stream_policy(mut self, policy: StreamPolicy) -> Self {
        self.stream_policy = policy;
        self
    }

    /// Configured shell dialect.
    #[must_use]
    pub const fn dialect(&self) -> ShellDialect {
        self.dialect
    }

    /// Configured script text.
    #[must_use]
    pub fn script(&self) -> &str {
        &self.script
    }
}

/// Explicit classification for synthetic test/probe fixture commands (`true`,
/// `echo`, `sleep`) so tests do not invent ad-hoc stringly wrappers (soldr#5520).
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum FixtureCommand {
    /// POSIX `true` (exits 0 immediately).
    True,
    /// POSIX `echo <message>` (prints message to stdout).
    Echo(String),
    /// POSIX `sleep <seconds>` (sleeps for bounded duration).
    SleepSeconds(u32),
}

enum ShellRequest<'a> {
    Passthrough(&'a ShellCommand),
    Fixture {
        fixture: &'a FixtureCommand,
        deadline: Duration,
    },
}

struct ShellManifest;

impl PlatformManifest for ShellManifest {
    type Request<'a> = ShellRequest<'a>;

    fn render(&self, request: Self::Request<'_>) -> InvocationPlan {
        match request {
            ShellRequest::Passthrough(cmd) => render_passthrough(cmd),
            ShellRequest::Fixture { fixture, deadline } => render_fixture(fixture, deadline),
        }
    }
}

fn render_passthrough(cmd: &ShellCommand) -> InvocationPlan {
    let program: OsString = match &cmd.program_override {
        Some(path) => path.as_os_str().to_owned(),
        None => match cmd.dialect {
            ShellDialect::PosixSh => OsString::from("sh"),
            ShellDialect::Bash => OsString::from("bash"),
            ShellDialect::CmdExe => OsString::from("cmd.exe"),
            ShellDialect::PowerShell => OsString::from("powershell"),
        },
    };

    let mut args = Vec::new();
    match cmd.dialect {
        ShellDialect::PosixSh | ShellDialect::Bash => {
            let flag = match cmd.login_mode {
                ShellLoginMode::Standard => "-c",
                ShellLoginMode::Login => "-lc",
            };
            args.push(OsString::from(flag));
            args.push(OsString::from(&cmd.script));
            if !cmd.positional_args.is_empty() {
                // `$0` placeholder so caller args land cleanly at `$1`, `$2`, ...
                args.push(OsString::from("_"));
                args.extend(cmd.positional_args.iter().cloned());
            }
        }
        ShellDialect::CmdExe => {
            args.push(OsString::from("/C"));
            args.push(OsString::from(&cmd.script));
        }
        ShellDialect::PowerShell => {
            args.push(OsString::from("-NoProfile"));
            args.push(OsString::from("-Command"));
            args.push(OsString::from(&cmd.script));
        }
    }

    InvocationPlan::new(
        program,
        args,
        cmd.deadline,
        cmd.stream_policy,
        PrivilegeClass::LocalMutation,
        "explicit shell passthrough",
    )
    .with_current_dir(cmd.current_dir.clone())
    .with_env_policy(cmd.env_policy.clone())
}

fn render_fixture(fixture: &FixtureCommand, deadline: Duration) -> InvocationPlan {
    match fixture {
        FixtureCommand::True => InvocationPlan::new(
            "true",
            Vec::new(),
            deadline,
            StreamPolicy::Capture,
            PrivilegeClass::ReadOnlyProbe,
            "fixture true",
        ),
        FixtureCommand::Echo(message) => InvocationPlan::new(
            "echo",
            vec![OsString::from(message)],
            deadline,
            StreamPolicy::Capture,
            PrivilegeClass::ReadOnlyProbe,
            "fixture echo",
        ),
        FixtureCommand::SleepSeconds(seconds) => InvocationPlan::new(
            "sleep",
            vec![OsString::from(seconds.to_string())],
            deadline,
            StreamPolicy::Capture,
            PrivilegeClass::ReadOnlyProbe,
            "fixture sleep",
        ),
    }
}

/// Async client for explicit shell passthrough and classified fixture commands.
#[derive(Debug, Clone)]
pub struct ShellClient<R: CommandRunner = SystemRunner> {
    runner: Arc<R>,
}

impl Default for ShellClient<SystemRunner> {
    fn default() -> Self {
        Self::new()
    }
}

impl ShellClient<SystemRunner> {
    /// Construct a client backed by the real OS [`SystemRunner`].
    #[must_use]
    pub fn new() -> Self {
        Self::with_runner(Arc::new(SystemRunner::new()))
    }
}

impl<R: CommandRunner + 'static> ShellClient<R> {
    /// Construct a client backed by an injected [`CommandRunner`].
    #[must_use]
    pub fn with_runner(runner: Arc<R>) -> Self {
        Self { runner }
    }

    /// Render the pure invocation plan for an explicit shell passthrough command.
    #[must_use]
    pub fn plan_passthrough(&self, command: &ShellCommand) -> InvocationPlan {
        ShellManifest.render(ShellRequest::Passthrough(command))
    }

    /// Render the pure invocation plan for a classified fixture command.
    #[must_use]
    pub fn plan_fixture(&self, fixture: &FixtureCommand, deadline: Duration) -> InvocationPlan {
        ShellManifest.render(ShellRequest::Fixture { fixture, deadline })
    }

    /// Execute an explicit shell passthrough command asynchronously.
    pub async fn run_passthrough(
        &self,
        command: &ShellCommand,
    ) -> Result<CommandOutput, CommandError> {
        let plan = self.plan_passthrough(command);
        execute_async(Arc::clone(&self.runner), plan).await
    }

    /// Execute a classified fixture command asynchronously with an explicit deadline.
    pub async fn run_fixture(
        &self,
        fixture: &FixtureCommand,
        deadline: Duration,
    ) -> Result<CommandOutput, CommandError> {
        let plan = self.plan_fixture(fixture, deadline);
        execute_async(Arc::clone(&self.runner), plan).await
    }

    /// Default probe timeout budget for short shell commands.
    #[must_use]
    pub const fn default_probe_deadline() -> Duration {
        wait::PROBE
    }
}

/// Minimal POSIX single-quote escaping for shell argument interpolation.
///
/// Safe ASCII tokens (`[A-Za-z0-9_./=-]+`) pass unquoted; everything else
/// (including empty strings, spaces, quotes, `$`, backticks, and newlines) is
/// wrapped in single quotes with embedded `'` escaped as `'\''`.
#[must_use]
pub fn posix_shell_quote(arg: &str) -> String {
    if !arg.is_empty()
        && arg
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'_' | b'-' | b'.' | b'/' | b'='))
    {
        return arg.to_owned();
    }
    format!("'{}'", arg.replace('\'', "'\\''"))
}

/// PowerShell single-quoted string literal (doubles embedded `'`).
#[must_use]
pub fn powershell_single_quote(value: &str) -> String {
    let escaped = value.replace('\'', "''");
    format!("'{escaped}'")
}

/// PowerShell array literal for `Start-Process -ArgumentList`.
///
/// PowerShell rejects an empty `-ArgumentList`, so an empty slice renders as
/// `@(' ')` to preserve `argc == 1`.
#[must_use]
pub fn powershell_arg_array_literal(args: &[String]) -> String {
    if args.is_empty() {
        return "@(' ')".to_owned();
    }
    let parts: Vec<String> = args
        .iter()
        .map(|arg| powershell_single_quote(arg))
        .collect();
    format!("@({})", parts.join(","))
}
