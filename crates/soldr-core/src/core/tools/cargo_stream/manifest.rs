//! Cargo read-only streaming invocation grammar (`soldr#5548`, Pilot #2).
//!
//! Pure, side-effect-free `ToolManifest` rendering for Cargo metadata and
//! dependency-tree streaming queries. Only this file spells `cargo` flags.

use std::ffi::OsString;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::time::Duration;

use crate::core::tools::ToolManifest;
use crate::core::{ChildEnvPolicy, ManagedCommand};

/// Registered executable selection for Cargo streaming probes.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub enum CargoProgram {
    #[default]
    PathCargo,
    Explicit(PathBuf),
}

impl CargoProgram {
    fn as_os_string(&self) -> OsString {
        match self {
            Self::PathCargo => OsString::from("cargo"),
            Self::Explicit(path) => path.clone().into_os_string(),
        }
    }
}

/// Color control rendered explicitly at the manifest boundary.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum CargoColor {
    #[default]
    Never,
    Always,
}

impl CargoColor {
    const fn as_flag_value(self) -> &'static str {
        match self {
            Self::Never => "never",
            Self::Always => "always",
        }
    }
}

/// Offline / locked mode for reproducible Cargo metadata and tree queries.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum CargoResolutionMode {
    #[default]
    Default,
    LockedOffline,
}

/// Immutable, validated options for [`super::CargoStreamClient`].
#[derive(Clone, Debug)]
pub struct CargoStreamOptions {
    pub program: CargoProgram,
    pub color: CargoColor,
    pub resolution: CargoResolutionMode,
    pub deadline: Duration,
}

impl Default for CargoStreamOptions {
    fn default() -> Self {
        Self {
            program: CargoProgram::PathCargo,
            color: CargoColor::Never,
            resolution: CargoResolutionMode::Default,
            deadline: crate::platform::wait::PROBE,
        }
    }
}

pub(super) enum Request<'a> {
    Version,
    Tree {
        manifest_path: Option<&'a Path>,
        depth: Option<usize>,
    },
    Metadata {
        manifest_path: Option<&'a Path>,
        no_deps: bool,
    },
}

pub(super) struct Manifest<'a> {
    root: &'a Path,
    options: CargoStreamOptions,
}

impl<'a> Manifest<'a> {
    pub(super) fn new(root: &'a Path, options: CargoStreamOptions) -> Self {
        Self { root, options }
    }
}

impl ToolManifest for Manifest<'_> {
    type Request<'a> = Request<'a>;

    fn deadline(&self) -> Duration {
        self.options.deadline
    }

    fn context(&self) -> &'static str {
        "Cargo streaming query"
    }

    fn render(&self, request: Request<'_>) -> Command {
        let mut cmd =
            ManagedCommand::new(self.options.program.as_os_string(), ChildEnvPolicy::Probe)
                .into_command();
        cmd.current_dir(self.root);
        match request {
            Request::Version => {
                cmd.arg("--version");
            }
            Request::Tree {
                manifest_path,
                depth,
            } => {
                cmd.args(["tree", "--color", self.options.color.as_flag_value()]);
                if matches!(self.options.resolution, CargoResolutionMode::LockedOffline) {
                    cmd.args(["--locked", "--offline"]);
                }
                if let Some(path) = manifest_path {
                    cmd.arg("--manifest-path").arg(path);
                }
                if let Some(level) = depth {
                    cmd.args(["--depth", &level.to_string()]);
                }
            }
            Request::Metadata {
                manifest_path,
                no_deps,
            } => {
                cmd.args([
                    "metadata",
                    "--format-version",
                    "1",
                    "--color",
                    self.options.color.as_flag_value(),
                ]);
                if matches!(self.options.resolution, CargoResolutionMode::LockedOffline) {
                    cmd.args(["--locked", "--offline"]);
                }
                if no_deps {
                    cmd.arg("--no-deps");
                }
                if let Some(path) = manifest_path {
                    cmd.arg("--manifest-path").arg(path);
                }
            }
        }
        cmd
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::ffi::OsStr;

    #[test]
    fn renders_exact_version_tree_and_metadata_argv_without_io() {
        let manifest_path = Path::new("/tmp/workspace with spaces/Cargo.toml");
        let manifest = Manifest::new(
            Path::new("."),
            CargoStreamOptions {
                resolution: CargoResolutionMode::LockedOffline,
                ..CargoStreamOptions::default()
            },
        );

        let version = manifest.render(Request::Version);
        assert_eq!(version.get_program(), "cargo");
        assert!(version.get_args().eq(["--version"]));

        let tree = manifest.render(Request::Tree {
            manifest_path: Some(manifest_path),
            depth: Some(2),
        });
        assert_eq!(tree.get_program(), "cargo");
        assert_eq!(
            tree.get_args().collect::<Vec<_>>(),
            vec![
                OsStr::new("tree"),
                OsStr::new("--color"),
                OsStr::new("never"),
                OsStr::new("--locked"),
                OsStr::new("--offline"),
                OsStr::new("--manifest-path"),
                manifest_path.as_os_str(),
                OsStr::new("--depth"),
                OsStr::new("2"),
            ]
        );

        let metadata = manifest.render(Request::Metadata {
            manifest_path: Some(manifest_path),
            no_deps: true,
        });
        assert_eq!(metadata.get_program(), "cargo");
        assert_eq!(
            metadata.get_args().collect::<Vec<_>>(),
            vec![
                OsStr::new("metadata"),
                OsStr::new("--format-version"),
                OsStr::new("1"),
                OsStr::new("--color"),
                OsStr::new("never"),
                OsStr::new("--locked"),
                OsStr::new("--offline"),
                OsStr::new("--no-deps"),
                OsStr::new("--manifest-path"),
                manifest_path.as_os_str(),
            ]
        );
    }
}
