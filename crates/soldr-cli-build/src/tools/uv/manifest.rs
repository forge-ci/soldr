//! Sole invocation renderer for `uv` and `uvx` tool invocations (soldr#5518).

use std::path::{Path, PathBuf};
use std::process::Command;
use std::time::Duration;

use soldr_core::core::{ChildEnvPolicy, EnvKey, ManagedCommand};

use crate::tools::python::PythonModule;
use crate::tools::{
    ExactPin, GitHubPin, OfflinePolicy, PythonVersion, TimeoutProfile, ToolError, ToolManifest,
    ToolSource, WheelUrl,
};

/// Validated filesystem path guaranteed not to start with `-` or contain NUL
/// bytes. Used for CLIs such as `basedpyright` that do not support `--` option
/// termination.
#[derive(Clone, Debug, PartialEq, Eq, Hash)]
pub struct NonFlagPath(PathBuf);

impl NonFlagPath {
    pub fn parse(path: impl Into<PathBuf>) -> Result<Self, ToolError> {
        let path = path.into();
        let bytes = path.as_os_str().as_encoded_bytes();
        if bytes.is_empty() {
            return Err(ToolError::InvalidInput {
                field: "basedpyright path",
                detail: "path must not be empty".to_owned(),
            });
        }
        if bytes.starts_with(b"-") || bytes.contains(&0) {
            return Err(ToolError::InvalidInput {
                field: "basedpyright path",
                detail: "path must not start with `-` or contain NUL bytes".to_owned(),
            });
        }
        Ok(Self(path))
    }

    #[must_use]
    pub fn as_path(&self) -> &Path {
        &self.0
    }
}

/// Package dependency passed via `--with` to `uv run`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum PackageReq<'a> {
    Pinned(&'a ExactPin),
    WheelUrl(&'a WheelUrl),
    MinVersion { name: &'a str, min: &'a str },
    Bare(&'a str),
}

impl PackageReq<'_> {
    fn render_spec(self) -> String {
        match self {
            Self::Pinned(pin) => pin.requirement_spec(),
            Self::WheelUrl(wheel) => wheel.as_str().to_owned(),
            Self::MinVersion { name, min } => format!("{name}>={min}"),
            Self::Bare(name) => name.to_owned(),
        }
    }
}

/// How `ruff check` selects import-sorting rules (`I`).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum RuffSelectMode {
    DefaultOnly,
    ExtendSelectImports,
    SelectOnlyImports,
}

/// How `pyrighter` handles baseline files (`--baselinemode`).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum BaselineMode {
    Discard,
    Lock,
}

impl BaselineMode {
    const fn as_str(self) -> &'static str {
        match self {
            Self::Discard => "discard",
            Self::Lock => "lock",
        }
    }
}

/// Closed set of pinned Python linter/formatter operations invoked through `uv`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum PinnedToolOp<'a> {
    RuffIsortFix {
        force_exclude: bool,
        paths: &'a [PathBuf],
    },
    RuffFormat {
        check: bool,
        line_length: Option<u16>,
        force_exclude: bool,
        paths: &'a [PathBuf],
    },
    RuffCheck {
        select_mode: RuffSelectMode,
        force_exclude: bool,
        paths: &'a [PathBuf],
    },
    Basedpyright {
        threads: usize,
        project: Option<&'a Path>,
        baseline_discard: bool,
        paths: &'a [NonFlagPath],
    },
    Pyrighter {
        threads: usize,
        project: Option<&'a Path>,
        baseline_mode: BaselineMode,
        paths: &'a [PathBuf],
    },
}

