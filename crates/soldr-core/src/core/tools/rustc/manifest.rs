//! `rustc` probe invocation grammar. All compiler probe argv are serialized here.

use std::ffi::OsStr;
use std::path::Path;
use std::process::Command;
use std::time::Duration;

use crate::core::tools::{ToolEnvOverlay, ToolManifest, ToolchainHomePolicy};
use crate::core::{ChildEnvPolicy, ManagedCommand};

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum RustcExecutable<'a> {
    #[default]
    Ambient,
    Path(&'a Path),
    OsStr(&'a OsStr),
}

impl RustcExecutable<'_> {
    fn as_os_str(&self) -> &OsStr {
        match self {
            Self::Ambient => OsStr::new("rustc"),
            Self::Path(path) => path.as_os_str(),
            Self::OsStr(raw) => raw,
        }
    }
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum RustcDeadline {
    #[default]
    Probe,
    Custom(Duration),
}

impl RustcDeadline {
    fn as_duration(self) -> Duration {
        match self {
            Self::Probe => crate::platform::wait::PROBE,
            Self::Custom(duration) => duration,
        }
    }
}

#[derive(Clone, Copy, Debug, Default)]
pub struct RustcOptions<'a> {
    pub executable: RustcExecutable<'a>,
    pub working_dir: Option<&'a Path>,
    pub homes: ToolchainHomePolicy<'a>,
    pub env_overlay: Option<&'a ToolEnvOverlay>,
    pub deadline: RustcDeadline,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Request {
    VersionLine,
    VerboseVersion,
    PrintSysroot,
    PrintHostTuple,
}

pub(super) struct Manifest<'a> {
    options: RustcOptions<'a>,
}

impl<'a> Manifest<'a> {
    pub(super) fn new(options: RustcOptions<'a>) -> Self {
        Self { options }
    }
}

impl ToolManifest for Manifest<'_> {
    type Request<'a> = Request;

    fn deadline(&self) -> Duration {
        self.options.deadline.as_duration()
    }

    fn context(&self) -> &'static str {
        "rustc compiler probe"
    }

    fn render(&self, request: Request) -> Command {
        let mut cmd =
            ManagedCommand::new(self.options.executable.as_os_str(), ChildEnvPolicy::Probe)
                .into_command();
        self.options.homes.apply(&mut cmd);
        if let Some(overlay) = self.options.env_overlay {
            overlay.apply_to(&mut cmd);
        }
        if let Some(dir) = self.options.working_dir {
            cmd.current_dir(dir);
        }
        match request {
            Request::VersionLine => cmd.arg("-V"),
            Request::VerboseVersion => cmd.arg("-vV"),
            Request::PrintSysroot => cmd.args(["--print", "sysroot"]),
            Request::PrintHostTuple => cmd.args(["--print", "host-tuple"]),
        };
        cmd
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn renders_exact_compiler_probe_argv() {
        let manifest = Manifest::new(RustcOptions {
            executable: RustcExecutable::Path(Path::new("/opt/rust/bin/rustc")),
            working_dir: Some(Path::new("/tmp/workspace")),
            ..RustcOptions::default()
        });

        let version = manifest.render(Request::VersionLine);
        assert_eq!(version.get_program(), "/opt/rust/bin/rustc");
        assert_eq!(version.get_current_dir(), Some(Path::new("/tmp/workspace")));
        assert!(version.get_args().eq(["-V"]));

        let verbose = manifest.render(Request::VerboseVersion);
        assert!(verbose.get_args().eq(["-vV"]));

        let sysroot = manifest.render(Request::PrintSysroot);
        assert!(sysroot.get_args().eq(["--print", "sysroot"]));

        let host_tuple = manifest.render(Request::PrintHostTuple);
        assert!(host_tuple.get_args().eq(["--print", "host-tuple"]));
    }

    #[test]
    fn ambient_executable_uses_rustc_and_scrubs_probe_env() {
        let manifest = Manifest::new(RustcOptions::default());
        let cmd = manifest.render(Request::PrintHostTuple);
        assert_eq!(cmd.get_program(), "rustc");
        let envs: std::collections::HashMap<_, _> = cmd
            .get_envs()
            .map(|(k, v)| (k.to_owned(), v.map(ToOwned::to_owned)))
            .collect();
        assert_eq!(envs.get(OsStr::new("SOLDR_PORCELAIN")), Some(&None));
        assert_eq!(envs.get(OsStr::new("RUSTC_WRAPPER")), Some(&None));
    }

    #[test]
    fn rustc_preserves_spaced_and_leading_dash_paths() {
        let manifest = Manifest::new(RustcOptions {
            executable: RustcExecutable::Path(Path::new("/opt/rust tools/-rustc")),
            working_dir: Some(Path::new("/tmp/ws with spaces/-dir")),
            ..RustcOptions::default()
        });
        let cmd = manifest.render(Request::VersionLine);
        assert_eq!(cmd.get_program(), "/opt/rust tools/-rustc");
        assert_eq!(
            cmd.get_current_dir(),
            Some(Path::new("/tmp/ws with spaces/-dir"))
        );
        assert!(cmd.get_args().eq(["-V"]));
    }
}
