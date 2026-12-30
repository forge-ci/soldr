//! GNU `gdb` batch thread-dump invocation manifest (`soldr#5722`).
//!
//! All `gdb` flags and `-ex` commands live strictly inside this manifest.
//! `render` is pure and side-effect-free.

use std::path::Path;
use std::process::Command;
use std::time::Duration;

use crate::core::tools::ToolManifest;
use crate::core::{ChildEnvPolicy, ManagedCommand, NormalizedPath, SoldrError};

/// Validated specification for a non-interactive batch full backtrace across
/// all threads of a live PID (`gdb --quiet --batch --nx ... -p <pid>`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct GdbBatchBacktraceSpec {
    pid: u32,
}

impl GdbBatchBacktraceSpec {
    /// Construct and validate a target PID (`1..=i32::MAX`).
    pub fn new(pid: u32) -> Result<Self, SoldrError> {
        if pid == 0 || i32::try_from(pid).is_err() {
            return Err(SoldrError::CommandFailed {
                message: format!("gdb batch backtrace: invalid pid {pid} (must be 1..=i32::MAX)"),
            });
        }
        Ok(Self { pid })
    }

    #[must_use]
    pub const fn pid(self) -> u32 {
        self.pid
    }
}

pub(super) enum GdbRequest {
    BatchBacktraceAll(GdbBatchBacktraceSpec),
}

pub(super) struct GdbManifest {
    gdb_bin: NormalizedPath,
    deadline: Duration,
}

impl GdbManifest {
    pub(super) fn new(gdb_bin: NormalizedPath, deadline: Duration) -> Self {
        Self { gdb_bin, deadline }
    }
}

impl ToolManifest for GdbManifest {
    type Request<'a> = GdbRequest;

    fn deadline(&self) -> Duration {
        self.deadline
    }

    fn context(&self) -> &'static str {
        "gdb batch backtrace"
    }

    fn render(&self, request: GdbRequest) -> Command {
        let mut cmd =
            ManagedCommand::new(self.gdb_bin.as_path(), ChildEnvPolicy::Probe).into_command();
        match request {
            GdbRequest::BatchBacktraceAll(spec) => {
                cmd.args([
                    "--quiet",
                    "--batch",
                    "--nx",
                    "-ex",
                    "set pagination off",
                    "-ex",
                    "thread apply all backtrace full",
                    "-p",
                    &spec.pid().to_string(),
                ]);
            }
        }
        cmd
    }
}

pub(super) fn validate_binary_path(path: &Path) -> Result<(), SoldrError> {
    let raw = path.as_os_str();
    if raw.is_empty() {
        return Err(SoldrError::CommandFailed {
            message: "gdb binary path must not be empty".to_owned(),
        });
    }
    if raw.to_string_lossy().contains('\0') {
        return Err(SoldrError::CommandFailed {
            message: "gdb binary path must not contain NUL bytes".to_owned(),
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
    fn golden_render_batch_backtrace_all() {
        let manifest = GdbManifest::new(
            NormalizedPath::new("/opt/debug tools/gdb"),
            Duration::from_secs(12),
        );
        let spec = GdbBatchBacktraceSpec::new(7777).expect("valid pid");
        let cmd = manifest.render(GdbRequest::BatchBacktraceAll(spec));
        assert_eq!(cmd.get_program(), OsStr::new("/opt/debug tools/gdb"));
        assert_eq!(
            args_of(&cmd),
            vec![
                "--quiet",
                "--batch",
                "--nx",
                "-ex",
                "set pagination off",
                "-ex",
                "thread apply all backtrace full",
                "-p",
                "7777",
            ]
        );
    }

    #[test]
    fn rejects_invalid_pids_and_binary_paths() {
        assert!(GdbBatchBacktraceSpec::new(0).is_err());
        assert!(GdbBatchBacktraceSpec::new(u32::MAX).is_err());
        assert!(validate_binary_path(Path::new("")).is_err());
        assert!(validate_binary_path(Path::new("/usr/bin/gdb\0x")).is_err());
    }
}
