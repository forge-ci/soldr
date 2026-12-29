//! Thread dump on Nextest's SIGTERM: gdb when available, `/proc` otherwise.

use crate::memory::is_linux;
use crate::write_stderr;
use soldr_core::core::tools::gdb::{GdbBatchBacktraceSpec, GdbTool};
use std::path::{Path, PathBuf};
use std::process::Stdio;
use std::time::Duration;

const DIAGNOSTIC_TIMEOUT: Duration = Duration::from_secs(12);

fn which(program: &str) -> Option<PathBuf> {
    std::env::split_paths(&soldr_core::core::EnvKey::Path.get_os()?)
        .map(|dir| dir.join(program))
        .find(|candidate| candidate.is_file())
}

fn proc_thread_dump(pid: u32) {
    let task_root = PathBuf::from(format!("/proc/{pid}/task"));
    let Ok(entries) = std::fs::read_dir(&task_root) else {
        write_stderr(&format!(
            "nextest timeout: /proc thread state unavailable for pid {pid}\n"
        ));
        return;
    };
    let mut tasks: Vec<(u64, PathBuf)> = entries
        .flatten()
        .filter_map(|entry| Some((entry.file_name().to_str()?.parse().ok()?, entry.path())))
        .collect();
    tasks.sort();
    for (tid, task) in tasks {
        write_stderr(&format!("\n--- thread {tid} ---\n"));
        for name in ["comm", "wchan", "stack"] {
            let value = match std::fs::read(task.join(name)) {
                Ok(bytes) => String::from_utf8_lossy(&bytes).into_owned(),
                Err(error) => format!("<unavailable: {error}>\n"),
            };
            write_stderr(&format!("{name}:\n{value}"));
        }
        let Ok(status) = std::fs::read(Path::new(&task).join("status")) else {
            continue;
        };
        let selected: Vec<&str> = std::str::from_utf8(&status)
            .unwrap_or("")
            .lines()
            .filter(|line| {
                ["Name:", "State:", "Tgid:", "Pid:", "PPid:"]
                    .iter()
                    .any(|prefix| line.starts_with(prefix))
            })
            .collect();
        write_stderr(&format!("status:\n{}\n", selected.join("\n")));
    }
}

#[derive(Debug)]
enum GdbDumpError {
    Setup(soldr_core::core::SoldrError),
    Pid(soldr_core::core::SoldrError),
    Spawn(std::io::Error),
    Exited(Option<i32>),
    TimedOut(Duration),
    Wait(std::io::Error),
}

impl std::fmt::Display for GdbDumpError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Setup(error) => writeln!(
                f,
                "nextest timeout: gdb setup failed ({error}); using /proc fallback"
            ),
            Self::Pid(error) => writeln!(
                f,
                "nextest timeout: gdb pid validation failed ({error}); using /proc fallback"
            ),
            Self::Spawn(error) | Self::Wait(error) => {
                writeln!(
                    f,
                    "nextest timeout: gdb failed ({error}); using /proc fallback"
                )
            }
            Self::Exited(code) => writeln!(
                f,
                "nextest timeout: gdb exited {}; using /proc fallback",
                code.unwrap_or(-1)
            ),
            Self::TimedOut(timeout) => writeln!(
                f,
                "nextest timeout: gdb failed (timed out after {} seconds); using /proc fallback",
                timeout.as_secs()
            ),
        }
    }
}

fn gdb_dump(debugger: &Path, pid: u32) -> Result<(), GdbDumpError> {
    let tool = GdbTool::new(debugger).map_err(GdbDumpError::Setup)?;
    let spec = GdbBatchBacktraceSpec::new(pid).map_err(GdbDumpError::Pid)?;
    let mut command = tool.plan_batch_backtrace_all(spec);
    command
        .stdin(Stdio::null())
        .stdout(Stdio::from(std::io::stderr()))
        .stderr(Stdio::from(std::io::stderr()));
    let mut child = soldr_platform::wait::spawn_owned(&mut command).map_err(GdbDumpError::Spawn)?;
    match soldr_platform::wait::try_wait_for(&mut child, DIAGNOSTIC_TIMEOUT) {
        Ok(Some(status)) if status.success() => Ok(()),
        Ok(Some(status)) => Err(GdbDumpError::Exited(status.code())),
        Ok(None) => {
            let _ = soldr_platform::process::terminate::terminate_tree(&mut child);
            if let Err(err) =
                soldr_platform::wait::wait_for(&mut child, soldr_platform::wait::PROBE)
            {
                eprintln!("soldr-nextest-wrapper: gdb reap after timeout failed: {err}");
            }
            Err(GdbDumpError::TimedOut(DIAGNOSTIC_TIMEOUT))
        }
        Err(error) => Err(GdbDumpError::Wait(error)),
    }
}

/// Dump userspace stacks when possible, then fall back to thread state.
pub fn dump_threads(pid: u32) {
    write_stderr(&format!(
        "\n=== nextest timeout: thread dump for pid {pid} ===\n"
    ));
    let debugger = soldr_core::core::EnvKey::SoldrNextestDisableDebugger
        .get_os()
        .filter(|value| !value.is_empty())
        .map_or_else(|| which("gdb"), |_| None);
    if let Some(debugger) = debugger.filter(|_| is_linux()) {
        match gdb_dump(&debugger, pid) {
            Ok(()) => {
                write_stderr("=== nextest timeout: debugger thread dump complete ===\n");
                return;
            }
            Err(error) => write_stderr(&error.to_string()),
        }
    }
    if is_linux() {
        proc_thread_dump(pid);
    } else {
        write_stderr("nextest timeout: no platform thread dumper is available\n");
    }
    write_stderr("=== nextest timeout: thread dump complete ===\n");
}
