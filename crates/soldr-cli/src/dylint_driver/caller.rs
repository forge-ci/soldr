//! Driver directories that belong to the caller (soldr#6026).
//!
//! `DYLINT_DRIVER_PATH` and `DYLINT_HOME` both name a directory soldr does not
//! own: a CI image's shared cache, or another soldr's store. Soldr reads it and
//! never writes there. A driver in it that answers for the wanted version is
//! used where it is. Otherwise soldr uses its own version-scoped directory.
//!
//! `DYLINT_HOME` gets the same treatment as `DYLINT_DRIVER_PATH`. It is the
//! variable Dylint tells people to migrate to, so it names the same shared
//! directories, and a Dylint of any version can be reading them.
//!
//! The child command never receives the caller's directory itself.
//! cargo-dylint and `dylint_testing` create and build a driver for any
//! toolchain they do not find, so they get a soldr-owned `DYLINT_HOME` whose
//! entries link to the one driver soldr verified.

use super::{driver_root, qualified_driver_channel};
use crate::core::{CommandEnvExt as _, EnvKey, NormalizedPath, SoldrPaths};
use crate::dylint_toolchain::DylintToolchainPlan;
use crate::fetch::{DylintDriverRoot, DylintDriverVersion};
use std::path::Path;

/// A driver directory named by the environment.
pub(super) struct CallerDrivers {
    variable: EnvKey,
    root: DylintDriverRoot,
}

impl CallerDrivers {
    /// The caller's directory for this process, in cargo-dylint's order of
    /// precedence. `None` when there is none, or when it is the directory soldr
    /// owns for `version`: a nested soldr inherits that one from its parent.
    pub(super) fn from_env(paths: &SoldrPaths, version: DylintDriverVersion) -> Option<Self> {
        let value = |key: EnvKey| key.get_os().filter(|value| !value.is_empty());
        let (variable, path) = value(EnvKey::DylintDriverPath)
            .map(|path| (EnvKey::DylintDriverPath, NormalizedPath::new(path)))
            .or_else(|| {
                value(EnvKey::DylintHome).map(|home| {
                    (
                        EnvKey::DylintHome,
                        NormalizedPath::new(home).join("drivers"),
                    )
                })
            })?;
        // A relative path means the directory soldr was started in.
        let path = NormalizedPath::current_dir().map_or(path.clone(), |cwd| cwd.join(&path));
        let owned = driver_root(paths, version);
        if NormalizedPath::canonicalize_or_new(&path)
            == NormalizedPath::canonicalize_or_new(owned.path())
        {
            return None;
        }
        Some(Self {
            variable,
            root: DylintDriverRoot::caller_override(&path),
        })
    }

    pub(super) fn root(&self) -> &DylintDriverRoot {
        &self.root
    }

    /// The line printed when soldr uses its own directory instead.
    pub(super) fn not_used_notice(
        &self,
        plan: &DylintToolchainPlan,
        version: DylintDriverVersion,
        owned: &DylintDriverRoot,
    ) -> String {
        format!(
            "soldr: {variable} ({caller}) has no usable Dylint v{version} driver for {channel}; \
             leaving it unchanged and using soldr's own in {owned}",
            variable = self.variable.name(),
            caller = self.root.path().display(),
            channel = plan.channel,
            owned = owned.path().display(),
        )
    }

    /// Give `command` a soldr-owned `DYLINT_HOME` that links to this
    /// directory's verified driver. Both spellings of the toolchain are linked,
    /// like the two copies soldr stages in its own directory.
    ///
    /// Returns `false` when the links cannot be made (Windows without the
    /// symlink right).
    pub(super) fn link_into(
        &self,
        command: &mut std::process::Command,
        plan: &DylintToolchainPlan,
        paths: &SoldrPaths,
    ) -> bool {
        let Ok(qualified) = qualified_driver_channel(plan) else {
            return false;
        };
        // Resolved, so a nested soldr that inherits the links finds this home
        // again instead of linking to the links.
        let Ok(target) = NormalizedPath::try_canonicalize(
            NormalizedPath::new(self.root.path()).join(&qualified),
        ) else {
            return false;
        };
        let home = NormalizedPath::new(&paths.root)
            .join("dylint")
            .join("homes")
            .join(format!("caller-{}", path_slot(target.as_path())));
        let drivers = home.join("drivers");
        let Some(link_target) = target.as_path().to_str() else {
            return false;
        };
        let bare = crate::dylint_libraries::canonical_channel(&plan.channel);
        let linked = std::fs::create_dir_all(&drivers).is_ok()
            && [qualified.as_str(), bare].into_iter().all(|name| {
                crate::platform::fs::links::create_idempotent(
                    link_target,
                    drivers.join(name).as_path(),
                    true,
                )
                .is_ok()
            });
        if linked {
            command.env_key(EnvKey::DylintHome, home.as_path());
            command.env_remove_key(EnvKey::DylintDriverPath);
        }
        linked
    }
}

/// Where soldr remembers that the driver in `driver_dir` answered its probe:
/// beside a driver soldr owns, and in soldr's own root for any other.
pub(super) fn probe_cache_file(
    paths: &SoldrPaths,
    root: &DylintDriverRoot,
    driver_dir: &Path,
) -> NormalizedPath {
    if root.version().is_some() {
        return NormalizedPath::new(driver_dir).join(super::DRIVER_PROBE_CACHE_NAME);
    }
    NormalizedPath::new(&paths.root)
        .join("dylint")
        .join("caller-probes")
        .join(format!("{}.json", path_slot(driver_dir)))
}

fn path_slot(path: &Path) -> String {
    let mut hasher = kernal_api::hash::Sha256Hasher::new();
    hasher.update(path.to_string_lossy().as_bytes());
    hasher.finalize().to_hex()[..16].to_owned()
}

#[cfg(test)]
#[path = "caller_tests.rs"]
mod tests;
