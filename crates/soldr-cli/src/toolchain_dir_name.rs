//! Installed-directory spelling of `RUSTUP_TOOLCHAIN` (soldr#3394).
//!
//! rustup's own proxies expand a short channel such as `nightly-2026-05-28`
//! to the installed `nightly-2026-05-28-x86_64-unknown-linux-gnu`, but tools
//! that read the variable literally (the Dylint driver builds its sysroot as
//! `$RUSTUP_HOME/toolchains/$RUSTUP_TOOLCHAIN`) do not. Whenever a child
//! command carries an explicit `RUSTUP_HOME`, its `RUSTUP_TOOLCHAIN` must name
//! a directory that exists under `<home>/toolchains/`.

use crate::core::CommandEnvExt as _;
use std::ffi::{OsStr, OsString};
use std::path::{Path, PathBuf};
use std::process::Command;

/// A Cargo +toolchain directive takes precedence over RUSTUP_TOOLCHAIN.
pub(crate) fn absolute_toolchain_path(explicit: Option<&str>) -> Option<PathBuf> {
    explicit
        .map(PathBuf::from)
        .or_else(|| {
            crate::core::toolchain_homes::ToolchainEnv::from_process()
                .rustup_toolchain
                .map(PathBuf::from)
        })
        .filter(|path| path.is_absolute())
}

pub(crate) fn path_toolchain_binary(
    toolchain: &Path,
    tool: &str,
) -> Result<PathBuf, crate::core::SoldrError> {
    let bin = toolchain.join("bin");
    crate::binaries::executable_in_dir(&bin, tool).ok_or_else(|| {
        crate::core::SoldrError::Other(format!(
            "toolchain directory {} is missing {}",
            toolchain.display(),
            bin.join(tool).display()
        ))
    })
}

/// The directory name under `<rustup_home>/toolchains/` that `toolchain`
/// denotes: itself when that directory exists, otherwise the single installed
/// directory that extends it with a `-<host-triple>` suffix. `None` when the
/// name is already exact, is a path, or is missing or ambiguous.
pub(crate) fn installed_toolchain_dir_name(rustup_home: &Path, toolchain: &str) -> Option<String> {
    if toolchain.is_empty() || toolchain.contains(['/', '\\']) {
        return None;
    }
    let toolchains = rustup_home.join("toolchains");
    if toolchains.join(toolchain).is_dir() {
        return None;
    }
    let prefix = format!("{toolchain}-");
    let mut matches = std::fs::read_dir(&toolchains)
        .ok()?
        .filter_map(Result::ok)
        .filter(|entry| entry.path().is_dir())
        .filter_map(|entry| entry.file_name().into_string().ok())
        .filter(|name| name.starts_with(&prefix));
    let first = matches.next()?;
    matches.next().is_none().then_some(first)
}

/// Export the effective workspace toolchain channel (`[workspace.metadata.soldr.toolchain]`
/// or `rust-toolchain.toml`) as the command's `RUSTUP_TOOLCHAIN` (soldr#836, soldr#5657).
pub(crate) fn export_manifest_channel(command: &mut Command) {
    let manifest_dir = std::env::current_dir().unwrap_or_else(|_| std::path::PathBuf::from("."));
    if let Ok(Some(channel)) =
        crate::toolchain_floating::resolve_effective_workspace_channel(&manifest_dir)
    {
        if !channel.trim().is_empty() {
            command.env_key(crate::core::EnvKey::RustupToolchain, channel);
            return;
        }
    }
    let Ok(manifest) = crate::core::read_rust_toolchain_manifest_from_ancestors(&manifest_dir)
    else {
        return;
    };
    let channel = manifest.channel.as_deref().map(str::trim).unwrap_or("");
    if !channel.is_empty() {
        command.env_key(crate::core::EnvKey::RustupToolchain, channel);
    }
}