impl PinnedToolOp<'_> {
    fn tool_name(self) -> &'static str {
        match self {
            Self::RuffIsortFix { .. } | Self::RuffFormat { .. } | Self::RuffCheck { .. } => "ruff",
            Self::Basedpyright { .. } => "basedpyright",
            Self::Pyrighter { .. } => "pyrighter",
        }
    }

    fn append_args(self, cmd: &mut ManagedCommand) {
        cmd.arg(self.tool_name());
        match self {
            Self::RuffIsortFix {
                force_exclude,
                paths,
            } => {
                cmd.args(["check", "--select", "I", "--fix", "--no-unsafe-fixes"]);
                if force_exclude {
                    cmd.arg("--force-exclude");
                }
                if !paths.is_empty() {
                    cmd.arg("--");
                    for path in paths {
                        cmd.arg(path);
                    }
                }
            }
            Self::RuffFormat {
                check,
                line_length,
                force_exclude,
                paths,
            } => {
                cmd.arg("format");
                if force_exclude {
                    cmd.arg("--force-exclude");
                }
                if check {
                    cmd.arg("--check");
                }
                if let Some(length) = line_length {
                    cmd.arg("--line-length").arg(length.to_string());
                }
                if !paths.is_empty() {
                    cmd.arg("--");
                    for path in paths {
                        cmd.arg(path);
                    }
                }
            }
            Self::RuffCheck {
                select_mode,
                force_exclude,
                paths,
            } => {
                cmd.args(["check", "--no-fix"]);
                if force_exclude {
                    cmd.arg("--force-exclude");
                }
                match select_mode {
                    RuffSelectMode::DefaultOnly => {}
                    RuffSelectMode::ExtendSelectImports => {
                        cmd.args(["--extend-select", "I"]);
                    }
                    RuffSelectMode::SelectOnlyImports => {
                        cmd.args(["--select", "I"]);
                    }
                }
                if !paths.is_empty() {
                    cmd.arg("--");
                    for path in paths {
                        cmd.arg(path);
                    }
                }
            }
            Self::Basedpyright {
                threads,
                project,
                baseline_discard,
                paths,
            } => {
                cmd.arg("--threads").arg(threads.max(1).to_string());
                if let Some(project_path) = project {
                    cmd.arg("--project").arg(project_path);
                }
                if baseline_discard {
                    cmd.args(["--baselinemode", "discard"]);
                }
                for path in paths {
                    cmd.arg(path.as_path());
                }
            }
            Self::Pyrighter {
                threads,
                project,
                baseline_mode,
                paths,
            } => {
                cmd.arg("--threads").arg(threads.max(1).to_string());
                if let Some(project_path) = project {
                    cmd.arg("--project").arg(project_path);
                }
                cmd.args(["--baselinemode", baseline_mode.as_str()]);
                for path in paths {
                    cmd.arg(path);
                }
            }
        }
    }
}

/// Immutable options for a [`super::UvTool`] instance.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct UvOptions {
    pub uv_binary: PathBuf,
    pub uvx_binary: PathBuf,
    pub cwd: Option<PathBuf>,
    pub offline: OfflinePolicy,
    pub cache_dir: Option<PathBuf>,
    pub timeout: TimeoutProfile,
}

impl Default for UvOptions {
    fn default() -> Self {
        Self {
            uv_binary: PathBuf::from("uv"),
            uvx_binary: PathBuf::from("uvx"),
            cwd: None,
            offline: OfflinePolicy::Online,
            cache_dir: None,
            timeout: TimeoutProfile::WholeCommand,
        }
    }
}

impl UvOptions {
    pub fn new(uv_binary: impl Into<PathBuf>) -> Self {
        Self {
            uv_binary: uv_binary.into(),
            ..Self::default()
        }
    }

    pub fn with_uvx_binary(mut self, uvx_binary: impl Into<PathBuf>) -> Self {
        self.uvx_binary = uvx_binary.into();
        self
    }

    pub fn with_cwd(mut self, cwd: impl Into<PathBuf>) -> Self {
        self.cwd = Some(cwd.into());
        self
    }

    pub fn with_offline(mut self, offline: OfflinePolicy) -> Self {
        self.offline = offline;
        self
    }

    pub fn with_cache_dir(mut self, cache_dir: impl Into<PathBuf>) -> Self {
        self.cache_dir = Some(cache_dir.into());
        self
    }

    pub fn with_timeout(mut self, timeout: TimeoutProfile) -> Self {
        self.timeout = timeout;
        self
    }
}

/// Choose a full project audit or scan standalone workflows without ci.toml.
#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum PrecheckScope {
    Project,
    Workflows,
}

