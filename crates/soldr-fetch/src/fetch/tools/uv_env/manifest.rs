//! Invocation manifest for isolated `uv` tool environments (`uv venv`,
//! `uv pip install`). Eliminates ad-hoc `&[&OsStr]` argv construction in
//! `uv_env.rs` (soldr#5519, soldr#5524).

use std::path::{Path, PathBuf};
use std::process::Command;
use std::time::Duration;

use soldr_core::core::{ChildEnvPolicy, EnvKey, ManagedCommand, SoldrPaths, WrapperEnvAction};

use crate::fetch::tools::{SafeToolPath, ToolManifest};

/// Validated CPython version spec (e.g. `"3.12"`).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PythonVersion(String);

impl PythonVersion {
    pub fn parse(raw: &str) -> Result<Self, String> {
        let trimmed = raw.trim();
        if trimmed.is_empty()
            || trimmed.starts_with('-')
            || !trimmed.bytes().all(|b| b.is_ascii_digit() || b == b'.')
        {
            return Err(format!("invalid Python version spec {raw:?}"));
        }
        Ok(Self(trimmed.to_owned()))
    }

    #[must_use]
    pub fn as_str(&self) -> &str {
        &self.0
    }
}

/// Validated pinned PyPI package requirement (`<package>==<version>`).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct PyPiRequirement {
    package: String,
    version: String,
}

impl PyPiRequirement {
    pub fn new(package: &str, version: &str) -> Result<Self, String> {
        validate_pypi_token("package", package)?;
        validate_pypi_token("version", version)?;
        Ok(Self {
            package: package.to_owned(),
            version: version.to_owned(),
        })
    }

    #[must_use]
    pub fn pinned_spec(&self) -> String {
        format!("{}=={}", self.package, self.version)
    }
}

fn validate_pypi_token(field: &str, raw: &str) -> Result<(), String> {
    if raw.is_empty()
        || raw.starts_with('-')
        || raw.bytes().any(|b| b == 0 || b.is_ascii_whitespace())
    {
        return Err(format!("invalid PyPI {field} token {raw:?}"));
    }
    Ok(())
}

pub(super) enum UvEnvRequest<'a> {
    CreateVenv {
        python: &'a PythonVersion,
        env_dir: &'a SafeToolPath,
    },
    PipInstall {
        env_python: &'a SafeToolPath,
        requirement: &'a PyPiRequirement,
    },
}

pub(super) struct UvEnvManifest {
    uv_exe: PathBuf,
    uv_cache_dir: PathBuf,
    uv_python_install_dir: PathBuf,
    deadline: Duration,
}

impl UvEnvManifest {
    pub(super) fn new(uv_exe: &Path, paths: &SoldrPaths) -> Self {
        Self {
            uv_exe: uv_exe.to_path_buf(),
            uv_cache_dir: paths.root.join("uv-cache"),
            uv_python_install_dir: paths.root.join("uv-python"),
            deadline: crate::platform::wait::LONG_CHILD,
        }
    }
}

impl ToolManifest for UvEnvManifest {
    type Request<'a> = UvEnvRequest<'a>;

    fn deadline(&self) -> Duration {
        self.deadline
    }

    fn context(&self) -> &'static str {
        "uv tool environment"
    }

    fn render(&self, request: UvEnvRequest<'_>) -> Command {
        // Provisioning may source-build the PyPI package. Never inherit a
        // wrapper tied to the caller's already-finished Cargo session.
        let mut command = ManagedCommand::new(
            &self.uv_exe,
            ChildEnvPolicy::ChildCargo {
                wrapper: WrapperEnvAction::RemoveOwned,
                scrub_cache_lifecycle: false,
            },
        );
        command.env_key(EnvKey::UvCacheDir, &self.uv_cache_dir);
        command.env_key(EnvKey::UvPythonInstallDir, &self.uv_python_install_dir);
        let mut cmd = command.into_command();
        match request {
            UvEnvRequest::CreateVenv { python, env_dir } => {
                cmd.args(["venv", "--python", python.as_str()])
                    .arg(env_dir.as_os_str());
            }
            UvEnvRequest::PipInstall {
                env_python,
                requirement,
            } => {
                cmd.args(["pip", "install", "--python"])
                    .arg(env_python.as_os_str())
                    .arg(requirement.pinned_spec());
            }
        }
        cmd
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn uv_env_manifest_validates_inputs_and_renders_scoped_venv_and_pip_install() {
        assert!(PythonVersion::parse("-3.12").is_err());
        assert!(PythonVersion::parse("3.12 --evil").is_err());
        assert!(PyPiRequirement::new("--index-url", "1.0").is_err());
        assert!(PyPiRequirement::new("maturin", "1.0 --extra").is_err());

        let paths = SoldrPaths::with_root(PathBuf::from("/tmp/soldr root"));
        let manifest = UvEnvManifest::new(Path::new("/tmp/soldr root/bin/uv"), &paths);
        let py = PythonVersion::parse("3.12").unwrap();
        let env_dir = SafeToolPath::parse_non_flag("/tmp/soldr root/bin/maturin-uv-1.8").unwrap();
        let venv = manifest.render(UvEnvRequest::CreateVenv {
            python: &py,
            env_dir: &env_dir,
        });
        assert_eq!(venv.get_program(), "/tmp/soldr root/bin/uv");
        assert_eq!(
            venv.get_args().collect::<Vec<_>>(),
            vec![
                "venv",
                "--python",
                "3.12",
                "/tmp/soldr root/bin/maturin-uv-1.8"
            ]
        );

        let env_py =
            SafeToolPath::parse_non_flag("/tmp/soldr root/bin/maturin-uv-1.8/bin/python").unwrap();
        let req = PyPiRequirement::new("maturin", "1.8.0").unwrap();
        let pip = manifest.render(UvEnvRequest::PipInstall {
            env_python: &env_py,
            requirement: &req,
        });
        assert_eq!(
            pip.get_args().collect::<Vec<_>>(),
            vec![
                "pip",
                "install",
                "--python",
                "/tmp/soldr root/bin/maturin-uv-1.8/bin/python",
                "maturin==1.8.0",
            ]
        );
    }
}
