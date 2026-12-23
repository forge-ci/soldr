//! Execute planned external lint tools and retain the end of their stderr.

use crate::core::{CommandEnvExt as _, EnvKey, SoldrError};
use crate::lint_steps::ExtraCommand;
use crate::platform::wait::{output_for_observed_with_stdin, WHOLE_COMMAND};
use std::fs::File;
use std::io::{self, Write as _};
use std::process::{Command, ExitStatus};
use std::sync::Arc;

const STDERR_TAIL_BYTES: usize = 8 * 1024;

#[derive(Default)]
struct OutputState {
    saw_output: bool,
    stderr_tail: Vec<u8>,
}

fn run_attempt(
    command: &mut Command,
    log: Option<&Arc<crate::platform::sync::Mutex<File>>>,
) -> io::Result<(ExitStatus, OutputState)> {
    let output = Arc::new(crate::platform::sync::Mutex::new(OutputState::default()));
    let observed = Arc::clone(&output);
    let log = log.cloned();
    let result = output_for_observed_with_stdin(command, WHOLE_COMMAND, move |stderr, bytes| {
        {
            let mut state = observed.lock();
            state.saw_output |= !bytes.is_empty();
            if stderr {
                state.stderr_tail.extend_from_slice(bytes);
                let excess = state.stderr_tail.len().saturating_sub(STDERR_TAIL_BYTES);
                state.stderr_tail.drain(..excess);
            }
        }
        if let Some(log) = &log {
            log.lock().write_all(bytes)
        } else if stderr {
            io::stderr().write_all(bytes)
        } else {
            let mut stdout = io::stdout().lock();
            stdout.write_all(bytes)?;
            stdout.flush()
        }
    })?;
    let state = std::mem::take(&mut *output.lock());
    Ok((result.status, state))
}

fn via_uv_tool(extra: &ExtraCommand) -> bool {
    match extra.program.file_stem().and_then(|name| name.to_str()) {
        Some("uvx") => true,
        Some("uv") => extra.args.windows(2).any(|pair| pair == ["tool", "run"]),
        _ => false,
    }
}

pub(crate) fn run(
    extra: &ExtraCommand,
    mut command: Command,
    log: Option<File>,
) -> Result<i32, SoldrError> {
    let _capacity = crate::lint_steps::acquire_external_lint_capacity(crate::core::flag(
        crate::core::lint_priority::ENV,
    ))?;
    crate::lint_steps::mark_resident_child(&mut command, _capacity.as_ref());
    let log = log.map(|file| Arc::new(crate::platform::sync::Mutex::new(file)));
    let write_diagnostic = |line: &str| -> io::Result<()> {
        if let Some(log) = &log {
            writeln!(log.lock(), "{line}")
        } else {
            writeln!(io::stderr(), "{line}")
        }
    };
    let attempt = |command: &mut Command| {
        run_attempt(command, log.as_ref()).map_err(|error| {
            SoldrError::Other(format!(
                "lint: failed to run step `{}`: {error}",
                extra.label
            ))
        })
    };

    let (mut status, mut output) = attempt(&mut command)?;
    // Real lint findings can be on stdout. Retry only an unexplained exit 1
    // from uv, and never modify or delete entries in the caller's cache.
    if status.code() == Some(1) && !output.saw_output && via_uv_tool(extra) {
        write_diagnostic(&format!(
            "soldr lint: step `{}` failed (exit code 1; no stderr or stdout); retrying once with a fresh uv cache",
            extra.label
        ))?;
        let cache = kernal_api::fs::TemporaryDirectory::in_directory(
            crate::core::ensure_temp_root(),
            "lint-uv-",
        )
        .map_err(|error| {
            SoldrError::Other(format!(
                "lint: step `{}`: could not create a fresh uv cache: {error}",
                extra.label
            ))
        })?;
        command.env_key(EnvKey::UvCacheDir, cache.path());
        (status, output) = attempt(&mut command)?;
    }
    if !status.success() {
        let reason = status
            .code()
            .map_or_else(|| status.to_string(), |code| format!("exit code {code}"));
        let stderr = String::from_utf8_lossy(&output.stderr_tail);
        let detail = if stderr.is_empty() {
            "stderr was empty".to_owned()
        } else {
            format!("stderr tail:\n{}", stderr.trim_end())
        };
        write_diagnostic(&format!(
            "soldr lint: step `{}` failed ({reason}); {detail}",
            extra.label
        ))?;
        crate::exit_guard::mark_spoke();
    }
    Ok(status.code().unwrap_or(1))
}