/// Closed set of `uv` / `uvx` operations.
#[derive(Clone, Copy, Debug)]
pub enum UvRequest<'a> {
    /// `uv --version`
    Version,
    /// `uv [--offline] [--no-config] tool run [--isolated] --from <pin> [--with <dep>...] <op...>`
    PinnedToolRun {
        pin: &'a ExactPin,
        with_deps: &'a [String],
        isolated: bool,
        no_config: bool,
        op: PinnedToolOp<'a>,
    },
    /// `uv [--offline] [--no-config] tool run [--isolated] --from <source> [--with <dep>...] <op...>`
    PinnedToolSourceRun {
        source: &'a ToolSource,
        with_deps: &'a [String],
        isolated: bool,
        no_config: bool,
        op: PinnedToolOp<'a>,
    },
    /// `uv run [--offline] --no-project --python <ver> [--with ...] python <script> <args...>`
    RunPythonScript {
        python: PythonVersion,
        with_packages: &'a [PackageReq<'a>],
        script: &'a Path,
        script_args: &'a [String],
    },
    /// `uv run [--offline] --no-project --python <ver> [--with ...] <op...>`
    RunPinnedWithPython {
        python: PythonVersion,
        with_packages: &'a [PackageReq<'a>],
        op: PinnedToolOp<'a>,
    },
    /// `uvx [--offline] --with pyyaml --from git+https://github.com/<pin> ci-lint local-gate [run] <args...>`
    UvxCiLintLocalGate {
        pin: &'a GitHubPin,
        forwarded_args: &'a [String],
    },
    /// `uvx [--offline] --from git+https://github.com/<pin> --with pyyaml ci-lint local-gate lint --repo <repo>`
    UvxCiLintLocalGateLint { pin: &'a GitHubPin, repo: &'a Path },
    /// GEN-039, optionally ratcheted against a caller-selected base.
    UvxCiLintEntrypoint {
        pin: &'a GitHubPin,
        base: Option<&'a str>,
    },
    /// `uvx [--offline] --from git+https://github.com/<pin> --with pyyaml ci-lint precheck --local --repo <repo>`
    UvxCiLintPrecheck {
        pin: &'a GitHubPin,
        repo: &'a Path,
        scope: PrecheckScope,
    },
    /// `uvx [--offline] --from git+https://github.com/<pin_or_default> --with pyyaml ci-lint py lint --root <root> [--baseline <file>] [--exclude ...]`
    UvxCiLintPyLint {
        pin: Option<&'a GitHubPin>,
        root: &'a Path,
        baseline: Option<&'a Path>,
        excludes: &'a [&'a str],
    },
    /// `uv run [--offline] [--no-project] [--python <ver>] <runner> <args...>`
    RunPythonSuite {
        runner: PythonModule,
        python: Option<PythonVersion>,
        no_project: bool,
        forwarded_args: &'a [String],
    },
}

pub(super) struct Manifest {
    options: UvOptions,
}

impl Manifest {
    pub(super) fn new(options: UvOptions) -> Self {
        Self { options }
    }

    fn append_offline(&self, managed: &mut ManagedCommand) {
        if self.options.offline == OfflinePolicy::Offline {
            managed.arg("--offline");
        }
    }

