//! One `CARGO_HOME` per host for every soldr-driven build (soldr#4402).
//!
//! Before this module, `soldr cargo` picked a cargo home based on where the
//! resolved cargo binary lived and on whether the working directory had a
//! project `.cargo/` directory. A managed toolchain run from a repository
//! with no `.cargo/` got soldr's managed home (`~/.soldr/cargo`). The same
//! toolchain run from a repository with a `.cargo/config.toml` (most of the
//! fleet) got `~/.cargo`. rustc embeds the absolute registry source path in
//! panic locations and debuginfo, so zccache keys registry crates by that
//! path. Two cargo homes therefore meant two copies of every registry crate
//! that could never share a cached artifact (lokr: 0/278 cross-repo hits).
//!
//! The rule now has three cases, in order:
//!
//! 1. **explicit**: the caller's non-empty `CARGO_HOME` is used unchanged.
//!    setup-soldr and every user who sets it keep their choice.
//! 2. **project**: an ancestor `.cargo/` that is a real cargo home (it has a
//!    `bin/` directory), below the user's home directory. A `.cargo/` that
//!    holds only `config.toml` is project configuration, and cargo reads it
//!    from the working directory whatever `CARGO_HOME` is.
//! 3. **host**: `<user home>/.cargo`, cargo's own default. That is where
//!    about 95% of this host's journal rows already lived, so it is the least
//!    disruptive single home.
//!
//! The choice never depends on the resolved toolchain, on `PATH` order, on
//! the soldr root (`SOLDR_CACHE_DIR`, local-gate homes), on worker-build
//! flags, or on which repository or checkout started the build.

use std::ffi::OsStr;
use std::path::{Path, PathBuf};

/// Where a selected cargo home came from.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum CargoHomeSource {
    /// The caller exported `CARGO_HOME`.
    Explicit,
    /// A repository-local cargo home (an ancestor `.cargo/bin`).
    Project,
    /// The single per-host default, `<user home>/.cargo`.
    Host,
}

impl CargoHomeSource {
    pub(crate) fn as_str(self) -> &'static str {
        match self {
            CargoHomeSource::Explicit => "explicit",
            CargoHomeSource::Project => "project",
            CargoHomeSource::Host => "host",
        }
    }
}

/// The cargo home a soldr-driven cargo/rustc child runs under.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct SelectedCargoHome {
    pub(crate) path: PathBuf,
    pub(crate) source: CargoHomeSource,
}

impl SelectedCargoHome {
    /// The `soldr doctor` line: `cargo home: <path> (source: <source>)`.
    pub(crate) fn status_line(&self) -> String {
        format!(
            "cargo home: {} (source: {})",
            self.path.display(),
            self.source.as_str()
        )
    }
}

/// Pure selection. Every input is explicit so the tests need no process
/// state.
pub(crate) fn select_cargo_home(
    explicit: Option<&OsStr>,
    start_dir: Option<&Path>,
    user_home: Option<&Path>,
) -> Option<SelectedCargoHome> {
    if let Some(explicit) = explicit.filter(|value| !value.is_empty()) {
        return Some(SelectedCargoHome {
            path: PathBuf::from(explicit),
            source: CargoHomeSource::Explicit,
        });
    }
    if let Some(project) = start_dir
        .and_then(|dir| crate::binaries::find_ancestor_dir_bounded(dir, ".cargo", user_home))
        .filter(|dir| dir.join("bin").is_dir())
    {
        return Some(SelectedCargoHome {
            path: project,
            source: CargoHomeSource::Project,
        });
    }
    user_home.map(|home| SelectedCargoHome {
        path: home.join(".cargo"),
        source: CargoHomeSource::Host,
    })
}

/// [`select_cargo_home`] against this process's environment.
pub(crate) fn current_cargo_home(start_dir: Option<&Path>) -> Option<SelectedCargoHome> {
    let explicit = std::env::var_os(crate::core::CARGO_HOME_ENV_VAR);
    let user_home = user_home();
    select_cargo_home(explicit.as_deref(), start_dir, user_home.as_deref())
}

#[cfg(test)]
thread_local! {
    /// Test seam: the user home for this thread, so tests never mutate the
    /// process-wide `HOME` that unrelated parallel tests (git, lint) read.
    pub(crate) static TEST_USER_HOME: std::cell::RefCell<Option<PathBuf>> =
        const { std::cell::RefCell::new(None) };
}

fn user_home() -> Option<PathBuf> {
    #[cfg(test)]
    if let Some(home) = TEST_USER_HOME.with(|home| home.borrow().clone()) {
        return Some(home);
    }
    crate::core::user_home_dir().ok()
}

/// Pin `command`'s `CARGO_HOME` to the single selected home.
///
/// An explicit `CARGO_HOME` is inherited unchanged and not re-exported.
pub(crate) fn apply_cargo_home(command: &mut std::process::Command, start_dir: Option<&Path>) {
    if let Some(selected) = current_cargo_home(start_dir) {
        if selected.source != CargoHomeSource::Explicit {
            command.env(crate::core::CARGO_HOME_ENV_VAR, &selected.path);
        }
    }
}

/// Apply only Soldr's managed Cargo home when it is implicit and available.
///
/// Tool-acquisition paths use this after [`apply_resolved_toolchain_homes`]:
/// plugins still install into Soldr's managed Cargo root, while a host-owned
/// Cargo binary keeps its host Rustup context.
pub(crate) fn apply_managed_cargo_home_if_available(command: &mut std::process::Command) {
    let start_dir = std::env::current_dir().ok();
    let Ok(paths) = crate::core::SoldrPaths::new() else {
        return;
    };
    apply_managed_cargo_home_if_available_for_paths(command, start_dir.as_deref(), &paths);
}

fn apply_managed_cargo_home_if_available_for_paths(
    command: &mut std::process::Command,
    start_dir: Option<&std::path::Path>,
    paths: &crate::core::SoldrPaths,
) {
    if std::env::var_os(crate::core::CARGO_HOME_ENV_VAR).is_none()
        && start_dir
            .and_then(|dir| {
                let home = crate::core::user_home_dir().ok();
                crate::binaries::find_ancestor_dir_bounded(dir, ".cargo", home.as_deref())
            })
            .is_none()
    {
        let managed = crate::fetch::managed_cargo_home(paths);
        if managed.is_dir() {
            command.env(crate::core::CARGO_HOME_ENV_VAR, managed);
        }
    }
}