/// Test seam for [`carry_toolchain_into_env`] with the caller's
/// `RUSTUP_TOOLCHAIN` passed in, so tests do not depend on process env.
#[cfg(test)]
fn carry_toolchain_into_probe_with(
    command: &mut Command,
    workspace_root: &Path,
    caller_toolchain: Option<OsString>,
) {
    match caller_toolchain.filter(|value| !value.is_empty()) {
        Some(toolchain) => {
            command.env_key(crate::core::EnvKey::RustupToolchain, toolchain);
        }
        None => {
            if let Ok(Some(channel)) =
                crate::toolchain_floating::resolve_effective_workspace_channel(workspace_root)
            {
                if !channel.trim().is_empty() {
                    command.env_key(crate::core::EnvKey::RustupToolchain, channel);
                    apply_installed_toolchain_dir_name(command);
                    return;
                }
            }
            if let Ok(manifest) =
                crate::core::read_rust_toolchain_manifest_from_ancestors(workspace_root)
            {
                let channel = manifest.channel.as_deref().map(str::trim).unwrap_or("");
                if !channel.is_empty() {
                    command.env_key(crate::core::EnvKey::RustupToolchain, channel);
                }
            }
        }
    }
    apply_installed_toolchain_dir_name(command);
}

/// Typed [`ToolEnvOverlay`] twin of [`carry_toolchain_into_probe`] (`soldr#5729`).
pub(crate) fn carry_toolchain_into_env(
    env: &mut crate::core::tools::ToolEnvOverlay,
    workspace_root: &Path,
) {
    let caller_toolchain =
        crate::core::toolchain_homes::ToolchainEnv::from_process().rustup_toolchain;
    match caller_toolchain.filter(|value| !value.is_empty()) {
        Some(toolchain) => {
            env.set_key(crate::core::EnvKey::RustupToolchain, toolchain);
        }
        None => {
            if let Ok(Some(channel)) =
                crate::toolchain_floating::resolve_effective_workspace_channel(workspace_root)
            {
                if !channel.trim().is_empty() {
                    env.set_key(crate::core::EnvKey::RustupToolchain, channel);
                    apply_installed_toolchain_dir_name_to_env(env);
                    return;
                }
            }
            if let Ok(manifest) =
                crate::core::read_rust_toolchain_manifest_from_ancestors(workspace_root)
            {
                let channel = manifest.channel.as_deref().map(str::trim).unwrap_or("");
                if !channel.is_empty() {
                    env.set_key(crate::core::EnvKey::RustupToolchain, channel);
                }
            }
        }
    }
    apply_installed_toolchain_dir_name_to_env(env);
}

/// Typed [`ToolEnvOverlay`] twin of [`apply_installed_toolchain_dir_name`].
pub(crate) fn apply_installed_toolchain_dir_name_to_env(
    env: &mut crate::core::tools::ToolEnvOverlay,
) {
    let (Some(home), Some(toolchain)) = (
        env.effective(crate::core::EnvKey::RustupHome),
        env.effective(crate::core::EnvKey::RustupToolchain),
    ) else {
        return;
    };
    let Some(toolchain) = toolchain.to_str() else {
        return;
    };
    if let Some(installed) = installed_toolchain_dir_name(Path::new(&home), toolchain) {
        env.set_key(crate::core::EnvKey::RustupToolchain, installed);
    }
}

/// Rewrite the command's effective `RUSTUP_TOOLCHAIN` to the installed
/// directory name when the command's effective `RUSTUP_HOME` only has the
/// suffixed spelling. Explicit values on the command win over the process
/// environment; with no `RUSTUP_HOME` (rustup's default home) nothing changes.
pub(crate) fn apply_installed_toolchain_dir_name(command: &mut Command) {
    let (Some(home), Some(toolchain)) = (
        effective_command_env(command, crate::core::EnvKey::RustupHome),
        effective_command_env(command, crate::core::EnvKey::RustupToolchain),
    ) else {
        return;
    };
    let Some(toolchain) = toolchain.to_str() else {
        return;
    };
    if let Some(installed) = installed_toolchain_dir_name(Path::new(&home), toolchain) {
        command.env_key(crate::core::EnvKey::RustupToolchain, installed);
    }
}

