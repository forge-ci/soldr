//! The toolchain environment as one snapshot, and the homes resolved from it
//! (soldr#4842).
//!
//! `RUSTUP_HOME`, `CARGO_HOME`, `RUSTUP_TOOLCHAIN`, `RUSTUP_DIST_SERVER`,
//! `RUSTUP_UPDATE_ROOT` and `SOLDR_TOOLCHAIN_LOWER` used to be read with raw
//! `std::env::var*` calls in about 25 files, each applying its own idea of
//! what an empty or absent value means. [`ToolchainEnv`] reads them once;
//! [`ToolchainHomes`] is the pure resolution on top, so a test can state an
//! environment instead of mutating the process's.
//!
//! An empty value means unset for every key (soldr#4843).
//! [`RustupHomeSearch`] is the "find it before you fetch it" rule
//! (soldr#4855): the homes a toolchain may already be installed in, and the
//! one to install into when it is in none of them.

use std::ffi::OsString;
use std::path::{Path, PathBuf};

use super::{SoldrPaths, CARGO_HOME_ENV_VAR, RUSTUP_HOME_ENV_VAR, SOLDR_TOOLCHAIN_LOWER_ENV_VAR};

/// `RUSTUP_TOOLCHAIN`.
pub const RUSTUP_TOOLCHAIN_ENV_VAR: &str = "RUSTUP_TOOLCHAIN";
/// `RUSTUP_DIST_SERVER`: where rustup downloads toolchains from.
pub const RUSTUP_DIST_SERVER_ENV_VAR: &str = "RUSTUP_DIST_SERVER";
/// `RUSTUP_UPDATE_ROOT`: where rustup downloads itself from.
pub const RUSTUP_UPDATE_ROOT_ENV_VAR: &str = "RUSTUP_UPDATE_ROOT";

/// The six toolchain variables, read once. `None` is unset; an empty value is
/// kept as `Some("")` because today's rules treat the two differently.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ToolchainEnv {
    pub rustup_home: Option<OsString>,
    pub cargo_home: Option<OsString>,
    pub rustup_toolchain: Option<OsString>,
    pub dist_server: Option<OsString>,
    pub update_root: Option<OsString>,
    pub lower: Option<OsString>,
}

fn non_empty(value: Option<&OsString>) -> Option<&OsString> {
    value.filter(|value| !value.is_empty())
}

impl ToolchainEnv {
    /// Snapshot the current process environment.
    #[must_use]
    pub fn from_process() -> Self {
        Self {
            rustup_home: std::env::var_os(RUSTUP_HOME_ENV_VAR),
            cargo_home: std::env::var_os(CARGO_HOME_ENV_VAR),
            rustup_toolchain: std::env::var_os(RUSTUP_TOOLCHAIN_ENV_VAR),
            dist_server: std::env::var_os(RUSTUP_DIST_SERVER_ENV_VAR),
            update_root: std::env::var_os(RUSTUP_UPDATE_ROOT_ENV_VAR),
            lower: std::env::var_os(SOLDR_TOOLCHAIN_LOWER_ENV_VAR),
        }
    }

    /// `RUSTUP_HOME` when set to a non-empty value.
    #[must_use]
    pub fn explicit_rustup_home(&self) -> Option<PathBuf> {
        non_empty(self.rustup_home.as_ref()).map(PathBuf::from)
    }

    /// Whether the caller selected a rustup home (`RUSTUP_HOME` non-empty).
    /// Soldr never uninstalls or repairs toolchains in such a home.
    #[must_use]
    pub fn rustup_home_is_caller_selected(&self) -> bool {
        non_empty(self.rustup_home.as_ref()).is_some()
    }

    /// `RUSTUP_TOOLCHAIN` when set to a non-empty value.
    #[must_use]
    pub fn explicit_toolchain(&self) -> Option<String> {
        non_empty(self.rustup_toolchain.as_ref()).map(|value| value.to_string_lossy().into_owned())
    }

    /// `RUSTUP_DIST_SERVER` when set to a non-empty value.
    #[must_use]
    pub fn explicit_dist_server(&self) -> Option<String> {
        non_empty(self.dist_server.as_ref()).map(|value| value.to_string_lossy().into_owned())
    }
}

/// Why a home has the value it has.
#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Serialize)]
#[serde(rename_all = "snake_case")]
pub enum HomeOrigin {
    /// The caller's environment variable.
    Env,
    /// A `.rustup` directory in the working directory or an ancestor.
    RepoLocal,
    /// Under the soldr root.
    Managed,
    /// The user's default (`~/.rustup`).
    UserDefault,
}

