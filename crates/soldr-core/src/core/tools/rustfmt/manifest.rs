//! `rustfmt` invocation grammar (`soldr#5724`, meta `soldr#5511`).
//!
//! All Soldr-authored `rustfmt` argv are serialized here. `render` is pure and
//! side-effect-free.

use std::ffi::OsStr;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::time::Duration;

use crate::core::tools::{ToolManifest, ToolchainHomePolicy};
use crate::core::{ChildEnvPolicy, ManagedCommand};

/// Which `rustfmt` executable to invoke.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum RustfmtExecutable<'a> {
    #[default]
    Ambient,
    Path(&'a Path),
    OsStr(&'a OsStr),
}

impl RustfmtExecutable<'_> {
    pub(super) fn as_os_str(&self) -> &OsStr {
        match self {
            Self::Ambient => OsStr::new("rustfmt"),
            Self::Path(path) => path.as_os_str(),
            Self::OsStr(raw) => raw,
        }
    }
}

/// Bounded deadline profile for `rustfmt` operations.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum RustfmtDeadline {
    #[default]
    Check,
    Probe,
    Custom(Duration),
}

impl RustfmtDeadline {
    pub(super) fn as_duration(self) -> Duration {
        match self {
            Self::Check => crate::platform::wait::WHOLE_COMMAND,
            Self::Probe => crate::platform::wait::PROBE,
            Self::Custom(duration) => duration,
        }
    }
}

/// Typed `--color` value forwarded to `rustfmt`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum RustfmtColor<'a> {
    Auto,
    Always,
    Never,
    Custom(&'a str),
}

impl<'a> RustfmtColor<'a> {
    #[must_use]
    pub fn parse(raw: &'a str) -> Self {
        match raw {
            "auto" => Self::Auto,
            "always" => Self::Always,
            "never" => Self::Never,
            other => Self::Custom(other),
        }
    }

    #[must_use]
    pub fn as_str(self) -> &'a str {
        match self {
            Self::Auto => "auto",
            Self::Always => "always",
            Self::Never => "never",
            Self::Custom(other) => other,
        }
    }
}

/// Typed flags for a non-mutating `rustfmt --check` invocation.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub struct RustfmtCheckFlags<'a> {
    pub edition: Option<&'a str>,
    pub skip_children: bool,
    pub color: Option<RustfmtColor<'a>>,
}

/// Immutable options for a [`super::RustfmtTool`] instance.
#[derive(Clone, Copy, Debug, Default)]
pub struct RustfmtOptions<'a> {
    pub executable: RustfmtExecutable<'a>,
    pub working_dir: Option<&'a Path>,
    pub homes: ToolchainHomePolicy<'a>,
    pub deadline: RustfmtDeadline,
}

/// Closed set of typed `rustfmt` operations.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum RustfmtRequest<'a> {
    /// `rustfmt --version` probe.
    Version,
    /// Non-mutating format check over an explicit slice of `.rs` files.
    CheckFiles {
        flags: RustfmtCheckFlags<'a>,
        files: &'a [PathBuf],
    },
}

pub(super) struct Manifest<'a> {
    options: RustfmtOptions<'a>,
}

impl<'a> Manifest<'a> {
    pub(super) fn new(options: RustfmtOptions<'a>) -> Self {
        Self { options }
    }

    pub(super) fn binary(&self) -> &OsStr {
        self.options.executable.as_os_str()
    }
}

impl ToolManifest for Manifest<'_> {
    type Request<'a> = RustfmtRequest<'a>;

    fn deadline(&self) -> Duration {
        self.options.deadline.as_duration()
    }

    fn context(&self) -> &'static str {
        "rustfmt operation"
    }

    fn render(&self, request: RustfmtRequest<'_>) -> Command {
        let mut cmd =
            ManagedCommand::new(self.options.executable.as_os_str(), ChildEnvPolicy::Probe)
                .into_command();
        self.options.homes.apply(&mut cmd);
        if let Some(dir) = self.options.working_dir {
            cmd.current_dir(dir);
        }
        match request {
            RustfmtRequest::Version => {
                cmd.arg("--version");
            }
            RustfmtRequest::CheckFiles { flags, files } => {
                if let Some(edition) = flags.edition.filter(|value| !value.is_empty()) {
                    cmd.args(["--edition", edition]);
                }
                if flags.skip_children {
                    cmd.args(["--config", "skip_children=true"]);
                }
                cmd.arg("--check");
                if let Some(color) = flags.color {
                    let value = color.as_str();
                    if !value.is_empty() {
                        cmd.args(["--color", value]);
                    }
                }
                if !files.is_empty() {
                    // `--` prevents file paths starting with `-` from being parsed as flags.
                    cmd.arg("--");
                    for file in files {
                        cmd.arg(file);
                    }
                }
            }
        }
        cmd
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn args_of(cmd: &Command) -> Vec<String> {
        cmd.get_args()
            .map(|a| a.to_string_lossy().into_owned())
            .collect()
    }

    #[test]
    fn check_files_renders_exact_flags_and_separator_before_paths() {
        let files = vec![
            PathBuf::from("src/lib.rs"),
            PathBuf::from("src/with spaces.rs"),
            PathBuf::from("-leading-dash.rs"),
        ];
        let manifest = Manifest::new(RustfmtOptions {
            executable: RustfmtExecutable::Path(Path::new("/opt/rust/bin/rustfmt")),
            working_dir: Some(Path::new("/repo/work space")),
            ..RustfmtOptions::default()
        });

        let cmd = manifest.render(RustfmtRequest::CheckFiles {
            flags: RustfmtCheckFlags {
                edition: Some("2021"),
                skip_children: true,
                color: Some(RustfmtColor::Never),
            },
            files: &files,
        });

        assert_eq!(cmd.get_program(), "/opt/rust/bin/rustfmt");
        assert_eq!(cmd.get_current_dir(), Some(Path::new("/repo/work space")));
        assert_eq!(
            args_of(&cmd),
            vec![
                "--edition",
                "2021",
                "--config",
                "skip_children=true",
                "--check",
                "--color",
                "never",
                "--",
                "src/lib.rs",
                "src/with spaces.rs",
                "-leading-dash.rs",
            ]
        );
    }

    #[test]
    fn minimal_check_files_and_version_render_clean_argv_and_probe_env() {
        let manifest = Manifest::new(RustfmtOptions::default());

        let version = manifest.render(RustfmtRequest::Version);
        assert_eq!(version.get_program(), "rustfmt");
        assert_eq!(args_of(&version), vec!["--version"]);

        let files = vec![PathBuf::from("main.rs")];
        let check = manifest.render(RustfmtRequest::CheckFiles {
            flags: RustfmtCheckFlags::default(),
            files: &files,
        });
        assert_eq!(args_of(&check), vec!["--check", "--", "main.rs"]);

        let empty = manifest.render(RustfmtRequest::CheckFiles {
            flags: RustfmtCheckFlags {
                edition: Some(""),
                skip_children: false,
                color: Some(RustfmtColor::Custom("")),
            },
            files: &[],
        });
        assert_eq!(args_of(&empty), vec!["--check"]);

        let envs: std::collections::HashMap<_, _> = check
            .get_envs()
            .map(|(k, v)| (k.to_owned(), v.map(ToOwned::to_owned)))
            .collect();
        assert_eq!(envs.get(OsStr::new("SOLDR_PORCELAIN")), Some(&None));
        assert_eq!(envs.get(OsStr::new("RUSTC_WRAPPER")), Some(&None));
    }
}
