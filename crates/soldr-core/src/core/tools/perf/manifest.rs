//! Linux `perf` invocation manifest (`soldr#5722`).
//!
//! All `perf` subcommands and flags live strictly inside this manifest.
//! `render` is pure and side-effect-free.

use std::path::{Path, PathBuf};
use std::process::Command;
use std::time::Duration;

use crate::core::tools::ToolManifest;
use crate::core::{ChildEnvPolicy, ManagedCommand, SoldrError};

/// Validated specification for `perf record -F <freq> -g -p <pid> -o <out> -- sleep <secs>`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PerfRecordSpec {
    pid: u32,
    frequency_hz: u32,
    output_path: PathBuf,
    duration_secs: u32,
}

impl PerfRecordSpec {
    /// Construct and validate a `perf record` sampling specification.
    pub fn new(
        pid: u32,
        frequency_hz: u32,
        output_path: impl Into<PathBuf>,
        duration_secs: u32,
    ) -> Result<Self, SoldrError> {
        if pid == 0 || i32::try_from(pid).is_err() {
            return Err(SoldrError::CommandFailed {
                message: format!("perf record: invalid pid {pid} (must be 1..=i32::MAX)"),
            });
        }
        if frequency_hz == 0 {
            return Err(SoldrError::CommandFailed {
                message: "perf record: sampling frequency must be positive".to_owned(),
            });
        }
        if duration_secs == 0 {
            return Err(SoldrError::CommandFailed {
                message: "perf record: sampling duration must be positive".to_owned(),
            });
        }
        let output_path = output_path.into();
        validate_path("perf record output path", &output_path)?;
        Ok(Self {
            pid,
            frequency_hz,
            output_path,
            duration_secs,
        })
    }

    #[must_use]
    pub const fn pid(&self) -> u32 {
        self.pid
    }

    #[must_use]
    pub const fn frequency_hz(&self) -> u32 {
        self.frequency_hz
    }

    #[must_use]
    pub fn output_path(&self) -> &Path {
        &self.output_path
    }

    #[must_use]
    pub const fn duration_secs(&self) -> u32 {
        self.duration_secs
    }
}

/// Validated specification for `perf script -i <input_path>`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PerfScriptSpec {
    input_path: PathBuf,
}

impl PerfScriptSpec {
    /// Construct and validate a `perf script` specification.
    pub fn new(input_path: impl Into<PathBuf>) -> Result<Self, SoldrError> {
        let input_path = input_path.into();
        validate_path("perf script input path", &input_path)?;
        Ok(Self { input_path })
    }

    #[must_use]
    pub fn input_path(&self) -> &Path {
        &self.input_path
    }
}

pub(super) enum PerfRequest<'a> {
    RecordPid(&'a PerfRecordSpec),
    ScriptInput(&'a PerfScriptSpec),
}

pub(super) struct PerfManifest {
    perf_bin: PathBuf,
    deadline: Duration,
}

impl PerfManifest {
    pub(super) fn new(perf_bin: PathBuf, deadline: Duration) -> Self {
        Self { perf_bin, deadline }
    }
}

impl ToolManifest for PerfManifest {
    type Request<'a> = PerfRequest<'a>;

    fn deadline(&self) -> Duration {
        self.deadline
    }

    fn context(&self) -> &'static str {
        "perf command"
    }

    fn render(&self, request: PerfRequest<'_>) -> Command {
        let mut cmd = ManagedCommand::new(&self.perf_bin, ChildEnvPolicy::Probe).into_command();
        match request {
            PerfRequest::RecordPid(spec) => {
                cmd.args([
                    "record",
                    "-F",
                    &spec.frequency_hz().to_string(),
                    "-g",
                    "-p",
                    &spec.pid().to_string(),
                    "-o",
                ])
                .arg(spec.output_path())
                .args(["--", "sleep", &spec.duration_secs().to_string()]);
            }
            PerfRequest::ScriptInput(spec) => {
                cmd.args(["script", "-i"]).arg(spec.input_path());
            }
        }
        cmd
    }
}

pub(super) fn validate_path(label: &'static str, path: &Path) -> Result<(), SoldrError> {
    let raw = path.as_os_str();
    if raw.is_empty() {
        return Err(SoldrError::CommandFailed {
            message: format!("{label} must not be empty"),
        });
    }
    if raw.to_string_lossy().contains('\0') {
        return Err(SoldrError::CommandFailed {
            message: format!("{label} must not contain NUL bytes"),
        });
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use std::ffi::OsStr;

    use super::*;

    fn args_of(cmd: &Command) -> Vec<String> {
        cmd.get_args()
            .map(|a| a.to_string_lossy().into_owned())
            .collect()
    }

    #[test]
    fn golden_render_record_pid_and_script_input() {
        let manifest = PerfManifest::new(PathBuf::from("/usr/bin/perf"), Duration::from_secs(5));
        let record_spec = PerfRecordSpec::new(4242, 99, "/tmp/my dir/on-cpu.perf.data", 1)
            .expect("valid record spec");
        let record_cmd = manifest.render(PerfRequest::RecordPid(&record_spec));
        assert_eq!(record_cmd.get_program(), OsStr::new("/usr/bin/perf"));
        assert_eq!(
            args_of(&record_cmd),
            vec![
                "record",
                "-F",
                "99",
                "-g",
                "-p",
                "4242",
                "-o",
                "/tmp/my dir/on-cpu.perf.data",
                "--",
                "sleep",
                "1",
            ]
        );

        let script_spec =
            PerfScriptSpec::new("/tmp/my dir/-leading-dash.perf.data").expect("valid script spec");
        let script_cmd = manifest.render(PerfRequest::ScriptInput(&script_spec));
        assert_eq!(script_cmd.get_program(), OsStr::new("/usr/bin/perf"));
        assert_eq!(
            args_of(&script_cmd),
            vec!["script", "-i", "/tmp/my dir/-leading-dash.perf.data"]
        );
    }

    #[test]
    fn specs_reject_invalid_pids_zeros_empty_paths_and_nul_bytes() {
        assert!(PerfRecordSpec::new(0, 99, "/tmp/a.data", 1).is_err());
        assert!(PerfRecordSpec::new(u32::MAX, 99, "/tmp/a.data", 1).is_err());
        assert!(PerfRecordSpec::new(10, 0, "/tmp/a.data", 1).is_err());
        assert!(PerfRecordSpec::new(10, 99, "/tmp/a.data", 0).is_err());
        assert!(PerfRecordSpec::new(10, 99, "", 1).is_err());
        assert!(PerfRecordSpec::new(10, 99, "/tmp/bad\0.data", 1).is_err());
        assert!(PerfScriptSpec::new("").is_err());
        assert!(PerfScriptSpec::new("/tmp/bad\0.data").is_err());
    }
}
