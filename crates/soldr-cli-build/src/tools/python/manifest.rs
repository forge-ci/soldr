//! Sole invocation renderer for Python interpreter subprocesses (soldr#5518).

use std::ffi::OsString;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::time::Duration;

use soldr_core::core::{ChildEnvPolicy, CommandEnvExt as _, EnvKey, ManagedCommand};

use crate::tools::{TimeoutProfile, ToolManifest};

/// Closed set of Python standard/packaging modules invoked via `python -m <module>`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum PythonModule {
    Pytest,
    Pyzest,
    Pip,
    Build,
    Wheel,
    Twine,
    Venv,
    Sysconfig,
}

impl PythonModule {
    /// Recognize supported test runners at the user command boundary.
    pub fn test_runner(name: &str) -> Option<Self> {
        match name {
            "pyzest" => Some(Self::Pyzest),
            "pytest" => Some(Self::Pytest),
            _ => None,
        }
    }

    pub(crate) const fn as_str(self) -> &'static str {
        match self {
            Self::Pytest => "pytest",
            Self::Pyzest => "pyzest",
            Self::Pip => "pip",
            Self::Build => "build",
            Self::Wheel => "wheel",
            Self::Twine => "twine",
            Self::Venv => "venv",
            Self::Sysconfig => "sysconfig",
        }
    }
}

/// Typed parameters for `src/soldr/_bundle_bins.py stage ...`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct BundleBinsStageRequest<'a> {
    pub script: &'a Path,
    pub wheel: &'a Path,
    pub pyproject: &'a Path,
    pub soldr: &'a Path,
    pub manifest_path: Option<&'a Path>,
    pub target: Option<&'a str>,
    pub profile_args: &'a [String],
}

/// Immutable options for a [`super::PythonTool`] instance.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PythonOptions {
    pub interpreter: OsString,
    pub cwd: Option<PathBuf>,
    pub self_spawn_edge: bool,
    pub timeout: TimeoutProfile,
}

impl PythonOptions {
    pub fn new(interpreter: impl Into<OsString>) -> Self {
        Self {
            interpreter: interpreter.into(),
            cwd: None,
            self_spawn_edge: false,
            timeout: TimeoutProfile::WholeCommand,
        }
    }

    pub fn with_cwd(mut self, cwd: impl Into<PathBuf>) -> Self {
        self.cwd = Some(cwd.into());
        self
    }

    pub fn with_self_spawn_edge(mut self, enabled: bool) -> Self {
        self.self_spawn_edge = enabled;
        self
    }

    pub fn with_timeout(mut self, timeout: TimeoutProfile) -> Self {
        self.timeout = timeout;
        self
    }
}

/// Closed set of Python interpreter operations.
#[derive(Clone, Copy, Debug)]
pub enum PythonRequest<'a> {
    /// `python --version`
    Version,
    /// `python <script> stage --wheel ...` (`soldr wheel` bundle-bins staging)
    StageBundleBins(BundleBinsStageRequest<'a>),
    /// `python <script> <args...>`
    RunScript {
        script: &'a Path,
        args: &'a [String],
    },
    /// `python -m <module> <args...>`
    RunModule {
        module: PythonModule,
        args: &'a [String],
    },
}

pub(super) struct Manifest {
    options: PythonOptions,
}

impl Manifest {
    pub(super) fn new(options: PythonOptions) -> Self {
        Self { options }
    }
}

impl ToolManifest for Manifest {
    type Request<'a> = PythonRequest<'a>;

    fn deadline(&self) -> Duration {
        self.options.timeout.duration()
    }

    fn context(&self) -> &'static str {
        "Python interpreter"
    }

    fn render(&self, request: PythonRequest<'_>) -> Command {
        let mut managed = ManagedCommand::new(&self.options.interpreter, ChildEnvPolicy::Probe);
        if let Some(cwd) = &self.options.cwd {
            managed.current_dir(cwd);
        }
        match request {
            PythonRequest::Version => {
                managed.arg("--version");
            }
            PythonRequest::StageBundleBins(stage) => {
                managed
                    .arg(stage.script)
                    .arg("stage")
                    .arg("--wheel")
                    .arg(stage.wheel)
                    .arg("--pyproject")
                    .arg(stage.pyproject)
                    .arg("--soldr")
                    .arg(stage.soldr);
                if let Some(manifest_path) = stage.manifest_path {
                    managed.arg("--manifest-path").arg(manifest_path);
                }
                if let Some(target) = stage.target {
                    managed.arg("--target").arg(target);
                }
                for profile in stage.profile_args {
                    // `=` form: argparse would read a bare `--release` as a new option.
                    managed.arg(format!("--profile-arg={profile}"));
                }
            }
            PythonRequest::RunScript { script, args } => {
                managed.arg(script).args(args);
            }
            PythonRequest::RunModule { module, args } => {
                managed.arg("-m").arg(module.as_str()).args(args);
            }
        }
        let mut cmd = managed.into_command();
        if self.options.self_spawn_edge {
            cmd.env_key(EnvKey::SoldrInternalSelfSpawnEdge, "1");
        }
        cmd
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn stage_bundle_bins_renders_os_native_paths_and_equals_profile_args() {
        let manifest = Manifest::new(
            PythonOptions::new("python3")
                .with_self_spawn_edge(true)
                .with_timeout(TimeoutProfile::LongChild),
        );
        let profile = vec!["--release".to_owned()];
        let cmd = manifest.render(PythonRequest::StageBundleBins(BundleBinsStageRequest {
            script: Path::new("/tmp/with space/_bundle_bins.py"),
            wheel: Path::new("/w/dist/a.whl"),
            pyproject: Path::new("/w/pyproject.toml"),
            soldr: Path::new("/bin/soldr"),
            manifest_path: Some(Path::new("/w/crates/py/Cargo.toml")),
            target: Some("x86_64-unknown-linux-gnu"),
            profile_args: &profile,
        }));
        assert_eq!(cmd.get_program(), "python3");
        assert!(cmd.get_args().eq([
            "/tmp/with space/_bundle_bins.py",
            "stage",
            "--wheel",
            "/w/dist/a.whl",
            "--pyproject",
            "/w/pyproject.toml",
            "--soldr",
            "/bin/soldr",
            "--manifest-path",
            "/w/crates/py/Cargo.toml",
            "--target",
            "x86_64-unknown-linux-gnu",
            "--profile-arg=--release",
        ]));
        let envs: std::collections::HashMap<_, _> = cmd.get_envs().collect();
        assert_eq!(
            envs.get(std::ffi::OsStr::new("SOLDR_INTERNAL_SELF_SPAWN_EDGE")),
            Some(&Some(std::ffi::OsStr::new("1")))
        );
    }

    #[test]
    fn run_module_renders_dash_m_before_module_args() {
        let manifest = Manifest::new(PythonOptions::new("python3"));
        let args = vec!["-q".to_owned(), "tests/".to_owned()];
        let cmd = manifest.render(PythonRequest::RunModule {
            module: PythonModule::Pytest,
            args: &args,
        });
        assert!(cmd.get_args().eq(["-m", "pytest", "-q", "tests/"]));
    }
}
