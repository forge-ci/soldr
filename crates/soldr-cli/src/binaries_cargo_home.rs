use std::path::{Path, PathBuf};

use crate::core::{scope, SoldrPaths, CARGO_HOME_ENV_VAR};

/// Default Cargo registry storage for a resolved toolchain build.
pub(crate) fn build_cargo_home(start_dir: Option<&Path>) -> Option<(PathBuf, &'static str)> {
    if let Some(explicit) = std::env::var_os(CARGO_HOME_ENV_VAR) {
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
