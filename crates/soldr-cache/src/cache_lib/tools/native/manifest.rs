//! Invocation manifests for native binary inspection and metadata tools
//! (`llvm-objcopy`, `ldd`, `chmod`) scoped under soldr#5519 / soldr#5524.

use std::ffi::OsString;
use std::path::PathBuf;
use std::process::Command;
use std::time::Duration;

use soldr_core::core::{ChildEnvPolicy, ManagedCommand};

use crate::cache_lib::tools::{SafePath, ToolManifest};

/// Validated object-file section name (e.g. `__DATA,__soldr_meta` or `.note.soldr`).
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ObjcopySection(String);

impl ObjcopySection {
    pub fn parse(raw: &str) -> Result<Self, String> {
        if raw.is_empty() {
            return Err("section name must not be empty".into());
        }
        if raw.starts_with('-') {
            return Err(format!("section name {raw:?} must not start with '-'"));
        }
        if raw
            .bytes()
            .any(|b| b == 0 || b == b'=' || b.is_ascii_whitespace())
        {
            return Err(format!(
                "section name {raw:?} contains disallowed whitespace, '=', or NUL"
            ));
        }
        Ok(Self(raw.to_owned()))
    }

    #[must_use]
    pub fn as_str(&self) -> &str {
        &self.0
    }
}

/// Immutable options for [`ObjcopyManifest`].
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct ObjcopyOptions {
    /// Explicit resolved binary path or `None` to locate `llvm-objcopy` on `PATH`.
    pub executable: Option<PathBuf>,
    pub deadline: Duration,
}

impl Default for ObjcopyOptions {
    fn default() -> Self {
        Self {
            executable: None,
            deadline: Duration::from_secs(60),
        }
    }
}

pub(super) enum ObjcopyRequest<'a> {
    Version,
    AddSection {
        section: &'a ObjcopySection,
        payload: &'a SafePath,
        input: &'a SafePath,
        output: &'a SafePath,
    },
    DumpSection {
        section: &'a ObjcopySection,
        input: &'a SafePath,
        output: &'a SafePath,
    },
    StripDebug {
        input: &'a SafePath,
        output: &'a SafePath,
    },
}

pub(super) struct ObjcopyManifest {
    options: ObjcopyOptions,
}

impl ObjcopyManifest {
    pub(super) fn new(options: ObjcopyOptions) -> Self {
        Self { options }
    }
}

impl ToolManifest for ObjcopyManifest {
    type Request<'a> = ObjcopyRequest<'a>;

    fn deadline(&self) -> Duration {
        self.options.deadline
    }

    fn context(&self) -> &'static str {
        "llvm-objcopy command"
    }

    fn render(&self, request: ObjcopyRequest<'_>) -> Command {
        let program: OsString = match &self.options.executable {
            Some(path) => path.as_os_str().to_os_string(),
            None => OsString::from("llvm-objcopy"),
        };
        let mut cmd = ManagedCommand::new(program, ChildEnvPolicy::Probe).into_command();
        match request {
            ObjcopyRequest::Version => {
                cmd.arg("--version");
            }
            ObjcopyRequest::AddSection {
                section,
                payload,
                input,
                output,
            } => {
                let mut pair = OsString::from(section.as_str());
                pair.push("=");
                pair.push(payload.as_os_str());
                cmd.arg("--add-section")
                    .arg(pair)
                    .arg(input.as_os_str())
                    .arg(output.as_os_str());
            }
            ObjcopyRequest::DumpSection {
                section,
                input,
                output,
            } => {
                let mut pair = OsString::from(section.as_str());
                pair.push("=");
                pair.push(output.as_os_str());
                cmd.arg("--dump-section").arg(pair).arg(input.as_os_str());
            }
            ObjcopyRequest::StripDebug { input, output } => {
                cmd.arg("--strip-debug")
                    .arg(input.as_os_str())
                    .arg(output.as_os_str());
            }
        }
        cmd
    }
}

/// Immutable options for [`LddManifest`].
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct LddOptions {
    pub deadline: Duration,
}

impl Default for LddOptions {
    fn default() -> Self {
        Self {
            deadline: crate::platform::wait::PROBE,
        }
    }
}

pub(super) enum LddRequest<'a> {
    Version,
    InspectBinary { binary: &'a SafePath },
}

pub(super) struct LddManifest {
    options: LddOptions,
}

impl LddManifest {
    pub(super) fn new(options: LddOptions) -> Self {
        Self { options }
    }
}

impl ToolManifest for LddManifest {
    type Request<'a> = LddRequest<'a>;

    fn deadline(&self) -> Duration {
        self.options.deadline
    }

    fn context(&self) -> &'static str {
        "ldd binary inspection"
    }

    fn render(&self, request: LddRequest<'_>) -> Command {
        let mut cmd = ManagedCommand::new("ldd", ChildEnvPolicy::Probe).into_command();
        match request {
            LddRequest::Version => {
                cmd.arg("--version");
            }
            LddRequest::InspectBinary { binary } => {
                cmd.arg("--").arg(binary.as_os_str());
            }
        }
        cmd
    }
}