/// A resolved value and where it came from.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize)]
pub struct Resolved<T> {
    pub value: T,
    pub origin: HomeOrigin,
}

/// The homes soldr provisions into.
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize)]
pub struct ToolchainHomes {
    pub rustup_home: Resolved<PathBuf>,
    pub cargo_home: Resolved<PathBuf>,
    /// The content-addressed toolchain store.
    pub store: PathBuf,
    /// The read-only lower toolchain directory, when one is configured.
    pub lower: Option<PathBuf>,
    pub dist_server: Option<String>,
}

impl ToolchainHomes {
    /// Where soldr installs toolchains, targets and components: the caller's
    /// `RUSTUP_HOME` when non-empty, else the managed home, whether or not it
    /// exists yet. Likewise `CARGO_HOME`: an empty value means unset
    /// (soldr#4843; it used to be exported as an empty path).
    #[must_use]
    pub fn provision(env: &ToolchainEnv, paths: &SoldrPaths) -> Self {
        let rustup_home = match env.explicit_rustup_home() {
            Some(value) => Resolved {
                value,
                origin: HomeOrigin::Env,
            },
            None => Resolved {
                value: paths.managed_rustup_home(),
                origin: HomeOrigin::Managed,
            },
        };
        let cargo_home = match non_empty(env.cargo_home.as_ref()) {
            Some(value) => Resolved {
                value: PathBuf::from(value),
                origin: HomeOrigin::Env,
            },
            None => Resolved {
                value: paths.managed_cargo_home(),
                origin: HomeOrigin::Managed,
            },
        };
        Self {
            rustup_home,
            cargo_home,
            store: paths.toolchain_store.clone(),
            lower: non_empty(env.lower.as_ref()).map(PathBuf::from),
            dist_server: env.explicit_dist_server(),
        }
    }

    /// The rustup home a bare rustup child would use from `start_dir`: with
    /// `RUSTUP_HOME` unset, the nearest ancestor `.rustup` directory; else the
    /// non-empty `RUSTUP_HOME`; else `<user_home>/.rustup`. A `RUSTUP_HOME`
    /// that is set but empty suppresses the `.rustup` search and falls to the
    /// user default, as rustup itself reads an empty value.
    #[must_use]
    pub fn ambient_rustup_home(
        env: &ToolchainEnv,
        start_dir: Option<&Path>,
        user_home: Option<&Path>,
    ) -> Option<Resolved<PathBuf>> {
        if env.rustup_home.is_none() {
            let mut current = start_dir.map(Path::to_path_buf);
            while let Some(dir) = current {
                let candidate = dir.join(".rustup");
                if candidate.is_dir() {
                    return Some(Resolved {
                        value: candidate,
                        origin: HomeOrigin::RepoLocal,
                    });
                }
                current = dir.parent().map(Path::to_path_buf);
            }
        }
        if let Some(value) = env.explicit_rustup_home() {
            return Some(Resolved {
                value,
                origin: HomeOrigin::Env,
            });
        }
        user_home.map(|home| Resolved {
            value: home.join(".rustup"),
            origin: HomeOrigin::UserDefault,
        })
    }
}

/// A relative home is resolved once, against `base` (the working directory),
/// so a later `cd` or a child with another cwd cannot make it mean a second
/// directory (soldr#4843).
fn absolutize(path: PathBuf, base: Option<&Path>) -> PathBuf {
    match base {
        Some(base) if path.is_relative() && !path.as_os_str().is_empty() => base.join(path),
        _ => path,
    }
}

/// The nearest `.rustup` directory in `start_dir` or an ancestor, stopping
/// below the user's home: `~/.rustup` is the standard home, not a
/// repository's, and nothing at or above the home directory is either.
fn repo_local_rustup_home(
    start_dir: Option<&Path>,
    user_home: Option<&Path>,
) -> Option<Resolved<PathBuf>> {
    for dir in start_dir?.ancestors() {
        if user_home.is_some_and(|home| home.starts_with(dir)) {
            return None;
        }
        let candidate = dir.join(".rustup");
        if candidate.is_dir() {
            return Some(Resolved {
                value: candidate,
                origin: HomeOrigin::RepoLocal,
            });
        }
    }
    None
}