/// The value `key` will have in `command`'s child: the command's own setting
/// when it has one, the process environment otherwise; empty counts as unset.
pub(crate) fn effective_command_env(
    command: &Command,
    key: impl Into<crate::core::EnvName>,
) -> Option<OsString> {
    let key = key.into();
    let explicit = command
        .get_envs()
        .find(|(name, _)| *name == OsStr::new(key.name()))
        .map(|(_, value)| value.map(OsStr::to_os_string));
    let value = match explicit {
        Some(value) => value,
        None => key.get_os(),
    };
    value.filter(|value| !value.is_empty())
}

#[cfg(test)]
mod tests {
    use super::*;

    fn home_with(dirs: &[&str]) -> kernal_api::fs::TemporaryDirectory {
        let home = kernal_api::fs::TemporaryDirectory::new().unwrap();
        for dir in dirs {
            std::fs::create_dir_all(home.path().join("toolchains").join(dir)).unwrap();
        }
        home
    }

    #[test]
    fn short_channel_expands_to_the_single_installed_directory() {
        let home = home_with(&["nightly-2026-05-28-x86_64-unknown-linux-gnu"]);
        assert_eq!(
            installed_toolchain_dir_name(home.path(), "nightly-2026-05-28").as_deref(),
            Some("nightly-2026-05-28-x86_64-unknown-linux-gnu")
        );
    }

    #[test]
    fn exact_ambiguous_missing_and_path_names_are_left_alone() {
        let home = home_with(&[
            "1.98.1-x86_64-unknown-linux-gnu",
            "1.98.1-aarch64-apple-darwin",
        ]);
        let exact = home_with(&["stable", "stable-x86_64-unknown-linux-gnu"]);
        assert_eq!(installed_toolchain_dir_name(exact.path(), "stable"), None);
        assert_eq!(installed_toolchain_dir_name(home.path(), "1.98.1"), None);
        assert_eq!(installed_toolchain_dir_name(home.path(), "nightly"), None);
        assert_eq!(installed_toolchain_dir_name(home.path(), "/opt/tc"), None);
    }

    #[test]
    fn command_toolchain_is_rewritten_against_the_commands_own_home() {
        let home = home_with(&["nightly-2026-05-28-x86_64-unknown-linux-gnu"]);
        let mut command = Command::new("cargo");
        command.env_key(crate::core::EnvKey::RustupHome, home.path());
        command.env_key(crate::core::EnvKey::RustupToolchain, "nightly-2026-05-28");
        apply_installed_toolchain_dir_name(&mut command);
        let value = command
            .get_envs()
            .find(|(key, _)| *key == OsStr::new("RUSTUP_TOOLCHAIN"))
            .and_then(|(_, value)| value)
            .unwrap();
        assert_eq!(value, "nightly-2026-05-28-x86_64-unknown-linux-gnu");
    }

    #[test]
    fn a_probe_gets_the_ancestor_pin_and_the_installed_directory_name() {
        let root = kernal_api::fs::TemporaryDirectory::new().unwrap();
        std::fs::write(
            root.path().join("rust-toolchain.toml"),
            "[toolchain]\nchannel = \"nightly-2026-05-28\"\n",
        )
        .unwrap();
        let nested = root.path().join("crates").join("member");
        std::fs::create_dir_all(&nested).unwrap();
        let home = home_with(&["nightly-2026-05-28-x86_64-unknown-linux-gnu"]);

        let mut command = Command::new("cargo");
        command.env_key(crate::core::EnvKey::RustupHome, home.path());
        carry_toolchain_into_probe_with(&mut command, &nested, None);
        let value = command
            .get_envs()
            .find(|(key, _)| *key == OsStr::new("RUSTUP_TOOLCHAIN"))
            .and_then(|(_, value)| value)
            .unwrap();
        assert_eq!(value, "nightly-2026-05-28-x86_64-unknown-linux-gnu");
    }
}