/// Validated POSIX octal permission mode (`0o0000..=0o7777`).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct ChmodMode(u32);

impl ChmodMode {
    pub const EXECUTABLE_FILE: Self = Self(0o755);
    pub const REGULAR_FILE: Self = Self(0o644);

    pub fn new(mode: u32) -> Result<Self, String> {
        if mode > 0o7777 {
            return Err(format!("chmod mode {mode:#o} exceeds 0o7777"));
        }
        Ok(Self(mode))
    }

    #[must_use]
    pub fn as_u32(self) -> u32 {
        self.0
    }
}

/// Immutable options for [`ChmodManifest`].
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct ChmodOptions {
    pub deadline: Duration,
}

impl Default for ChmodOptions {
    fn default() -> Self {
        Self {
            deadline: crate::platform::wait::PROBE,
        }
    }
}

pub(super) enum ChmodRequest<'a> {
    SetMode { mode: ChmodMode, path: &'a SafePath },
}

pub(super) struct ChmodManifest {
    options: ChmodOptions,
}

impl ChmodManifest {
    pub(super) fn new(options: ChmodOptions) -> Self {
        Self { options }
    }
}

impl ToolManifest for ChmodManifest {
    type Request<'a> = ChmodRequest<'a>;

    fn deadline(&self) -> Duration {
        self.options.deadline
    }

    fn context(&self) -> &'static str {
        "chmod permission update"
    }

    fn render(&self, request: ChmodRequest<'_>) -> Command {
        let mut cmd = ManagedCommand::new("chmod", ChildEnvPolicy::Probe).into_command();
        match request {
            ChmodRequest::SetMode { mode, path } => {
                cmd.arg(format!("{:04o}", mode.as_u32()))
                    .arg("--")
                    .arg(path.as_os_str());
            }
        }
        cmd
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn objcopy_section_rejects_flags_equals_whitespace_and_empty() {
        assert!(ObjcopySection::parse("").is_err());
        assert!(ObjcopySection::parse("--evil").is_err());
        assert!(ObjcopySection::parse("sec=payload").is_err());
        assert!(ObjcopySection::parse("bad sec").is_err());
        assert_eq!(
            ObjcopySection::parse("__DATA,__soldr_meta")
                .unwrap()
                .as_str(),
            "__DATA,__soldr_meta"
        );
    }

    #[test]
    fn objcopy_manifest_keeps_spaced_payload_path_in_single_os_arg() {
        let manifest = ObjcopyManifest::new(ObjcopyOptions {
            executable: Some(PathBuf::from("/opt/llvm bin/llvm-objcopy")),
            deadline: Duration::from_secs(30),
        });
        let section = ObjcopySection::parse("__DATA,__soldr").unwrap();
        let payload = SafePath::parse("/tmp/my payload/meta.bin").unwrap();
        let input = SafePath::parse_non_flag("/tmp/in dir/a.o").unwrap();
        let output = SafePath::parse_non_flag("/tmp/out dir/b.o").unwrap();

        let cmd = manifest.render(ObjcopyRequest::AddSection {
            section: &section,
            payload: &payload,
            input: &input,
            output: &output,
        });
        assert_eq!(cmd.get_program(), "/opt/llvm bin/llvm-objcopy");
        assert_eq!(
            cmd.get_args().collect::<Vec<_>>(),
            vec![
                "--add-section",
                "__DATA,__soldr=/tmp/my payload/meta.bin",
                "/tmp/in dir/a.o",
                "/tmp/out dir/b.o",
            ]
        );
    }

    #[test]
    fn ldd_and_chmod_manifests_terminate_options_before_leading_dash_paths() {
        let ldd = LddManifest::new(LddOptions::default());
        let binary = SafePath::parse("-weird binary").unwrap();
        let ldd_cmd = ldd.render(LddRequest::InspectBinary { binary: &binary });
        assert_eq!(ldd_cmd.get_program(), "ldd");
        assert_eq!(
            ldd_cmd.get_args().collect::<Vec<_>>(),
            vec!["--", "-weird binary"]
        );

        assert!(ChmodMode::new(0o10000).is_err());
        let chmod = ChmodManifest::new(ChmodOptions::default());
        let target = SafePath::parse("-script with spaces.sh").unwrap();
        let chmod_cmd = chmod.render(ChmodRequest::SetMode {
            mode: ChmodMode::EXECUTABLE_FILE,
            path: &target,
        });
        assert_eq!(chmod_cmd.get_program(), "chmod");
        assert_eq!(
            chmod_cmd.get_args().collect::<Vec<_>>(),
            vec!["0755", "--", "-script with spaces.sh"]
        );
    }
}
