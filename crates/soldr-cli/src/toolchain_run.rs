//! Keep explicit Rustup runs from resolving subprocesses to an ambient toolchain.

use crate::core::CommandEnvExt as _;
use std::path::{Path, PathBuf};
use std::process::Command;

use crate::core::{
    command_output_with_timeout, run_installer_command_output, InstallerWatchdogConfig, SoldrError,
};

pub(crate) fn prepare_path(command: &mut Command, args: &[String]) -> Result<(), SoldrError> {
    let Some((channel, install)) = explicit_run(args) else {
        return Ok(());
    };
    let mut bin = selected_bin(command, channel);
    if bin.is_none() && install {
        let description = format!("rustup run --install {channel}");
        crate::core::forbid_toolchain_install_tripwire(&description)?;
        let Ok(selector) = crate::core::tools::rustup::ToolchainSelector::parse(channel) else {
            return Ok(());
        };
        // Use Rustup's run-specific installer so a transient lookup failure
        // does not turn --install into a request to update an installed channel.
        let mut installer = scoped_manager(
            command,
            crate::core::tools::rustup::Request::RunInstallRustcVersion {
                toolchain: selector,
            },
        );
        // soldr#4836: under the lock of the home this install writes to.
        let home = crate::toolchain_funnel::command_home(&installer);
        let output =
            crate::toolchain_funnel::with_command_home_lock(home, &description, |guard| {
                installer.env_key(crate::core::EnvKey::RustupHome, guard.home());
                run_installer_command_output(
                    &mut installer,
                    &description,
                    "manager-install",
                    InstallerWatchdogConfig::from_env(
                        crate::toolchain::TOOLCHAIN_COMMAND_TIMEOUT_ENV_VAR,
                    ),
                )
            })?;
        if !output.status.success() {
            return Err(SoldrError::Other(format!(
                "{description} failed ({}): {}",
                output.status,
                String::from_utf8_lossy(&output.stderr).trim()
            )));
        }
        bin = selected_bin(command, channel);
    }
    if let Some(bin) = bin {
        prepend_bin(command, &bin)?;
    }
    // If the toolchain could not be resolved, let Rustup report its own error.
    Ok(())
}

fn explicit_run(args: &[String]) -> Option<(&str, bool)> {
    let mut args = args
        .iter()
        .map(String::as_str)
        .skip_while(|arg| {
            arg.starts_with('+') || matches!(*arg, "-v" | "--verbose" | "-q" | "--quiet")
        })
        .peekable();
    if args.next() != Some("run") {
        return None;
    }
    let mut install = args.next_if_eq(&"--install").is_some();
    let channel = args.next()?;
    if channel.starts_with('-') {
        return None;
    }
    install |= args.next_if_eq(&"--install").is_some();
    args.next_if_eq(&"--");
    let command = args.next()?;
    (!matches!(command, "-h" | "--help")).then_some((channel, install))
}

fn selected_bin(command: &Command, channel: &str) -> Option<PathBuf> {
    let selector = crate::core::tools::rustup::ToolchainSelector::parse(channel).ok()?;
    let mut probe = scoped_manager(
        command,
        crate::core::tools::rustup::Request::Which {
            tool: crate::core::tools::rustup::ToolchainTool::RUSTC,
            toolchain: Some(selector),
        },
    );
    let output = command_output_with_timeout(&mut probe, "rustup run toolchain lookup").ok()?;
    if !output.status.success() {
        return None;
    }
    let compiler = PathBuf::from(String::from_utf8_lossy(&output.stdout).trim());
    if !compiler.is_absolute() {
        return None;
    }
    compiler.parent().map(Path::to_path_buf)
}

fn scoped_manager(command: &Command, request: crate::core::tools::rustup::Request<'_>) -> Command {
    let program = Path::new(command.get_program());
    let mut manager = crate::core::tools::rustup::Rustup::new(program).render_request(request);
    crate::core::env::copy_command_env(command, &mut manager);
    manager
}

fn prepend_bin(command: &mut Command, bin: &Path) -> Result<(), SoldrError> {
    let cargo_home = command
        .get_envs()
        .find_map(|(name, value)| {
            name.eq_ignore_ascii_case("CARGO_HOME")
                .then(|| value.filter(|path| !path.is_empty()).map(PathBuf::from))
                .flatten()
        })
        .or_else(crate::core::resolve_cargo_home);
    // Rustup adds Cargo's bin to PATH when it is absent. Add it behind the
    // toolchain ourselves so even an isolated CARGO_HOME cannot shadow it.
    let path = crate::core::EnvKey::Path.get_os().unwrap_or_default();
    let cargo_bin = cargo_home
        .and_then(|home| std::path::absolute(home).ok())
        .map(|home| home.join("bin"))
        .filter(|cargo_bin| !std::env::split_paths(&path).any(|old| &old == cargo_bin));
    let old_paths = std::env::split_paths(&path).filter(|path| path != bin);
    let paths = std::iter::once(bin.to_path_buf())
        .chain(cargo_bin.iter().cloned())
        .chain(old_paths);
    let path = std::env::join_paths(paths)
        .map_err(|error| SoldrError::Other(format!("could not set rustup run PATH: {error}")))?;
    command.env_key(crate::core::EnvKey::Path, path);
    Ok(())
}

/// Run rust-analyzer itself as a direct rustup-managed LSP passthrough.
/// When caching is enabled, soldr does not wrap the long-lived language
/// server binary. Instead it gives rust-analyzer a scoped child environment
/// so any bare `cargo` / `rustc` / `rustfmt` / `clippy-driver` process it
/// spawns can re-enter Soldr and use the normal zccache cargo front door.
pub(crate) fn run_rust_analyzer(args: &[String], cache_enabled: bool) -> Result<i32, SoldrError> {
    let binary = crate::binaries::resolve_toolchain_binary("rust-analyzer")?;
    let mut command = crate::core::tools::passthrough::PassthroughCommand::from_program(
        crate::core::tools::passthrough::PassthroughKind::ToolchainTrampoline,
        &binary,
    )?
    .render_strings(crate::core::ChildEnvPolicy::Passthrough, args);
    crate::binaries::apply_resolved_toolchain_homes(&mut command, &binary);
    command.env_key(
        crate::core::EnvKey::SoldrCacheEnabled,
        crate::cache_lib::cache_enabled_env_value(cache_enabled),
    );

    let _shim_guard = if cache_enabled {
        crate::toolchain::apply_zccache_child_env(&mut command)?;
        crate::toolchain::maybe_apply_child_shim_dir(&mut command, "rust-analyzer")
    } else {
        None
    };

    let status =
        crate::toolchain::run_toolchain_command(&mut command, "rust-analyzer passthrough")?;
    Ok(status.code().unwrap_or(1))
}
