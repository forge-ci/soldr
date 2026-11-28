//! soldr#4308: `rustup component add` / `target add`, made aware of the
//! read-only `SOLDR_TOOLCHAIN_LOWER`. A provided toolchain is never mutated.

use crate::apply_implicit_toolchain_homes;
use crate::core::{suppress_windows_console_window, SoldrError};
use crate::rustup_binary;
use crate::toolchain::run_toolchain_command;

/// soldr#4308: the stamped `channel` toolchain in `SOLDR_TOOLCHAIN_LOWER`.
pub(crate) fn lower_toolchain_dir(channel: &str) -> Option<std::path::PathBuf> {
    let lower = crate::core::toolchain_lower()?;
    crate::core::scope::lower_toolchain_dir_in(&lower, channel, crate::pyo3_detect::host_triple())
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
    Some(Err(SoldrError::Other(
        crate::core::ReadOnlyLowerError {
            what: what.to_string(),
            channel: channel.to_string(),
            lower: lower.display().to_string(),
        }
        .to_string(),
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
    if let Some(result) = lower_toolchain_add(channel, &format!("target {target}"), |dir| {
        crate::core::scope::lower_toolchain_has_target(dir, target)
    }) {
        return result;
    }
    crate::core::forbid_toolchain_install_tripwire(&format!(
        "rustup target add {target} --toolchain {channel}"
    ))?;
    let mut command = std::process::Command::new(rustup_binary());
    command.args(["target", "add", "--toolchain", channel, target]);
    apply_implicit_toolchain_homes(&mut command);
    suppress_windows_console_window(&mut command);
    let status = run_toolchain_command(
        &mut command,
        &format!("rustup target add {target} --toolchain {channel}"),
    )?;
    Ok(status.code().unwrap_or(1))
}