/// Where a toolchain may already be installed, and where to install it if it
/// is not (soldr#4855: find it before you fetch it).
#[derive(Debug, Clone, PartialEq, Eq, serde::Serialize)]
pub struct RustupHomeSearch {
    /// Homes to look in, in order. The first that holds a complete toolchain
    /// serves it; nothing is downloaded.
    pub candidates: Vec<Resolved<PathBuf>>,
    /// Where soldr installs when no candidate has the toolchain.
    pub install: Resolved<PathBuf>,
}

impl RustupHomeSearch {
    /// The search for an environment:
    ///
    /// - `RUSTUP_HOME` set (non-empty): that home only. An explicit override
    ///   is a statement of intent; soldr does not use `~/.rustup` instead.
    /// - otherwise: the nearest ancestor `.rustup` of `start_dir` (below the
    ///   user's home), then the
    ///   managed home, then `<user_home>/.rustup`. A new toolchain is
    ///   installed into the repo-local home when there is one, else the
    ///   managed home.
    #[must_use]
    pub fn resolve(
        env: &ToolchainEnv,
        paths: &SoldrPaths,
        start_dir: Option<&Path>,
        user_home: Option<&Path>,
    ) -> Self {
        if let Some(explicit) = env.explicit_rustup_home() {
            let home = Resolved {
                value: absolutize(explicit, start_dir),
                origin: HomeOrigin::Env,
            };
            return Self {
                candidates: vec![home.clone()],
                install: home,
            };
        }
        let managed = Resolved {
            value: paths.managed_rustup_home(),
            origin: HomeOrigin::Managed,
        };
        let mut candidates: Vec<Resolved<PathBuf>> = Vec::new();
        let mut push = |home: Resolved<PathBuf>| {
            if !candidates.iter().any(|seen| seen.value == home.value) {
                candidates.push(home);
            }
        };
        let repo_local = repo_local_rustup_home(start_dir, user_home);
        if let Some(home) = repo_local.clone() {
            push(home);
        }
        push(managed.clone());
        if let Some(user_home) = user_home {
            push(Resolved {
                value: user_home.join(".rustup"),
                origin: HomeOrigin::UserDefault,
            });
        }
        Self {
            candidates,
            install: repo_local.unwrap_or(managed),
        }
    }
}

/// What is wrong, or suspicious, about the configured homes (soldr#4843).
#[derive(Debug, Clone, Default, PartialEq, Eq, serde::Serialize)]
pub struct HomeProblems {
    /// Fatal: soldr cannot use this configuration.
    pub errors: Vec<String>,
    /// Probably not what was meant; soldr carries on.
    pub warnings: Vec<String>,
}

impl HomeProblems {
    /// Judge `env` and the `search` and cargo home resolved from it.
    ///
    /// - A home path that exists and is not a directory is an error.
    /// - A home that does not exist yet is never an error (it is created on
    ///   first install), and writability is not probed here.
    /// - An empty variable, an explicit `RUSTUP_HOME` together with a lower,
    ///   and a set `RUSTUP_TOOLCHAIN` that is empty are warnings.
    #[must_use]
    pub fn inspect(env: &ToolchainEnv, search: &RustupHomeSearch, cargo_home: &Path) -> Self {
        let mut problems = Self::default();
        for (name, path) in [
            (RUSTUP_HOME_ENV_VAR, search.install.value.as_path()),
            (CARGO_HOME_ENV_VAR, cargo_home),
        ] {
            if path.exists() && !path.is_dir() {
                problems.errors.push(format!(
                    "{name} resolves to {}, which exists and is not a directory",
                    path.display()
                ));
            }
        }
        for (name, value) in [
            (RUSTUP_HOME_ENV_VAR, &env.rustup_home),
            (CARGO_HOME_ENV_VAR, &env.cargo_home),
            (RUSTUP_TOOLCHAIN_ENV_VAR, &env.rustup_toolchain),
            (SOLDR_TOOLCHAIN_LOWER_ENV_VAR, &env.lower),
        ] {
            if value.as_ref().is_some_and(|value| value.is_empty()) {
                problems
                    .warnings
                    .push(format!("{name} is set but empty; soldr treats it as unset"));
            }
        }
        if env.rustup_home_is_caller_selected() && non_empty(env.lower.as_ref()).is_some() {
            problems.warnings.push(format!(
                "both {RUSTUP_HOME_ENV_VAR} and {SOLDR_TOOLCHAIN_LOWER_ENV_VAR} are set; \
                 toolchains are looked up in {RUSTUP_HOME_ENV_VAR} only"
            ));
        }
        problems
    }
}

#[cfg(test)]
#[path = "toolchain_homes_tests.rs"]
mod tests;
