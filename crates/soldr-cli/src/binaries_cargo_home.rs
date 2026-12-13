use crate::core::CommandEnvExt as _;
use std::path::{Path, PathBuf};
use std::process::Command;

use crate::core::{scope, SoldrPaths, CARGO_HOME_ENV_VAR};

// Track the injected path so a descendant that supplies a different
// CARGO_HOME still gets the caller's normal direct tool lookup.
const REGISTRY_CARGO_HOME_ENV_VAR: &str = "SOLDR_REGISTRY_CARGO_HOME";

pub(super) fn apply_build_cargo_home(command: &mut Command, start_dir: Option<&Path>) {
    if let Some((home, source)) = build_cargo_home(start_dir) {
        if matches!(source, "host" | "scope" | "managed") {
            command.env_key(crate::core::EnvKey::SoldrRegistryCargoHome, &home);
        }
        command.env_key(crate::core::EnvKey::CargoHome, home);
    }
}

pub(super) fn explicit_cargo_home_binary(tool: &str) -> Option<PathBuf> {
    let home = super::non_empty_env_path(CARGO_HOME_ENV_VAR)?;
    // The shared registry home can contain rustup proxies. Give the resolved
    // Rustup context first choice when Soldr supplied this home for storage.
    if super::non_empty_env_path(REGISTRY_CARGO_HOME_ENV_VAR).as_ref() == Some(&home) {
        return None;
    }
    super::executable_in_dir(&home.join("bin"), tool)
}

/// Default Cargo registry storage for a resolved toolchain build.
pub(crate) fn build_cargo_home(start_dir: Option<&Path>) -> Option<(PathBuf, &'static str)> {
    if let Some(explicit) = crate::core::toolchain_homes::ToolchainEnv::from_process().cargo_home {
        return Some((explicit.into(), "explicit"));
    }
    if scope::current_scope().is_some() {
        let paths = SoldrPaths::new().ok()?;
        return Some((crate::fetch::managed_cargo_home(&paths), "scope"));
    }
    // Headless invocations can supply a Soldr state root without a user home.
    let Ok(home) = crate::core::user_home_dir() else {
        let paths = SoldrPaths::new().ok()?;
        return Some((crate::fetch::managed_cargo_home(&paths), "managed"));
    };
    // Cargo reads project config using its own config search. Only an
    // ancestor with a .cargo/bin is a project-local home. The search stops
    // before inspecting the user's home, which is host state.
    if let Some(project_bin) =
        start_dir.and_then(|dir| super::find_ancestor_dir_bounded(dir, ".cargo/bin", Some(&home)))
    {
        return Some((project_bin.parent()?.to_path_buf(), "project"));
    }
    Some((home.join(".cargo"), "host"))
}
