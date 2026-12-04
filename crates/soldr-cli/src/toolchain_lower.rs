//! soldr#4308: `rustup component add` / `target add`, made aware of the
//! read-only `SOLDR_TOOLCHAIN_LOWER`. A provided toolchain is never mutated.

use std::path::{Path, PathBuf};

use crate::apply_implicit_toolchain_homes;
use crate::core::{suppress_windows_console_window, SoldrError};
use crate::rustup_binary;
use crate::toolchain::run_toolchain_command;

/// soldr#4308: the stamped `channel` toolchain in `SOLDR_TOOLCHAIN_LOWER`.
fn lower_toolchain_dir(channel: &str) -> Option<PathBuf> {
    let lower = crate::core::toolchain_lower()?;
    crate::core::scope::lower_toolchain_dir_in(&lower, channel, crate::pyo3_detect::host_triple())
}

/// Expose a stamped toolchain through the home the Rustup child actually uses.
/// A runner-provided RUSTUP_HOME can differ from Soldr's scope-local home.
pub(crate) fn expose_lower_toolchain(channel: &str) -> Result<Option<PathBuf>, SoldrError> {
    let Some(lower) = lower_toolchain_dir(channel) else {
        return Ok(None);
    };
    let home = crate::toolchain::effective_rustup_home().ok_or_else(|| {
        SoldrError::Other(format!("could not resolve the Rustup home for {channel}"))
    })?;
    link_lower_into_rustup_home(&home, &lower)?;
    Ok(Some(lower))
}

fn link_lower_into_rustup_home(home: &Path, lower: &Path) -> std::io::Result<()> {
    let name = lower.file_name().ok_or_else(|| {
        std::io::Error::new(
            std::io::ErrorKind::InvalidInput,
            "lower toolchain has no name",
        )
    })?;
    let toolchains = home.join("toolchains");
    let destination = toolchains.join(name);
    if destination.is_dir() {
        return Ok(());
    }
    std::fs::create_dir_all(&toolchains)?;
    let source = std::fs::canonicalize(lower)?;
    match crate::platform::fs::links::create(&source.to_string_lossy(), &destination, true) {
        Err(error) if error.kind() == std::io::ErrorKind::AlreadyExists && destination.is_dir() => {
            Ok(())
        }
        result => result,
    }
}

/// A provided toolchain is never mutated: a present component or target is
/// already installed, a missing one is the typed read-only-lower error.
fn lower_toolchain_add(
    channel: &str,
    what: &str,
    present: impl FnOnce(&std::path::Path) -> bool,
) -> Option<Result<i32, SoldrError>> {
    let dir = lower_toolchain_dir(channel)?;
    if present(&dir) {
        return Some(Ok(0));
    }
    let lower = crate::core::toolchain_lower().unwrap_or_default();
    Some(Err(SoldrError::ToolchainLowerReadOnly(
        crate::core::ReadOnlyLowerError {
            what: what.to_string(),
            channel: channel.to_string(),
            lower: lower.display().to_string(),
        },
    )))
}

pub(crate) fn rustup_component_add(channel: &str, component: &str) -> Result<i32, SoldrError> {
    if let Some(result) = lower_toolchain_add(channel, &format!("component {component}"), |dir| {
        crate::core::scope::lower_toolchain_has_component(dir, component)
    }) {
        return result;
    }
    crate::core::forbid_toolchain_install_tripwire(&format!(
        "rustup component add {component} --toolchain {channel}"
    ))?;
    let mut command = std::process::Command::new(rustup_binary());
    command.args(["component", "add", "--toolchain", channel, component]);
    apply_implicit_toolchain_homes(&mut command);
    suppress_windows_console_window(&mut command);
    let status = run_toolchain_command(
        &mut command,
        &format!("rustup component add {component} --toolchain {channel}"),
    )?;
    Ok(status.code().unwrap_or(1))
}

pub(crate) fn rustup_target_add(channel: &str, target: &str) -> Result<i32, SoldrError> {
    rustup_targets_add(channel, &[target.to_string()])
}

/// Batch one or more `rustup target add --toolchain <channel> <t1> <t2> ...`
/// requests into a single rustup invocation so rustup downloads and unpacks
/// all missing targets concurrently (soldr#4519).
pub(crate) fn rustup_targets_add(channel: &str, targets: &[String]) -> Result<i32, SoldrError> {
    if targets.is_empty() {
        return Ok(0);
    }
    for target in targets {
        if let Some(result) = lower_toolchain_add(channel, &format!("target {target}"), |dir| {
            crate::core::scope::lower_toolchain_has_target(dir, target)
        }) {
            let code = result?;
            if code != 0 {
                return Ok(code);
            }
        }
    }
    if lower_toolchain_dir(channel).is_some() {
        return Ok(0);
    }
    let joined = targets.join(" ");
    crate::core::forbid_toolchain_install_tripwire(&format!(
        "rustup target add {joined} --toolchain {channel}"
    ))?;
    let mut command = std::process::Command::new(rustup_binary());
    command.args(["target", "add", "--toolchain", channel]);
    command.args(targets);
    apply_implicit_toolchain_homes(&mut command);
    suppress_windows_console_window(&mut command);
    let status = run_toolchain_command(
        &mut command,
        &format!("rustup target add {joined} --toolchain {channel}"),
    )?;
    Ok(status.code().unwrap_or(1))
}