    fn begin_uv_run_python(
        &self,
        managed: &mut ManagedCommand,
        python: PythonVersion,
        with_packages: &[PackageReq<'_>],
    ) {
        managed.arg("run");
        self.append_offline(managed);
        managed.args(["--no-project", "--python", python.as_str()]);
        for pkg in with_packages {
            managed.arg("--with").arg(pkg.render_spec());
        }
    }

    fn append_uvx_local_gate(
        &self,
        managed: &mut ManagedCommand,
        pin: &GitHubPin,
        forwarded_args: &[String],
    ) {
        self.append_offline(managed);
        managed
            .args(["--with", "pyyaml", "--from"])
            .arg(pin.git_https_url())
            .args(["ci-lint", "local-gate"]);
        let normalized = match forwarded_args.split_first() {
            Some((prefix, rest)) if prefix == "local-gate" => rest,
            _ => forwarded_args,
        };
        if normalized.first().is_none_or(|arg| arg.starts_with('-')) {
            managed.arg("run");
        }
        managed.args(normalized);
    }

    fn append_uvx_local_gate_lint(
        &self,
        managed: &mut ManagedCommand,
        pin: &GitHubPin,
        repo: &Path,
    ) {
        self.append_offline(managed);
        managed
            .arg("--from")
            .arg(pin.git_https_url())
            .args([
                "--with",
                "pyyaml",
                "ci-lint",
                "local-gate",
                "lint",
                "--repo",
            ])
            .arg(repo);
    }

    fn new_command(&self, request: &UvRequest<'_>) -> ManagedCommand {
        let uses_uvx = matches!(
            request,
            UvRequest::UvxCiLintLocalGate { .. }
                | UvRequest::UvxCiLintLocalGateLint { .. }
                | UvRequest::UvxCiLintEntrypoint { .. }
                | UvRequest::UvxCiLintPrecheck { .. }
                | UvRequest::UvxCiLintPyLint { .. }
        );
        let program = if uses_uvx {
            &self.options.uvx_binary
        } else {
            &self.options.uv_binary
        };
        let mut managed = ManagedCommand::new(program, ChildEnvPolicy::Probe);
        if let Some(cwd) = &self.options.cwd {
            managed.current_dir(cwd);
        }
        if let Some(cache_dir) = &self.options.cache_dir {
            managed.env_key(EnvKey::UvCacheDir, cache_dir);
        }
        managed
    }

    fn append_uvx_precheck(
        &self,
        managed: &mut ManagedCommand,
        pin: &GitHubPin,
        repo: &Path,
        scope: PrecheckScope,
    ) {
        self.append_offline(managed);
        managed
            .arg("--from")
            .arg(pin.git_https_url())
            .args(["--with", "pyyaml", "ci-lint", "precheck", "--local"]);
        if scope == PrecheckScope::Workflows {
            managed.arg("--workflow-only");
        }
        managed.arg("--repo").arg(repo);
    }

    fn append_uvx_py_lint(
        &self,
        managed: &mut ManagedCommand,
        pin: Option<&GitHubPin>,
        root: &Path,
        baseline: Option<&Path>,
        excludes: &[&str],
    ) {
        self.append_offline(managed);
        let from_url = pin.map_or_else(
            || "git+https://github.com/forge-ci/ci.yml".to_owned(),
            GitHubPin::git_https_url,
        );
        managed
            .arg("--from")
            .arg(from_url)
            .args(["--with", "pyyaml", "ci-lint", "py", "lint", "--root"])
            .arg(root);
        if let Some(baseline) = baseline {
            managed.arg("--baseline").arg(baseline);
        }
        for exclude in excludes {
            managed.arg("--exclude").arg(exclude);
        }
    }

    fn append_pinned_tool_run(
        &self,
        managed: &mut ManagedCommand,
        from_spec: &str,
        with_deps: &[String],
        isolated: bool,
        no_config: bool,
        op: PinnedToolOp<'_>,
    ) {
        self.append_offline(managed);
        if no_config {
            managed.arg("--no-config");
        }
        managed.args(["tool", "run"]);
        if isolated {
            managed.arg("--isolated");
        }
        managed.arg("--from").arg(from_spec);
        for dep in with_deps {
            managed.arg("--with").arg(dep);
        }
        op.append_args(managed);
    }
}

impl ToolManifest for Manifest {
    type Request<'a> = UvRequest<'a>;

    fn deadline(&self) -> Duration {
        self.options.timeout.duration()
    }

    fn context(&self) -> &'static str {
        "uv tool runner"
    }

