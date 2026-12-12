//! soldr#4308: `rustup component add` / `target add`, made aware of the
//! read-only `SOLDR_TOOLCHAIN_LOWER`. A provided toolchain is never mutated.

use std::path::{Path, PathBuf};

use crate::apply_implicit_toolchain_homes;
use crate::core::{suppress_windows_console_window, SoldrError};
use crate::rustup_binary;
use crate::toolchain::run_toolchain_command;

/// soldr#4308: the stamped `channel` toolchain in `SOLDR_TOOLCHAIN_LOWER`.
pub(crate) fn lower_toolchain_dir(channel: &str) -> Option<PathBuf> {
    let lower = crate::core::toolchain_lower()?;
    crate::core::scope::lower_toolchain_dir_in(&lower, channel, crate::pyo3_detect::host_triple())
}

/// Dylint launches Rustup against the effective home, so make its stamped
/// nightly visible there before checking readiness or resolving its compiler.
pub(crate) fn install_dylint_toolchain(channel: &str) -> Result<i32, SoldrError> {
    if let Some(lower) = lower_toolchain_dir(channel) {
        let home = crate::dylint_rustup_home::dylint_rustup_home()?;
        link_lower_into_rustup_home(&home, &lower)?;
    }
    crate::toolchain::rustup_toolchain_install_with_profile(channel, Some("minimal"))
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

fn effective_rustup_home_for_lower() -> Option<PathBuf> {
    if let Some(explicit) = crate::core::toolchain_homes::ToolchainEnv::from_process()
        .rustup_home
        .filter(|value| !value.is_empty())
    {
        return Some(PathBuf::from(explicit));
    }
    if crate::core::current_scope().is_some() {
        if let Ok(paths) = crate::core::SoldrPaths::new() {
            return Some(crate::fetch::managed_rustup_home(&paths));
        }
    }
    crate::toolchain::effective_rustup_home()
}

pub(crate) fn rustup_component_add(channel: &str, component: &str) -> Result<i32, SoldrError> {
    let home = effective_rustup_home_for_lower();
    rustup_component_add_at(home.as_deref(), channel, component)
}

/// Like [`rustup_component_add`], pinned to the exact Dylint `home` whose
/// toolchain directory [`crate::dylint_toolchain_readiness`] probes (soldr#4687).
pub(crate) fn rustup_component_add_for_dylint(
    home: &Path,
    channel: &str,
    component: &str,
) -> Result<i32, SoldrError> {
    rustup_component_add_at(Some(home), channel, component)
}

/// Remove a component from the writable Dylint toolchain in `home` before
/// re-adding it to repair a poisoned `lib/rustlib/components` claim (soldr#4687).
pub(crate) fn rustup_component_remove_for_dylint(
    home: &Path,
    channel: &str,
    component: &str,
) -> Result<i32, SoldrError> {
    crate::core::forbid_toolchain_install_tripwire(&format!(
        "rustup component remove {component} --toolchain {channel}"
    ))?;
    let mut command = build_rustup_component_command(Some(home), "remove", channel, component);
    let status = crate::toolchain_funnel::run_mutation(
        &mut command,
        &format!("rustup component remove {component} --toolchain {channel}"),
    )?;
    Ok(status.code().unwrap_or(1))
}

fn build_rustup_component_command(
    home: Option<&Path>,
    verb: &str,
    channel: &str,
    component: &str,
) -> std::process::Command {
    let mut command = std::process::Command::new(rustup_binary());
    command.args(["component", verb, "--toolchain", channel, component]);
    apply_implicit_toolchain_homes(&mut command);
    if let Some(home) = home {
        command.env(crate::core::RUSTUP_HOME_ENV_VAR, home);
    }
    suppress_windows_console_window(&mut command);
    command
}

fn rustup_component_add_at(
    home: Option<&Path>,
    channel: &str,
    component: &str,
) -> Result<i32, SoldrError> {
    let use_lower = lower_toolchain_dir(channel).filter(|lower_dir| {
        !home.is_some_and(|h| home_has_distinct_toolchain(h, channel, lower_dir))
    });
    if use_lower.is_some() {
        let host = crate::pyo3_detect::host_triple();
        if let Some(result) =
            lower_toolchain_add(channel, &format!("component {component}"), |dir| {
                crate::core::scope::lower_toolchain_has_component(dir, host, component)
            })
        {
            return result;
        }
    }
    crate::core::forbid_toolchain_install_tripwire(&format!(
        "rustup component add {component} --toolchain {channel}"
    ))?;
    let mut command = build_rustup_component_command(home, "add", channel, component);
    let status = crate::toolchain_funnel::run_mutation(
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
    let home = effective_rustup_home_for_lower();
    rustup_targets_add_at(
        home.as_deref(),
        channel,
        targets,
        crate::core::scope::lower_toolchain_has_target,
    )
}

/// Like [`rustup_targets_add`], pinned to the exact Dylint `home` whose
/// toolchain directory [`crate::dylint_target`] probes (soldr#4612).
///
/// Only short-circuits against `SOLDR_TOOLCHAIN_LOWER` when `home`'s ready
/// toolchain actually resolves to that lower (so a separate writable toolchain
/// in `home` still receives the target install), and checks for a real
/// `libcore-*.rlib` rather than an empty target directory.
pub(crate) fn rustup_targets_add_for_dylint(
    home: &Path,
    channel: &str,
    targets: &[String],
) -> Result<i32, SoldrError> {
    rustup_targets_add_at(
        Some(home),
        channel,
        targets,
        crate::dylint_target::target_std_installed,
    )
}

fn same_canonical_dir(a: &Path, b: &Path) -> bool {
    match (std::fs::canonicalize(a), std::fs::canonicalize(b)) {
        (Ok(ca), Ok(cb)) => ca == cb,
        _ => a == b,
    }
}

fn home_has_distinct_toolchain(home: &Path, channel: &str, lower_dir: &Path) -> bool {
    match crate::dylint_toolchain_readiness::dylint_toolchain_readiness_at(home, channel) {
        crate::dylint_toolchain_readiness::DylintToolchainReadiness::Ready {
            directory, ..
        } => !same_canonical_dir(&directory, lower_dir),
        _ => false,
    }
}

fn build_rustup_targets_add_command(
    home: Option<&Path>,
    channel: &str,
    targets: &[String],
) -> std::process::Command {
    let mut command = std::process::Command::new(rustup_binary());
    command.args(["target", "add", "--toolchain", channel]);
    command.args(targets);
    apply_implicit_toolchain_homes(&mut command);
    if let Some(home) = home {
        command.env(crate::core::RUSTUP_HOME_ENV_VAR, home);
    }
    suppress_windows_console_window(&mut command);
    command
}

fn rustup_targets_add_at(
    home: Option<&Path>,
    channel: &str,
    targets: &[String],
    lower_has_target: impl Fn(&Path, &str) -> bool,
) -> Result<i32, SoldrError> {
    if targets.is_empty() {
        return Ok(0);
    }
    let use_lower = lower_toolchain_dir(channel).filter(|lower_dir| {
        !home.is_some_and(|h| home_has_distinct_toolchain(h, channel, lower_dir))
    });
    if use_lower.is_some() {
        for target in targets {
            if let Some(result) = lower_toolchain_add(channel, &format!("target {target}"), |dir| {
                lower_has_target(dir, target)
            }) {
                let code = result?;
                if code != 0 {
                    return Ok(code);
                }
            }
        }
        return Ok(0);
    }
    let joined = targets.join(" ");
    crate::core::forbid_toolchain_install_tripwire(&format!(
        "rustup target add {joined} --toolchain {channel}"
    ))?;
    let mut command = build_rustup_targets_add_command(home, channel, targets);
    let status = crate::toolchain_funnel::run_mutation(
        &mut command,
        &format!("rustup target add {joined} --toolchain {channel}"),
    )?;
    Ok(status.code().unwrap_or(1))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn write_stub_toolchain(dir: &Path) {
        std::fs::create_dir_all(dir.join("bin")).unwrap();
        std::fs::create_dir_all(dir.join("lib/rustlib")).unwrap();
        std::fs::write(dir.join("lib/rustlib/multirust-channel-manifest.toml"), "").unwrap();
        std::fs::write(
            dir.join("bin")
                .join(crate::platform::executable::name::native("rustc")),
            "",
        )
        .unwrap();
    }

    #[test]
    fn build_rustup_component_command_pins_explicit_rustup_home() {
        let home = Path::new("/tmp/soldr-test-rustup-overlay");
        let cmd =
            build_rustup_component_command(Some(home), "add", "nightly-2026-08-15", "rustc-dev");
        let rustup_home = cmd
            .get_envs()
            .find(|(k, _)| k.eq_ignore_ascii_case(crate::core::RUSTUP_HOME_ENV_VAR))
            .and_then(|(_, v)| v);
        assert_eq!(rustup_home, Some(home.as_os_str()));
        let args: Vec<_> = cmd.get_args().collect();
        assert_eq!(
            args,
            [
                "component",
                "add",
                "--toolchain",
                "nightly-2026-08-15",
                "rustc-dev"
            ]
        );
    }

    #[test]
    fn build_rustup_targets_add_command_pins_explicit_rustup_home() {
        let home = Path::new("/tmp/soldr-test-rustup-overlay");
        let cmd = build_rustup_targets_add_command(
            Some(home),
            "nightly-2026-08-15",
            &["x86_64-apple-darwin".to_string()],
        );
        let rustup_home = cmd
            .get_envs()
            .find(|(k, _)| k.eq_ignore_ascii_case(crate::core::RUSTUP_HOME_ENV_VAR))
            .and_then(|(_, v)| v);
        assert_eq!(rustup_home, Some(home.as_os_str()));
    }

    #[test]
    fn home_has_distinct_toolchain_distinguishes_overlay_copy_from_lower_link() {
        let root = kernal_api::fs::TemporaryDirectory::new().unwrap();
        let channel = "nightly-2026-08-15";
        let lower_dir = root.path().join("lower/toolchains").join(channel);
        write_stub_toolchain(&lower_dir);

        // Separate directory in home: distinct from lower_dir.
        let copy_home = root.path().join("copy-home");
        write_stub_toolchain(&copy_home.join("toolchains").join(channel));
        assert!(home_has_distinct_toolchain(&copy_home, channel, &lower_dir));

        // Linked to lower_dir: same canonical directory, not distinct.
        let linked_home = root.path().join("linked-home");
        link_lower_into_rustup_home(&linked_home, &lower_dir).unwrap();
        assert!(!home_has_distinct_toolchain(
            &linked_home,
            channel,
            &lower_dir
        ));
    }
}