    fn render(&self, request: UvRequest<'_>) -> Command {
        let mut managed = self.new_command(&request);
        match request {
            UvRequest::Version => {
                managed.arg("--version");
            }
            UvRequest::PinnedToolRun {
                pin,
                with_deps,
                isolated,
                no_config,
                op,
            } => self.append_pinned_tool_run(
                &mut managed,
                &pin.requirement_spec(),
                with_deps,
                isolated,
                no_config,
                op,
            ),
            UvRequest::PinnedToolSourceRun {
                source,
                with_deps,
                isolated,
                no_config,
                op,
            } => self.append_pinned_tool_run(
                &mut managed,
                &source.requirement_spec(),
                with_deps,
                isolated,
                no_config,
                op,
            ),
            UvRequest::RunPythonScript {
                python,
                with_packages,
                script,
                script_args,
            } => {
                self.begin_uv_run_python(&mut managed, python, with_packages);
                managed.arg("python").arg(script).args(script_args);
            }
            UvRequest::RunPinnedWithPython {
                python,
                with_packages,
                op,
            } => {
                self.begin_uv_run_python(&mut managed, python, with_packages);
                op.append_args(&mut managed);
            }
            UvRequest::UvxCiLintLocalGate {
                pin,
                forwarded_args,
            } => self.append_uvx_local_gate(&mut managed, pin, forwarded_args),
            UvRequest::UvxCiLintLocalGateLint { pin, repo } => {
                self.append_uvx_local_gate_lint(&mut managed, pin, repo)
            }
            UvRequest::UvxCiLintEntrypoint { pin, base } => {
                self.append_offline(&mut managed);
                managed.arg("--from").arg(pin.git_https_url()).args([
                    "--with",
                    "pyyaml",
                    "ci-lint",
                    "lint-entrypoint",
                    "--repo",
                    ".",
                ]);
                if let Some(base) = base {
                    managed.arg("--base-ref").arg(base);
                }
            }
            UvRequest::UvxCiLintPrecheck { pin, repo, scope } => {
                self.append_uvx_precheck(&mut managed, pin, repo, scope)
            }
            UvRequest::UvxCiLintPyLint {
                pin,
                root,
                baseline,
                excludes,
            } => self.append_uvx_py_lint(&mut managed, pin, root, baseline, excludes),
            UvRequest::RunPythonSuite {
                runner,
                python,
                no_project,
                forwarded_args,
            } => {
                managed.arg("run");
                self.append_offline(&mut managed);
                if no_project {
                    managed.arg("--no-project");
                }
                if let Some(py) = python {
                    managed.args(["--python", py.as_str()]);
                }
                managed.arg(runner.as_str()).args(forwarded_args);
            }
        }
        managed.into_command()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn offline_policy_renders_offline_flag_on_uv_and_uvx() {
        let pin = ExactPin::parse_version("ruff", "0.12.12").expect("pin");
        let paths = vec![PathBuf::from("ci")];
        let manifest = Manifest::new(UvOptions::default().with_offline(OfflinePolicy::Offline));
        let cmd = manifest.render(UvRequest::PinnedToolRun {
            pin: &pin,
            with_deps: &[],
            isolated: true,
            no_config: true,
            op: PinnedToolOp::RuffCheck {
                select_mode: RuffSelectMode::ExtendSelectImports,
                force_exclude: true,
                paths: &paths,
            },
        });
        assert_eq!(cmd.get_program(), "uv");
        assert!(cmd.get_args().eq([
            "--offline",
            "--no-config",
            "tool",
            "run",
            "--isolated",
            "--from",
            "ruff==0.12.12",
            "ruff",
            "check",
            "--no-fix",
            "--force-exclude",
            "--extend-select",
            "I",
            "--",
            "ci",
        ]));

        let gh_pin = GitHubPin::parse("forge-ci/ci.yml@abc123").expect("pin");
        let gate_args = vec!["--lane".to_owned(), "rust".to_owned()];
        let uvx_cmd = manifest.render(UvRequest::UvxCiLintLocalGate {
            pin: &gh_pin,
            forwarded_args: &gate_args,
        });
        assert_eq!(uvx_cmd.get_program(), "uvx");
        assert!(uvx_cmd.get_args().eq([
            "--offline",
            "--with",
            "pyyaml",
            "--from",
            "git+https://github.com/forge-ci/ci.yml@abc123",
            "ci-lint",
            "local-gate",
            "run",
            "--lane",
            "rust",
        ]));

        let precheck_cmd = manifest.render(UvRequest::UvxCiLintPrecheck {
            scope: PrecheckScope::Project,
            pin: &gh_pin,
            repo: Path::new("."),
        });
        assert_eq!(precheck_cmd.get_program(), "uvx");
        assert!(precheck_cmd.get_args().eq([
            "--offline",
            "--from",
            "git+https://github.com/forge-ci/ci.yml@abc123",
            "--with",
            "pyyaml",
            "ci-lint",
            "precheck",
            "--local",
            "--repo",
            ".",
        ]));

        let gate_lint_cmd = manifest.render(UvRequest::UvxCiLintLocalGateLint {
            pin: &gh_pin,
            repo: Path::new("."),
        });
        assert_eq!(gate_lint_cmd.get_program(), "uvx");
        assert!(gate_lint_cmd.get_args().eq([
            "--offline",
            "--from",
            "git+https://github.com/forge-ci/ci.yml@abc123",
            "--with",
            "pyyaml",
            "ci-lint",
            "local-gate",
            "lint",
            "--repo",
            ".",
        ]));
    }

    #[test]
    fn uv_run_pinned_basedpyright_renders_exact_args() {
        let pin = ExactPin::parse_version("basedpyright", "1.40.0").expect("pin");
        let pkgs = [
            PackageReq::Pinned(&pin),
            PackageReq::MinVersion {
                name: "pytest",
                min: "8.0",
            },
            PackageReq::Bare("types-PyYAML"),
        ];
        let manifest = Manifest::new(UvOptions::default());
        let cmd = manifest.render(UvRequest::RunPinnedWithPython {
            python: PythonVersion::Py313,
            with_packages: &pkgs,
            op: PinnedToolOp::Basedpyright {
                threads: 4,
                project: None,
                baseline_discard: true,
                paths: &[],
            },
        });
        assert!(cmd.get_args().eq([
            "run",
            "--no-project",
            "--python",
            "3.13",
            "--with",
            "basedpyright==1.40.0",
            "--with",
            "pytest>=8.0",
            "--with",
            "types-PyYAML",
            "basedpyright",
            "--threads",
            "4",
            "--baselinemode",
            "discard",
        ]));
    }

    #[test]
    fn cache_dir_uses_typed_uv_cache_dir_env_key() {
        let manifest = Manifest::new(UvOptions::default().with_cache_dir("/tmp/uv-cache"));
        let cmd = manifest.render(UvRequest::Version);
        let envs: std::collections::HashMap<_, _> = cmd.get_envs().collect();
        assert_eq!(
            envs.get(std::ffi::OsStr::new("UV_CACHE_DIR")),
            Some(&Some(std::ffi::OsStr::new("/tmp/uv-cache")))
        );
    }

    #[test]
    fn ruff_emits_option_terminator_and_basedpyright_rejects_leading_dash_paths() {
        let pin = ExactPin::parse_version("ruff", "0.12.12").expect("pin");
        let paths = vec![
            PathBuf::from("-leading-dash.py"),
            PathBuf::from("dir with spaces/mod.py"),
        ];
        let manifest = Manifest::new(UvOptions::default());

        let isort = manifest.render(UvRequest::PinnedToolRun {
            pin: &pin,
            with_deps: &[],
            isolated: true,
            no_config: true,
            op: PinnedToolOp::RuffIsortFix {
                force_exclude: true,
                paths: &paths,
            },
        });
        assert!(isort.get_args().eq([
            "--no-config",
            "tool",
            "run",
            "--isolated",
            "--from",
            "ruff==0.12.12",
            "ruff",
            "check",
            "--select",
            "I",
            "--fix",
            "--no-unsafe-fixes",
            "--force-exclude",
            "--",
            "-leading-dash.py",
            "dir with spaces/mod.py",
        ]));

        let fmt = manifest.render(UvRequest::PinnedToolRun {
            pin: &pin,
            with_deps: &[],
            isolated: true,
            no_config: true,
            op: PinnedToolOp::RuffFormat {
                check: true,
                line_length: Some(88),
                force_exclude: true,
                paths: &paths,
            },
        });
        assert!(fmt.get_args().eq([
            "--no-config",
            "tool",
            "run",
            "--isolated",
            "--from",
            "ruff==0.12.12",
            "ruff",
            "format",
            "--force-exclude",
            "--check",
            "--line-length",
            "88",
            "--",
            "-leading-dash.py",
            "dir with spaces/mod.py",
        ]));

        // Basedpyright does not accept `--`, so NonFlagPath rejects leading `-`.
        assert!(NonFlagPath::parse("").is_err());
        assert!(NonFlagPath::parse("-leading-dash.py").is_err());
        assert!(NonFlagPath::parse("--project").is_err());
        assert!(NonFlagPath::parse("bad\0path.py").is_err());
        let safe = [NonFlagPath::parse("dir with spaces/mod.py").expect("safe path")];
        let bp_pin = ExactPin::parse_version("basedpyright", "1.40.0").expect("pin");
        let bp_cmd = manifest.render(UvRequest::PinnedToolRun {
            pin: &bp_pin,
            with_deps: &[],
            isolated: true,
            no_config: true,
            op: PinnedToolOp::Basedpyright {
                threads: 2,
                project: Some(Path::new("/tmp/my proj/pyproject.toml")),
                baseline_discard: false,
                paths: &safe,
            },
        });
        assert!(bp_cmd.get_args().eq([
            "--no-config",
            "tool",
            "run",
            "--isolated",
            "--from",
            "basedpyright==1.40.0",
            "basedpyright",
            "--threads",
            "2",
            "--project",
            "/tmp/my proj/pyproject.toml",
            "dir with spaces/mod.py",
        ]));
    }
}
