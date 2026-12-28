//! Runtime toolchain discovery: explicit target overrides, implicit
//! `CARGO_HOME` / `RUSTUP_HOME` detection, direct binary probing, and
//! the `rustc --print host-tuple` shell-out that powers
//! `TargetTriple::detect_from_dir`.
//!
//! Public entry points are `apply_implicit_toolchain_homes`,
//! `suppress_windows_console_window`, and `probe_toolchain_binary`.
//! Everything else is `pub(super)` so `target_triple.rs` can call
//! `read_explicit_target_override` / `detect_runtime_rustc_triple` without
//! re-exposing the helpers crate-wide.

use crate::core::CommandEnvExt as _;
use crate::platform::sync::Mutex;
use std::collections::HashMap;
use std::ffi::OsStr;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::sync::OnceLock;
use std::time::UNIX_EPOCH;

use serde::Deserialize;

use super::non_empty_env_path;
use super::target_triple::{compile_time_arch, compile_time_host_os, TargetTriple};
use super::toolchain_manifest::read_rust_toolchain_manifest;

#[derive(Debug, Deserialize)]
struct CargoConfigFile {
    build: Option<CargoBuildSection>,
}

#[derive(Debug, Deserialize)]
struct CargoBuildSection {
    target: Option<CargoBuildTarget>,
}

/// Cargo accepts `build.target` as either a string or an array of strings
/// (soldr#3642).
#[derive(Debug, Deserialize)]
#[serde(untagged)]
enum CargoBuildTarget {
    One(String),
    Many(Vec<String>),
}

pub(super) fn read_explicit_target_override(start_dir: Option<&Path>) -> Option<String> {
    find_in_ancestors(start_dir, ".cargo/config.toml")
        .and_then(read_cargo_config_target)
        .or_else(|| {
            find_in_ancestors(start_dir, ".cargo/config").and_then(read_cargo_config_target)
        })
        .or_else(|| {
            find_in_ancestors(start_dir, "rust-toolchain.toml").and_then(read_toolchain_target)
        })
}

fn read_cargo_config_target(path: PathBuf) -> Option<String> {
    let text = std::fs::read_to_string(&path).ok()?;
    let config: CargoConfigFile = match toml::from_str(&text) {
        Ok(config) => config,
        Err(err) => {
            eprintln!(
                "soldr: warning: ignoring unparseable Cargo config {}: {err}",
                path.display()
            );
            return None;
        }
    };
    match config.build?.target? {
        CargoBuildTarget::One(target) => Some(target),
        CargoBuildTarget::Many(list) => choose_target_override(
            list.into_iter()
                .filter(|target| TargetTriple::from_triple(target).is_ok())
                .collect(),
        ),
    }
}

fn read_toolchain_target(path: PathBuf) -> Option<String> {
    let workspace_root = path.parent()?;
    let manifest = read_rust_toolchain_manifest(workspace_root).ok()?;
    let supported = manifest
        .targets?
        .into_iter()
        .filter(|target| TargetTriple::from_triple(target).is_ok())
        .collect::<Vec<_>>();

    choose_target_override(supported)
}

fn choose_target_override(targets: Vec<String>) -> Option<String> {
    if targets.len() == 1 {
        return targets.into_iter().next();
    }

    let host_os = compile_time_host_os().ok()?;
    let host_arch = compile_time_arch().ok()?;
    let matching_host = targets
        .into_iter()
        .filter_map(|target| {
            let parsed = TargetTriple::from_triple(&target).ok()?;
            if parsed.os == host_os && parsed.arch == host_arch {
                Some(target)
            } else {
                None
            }
        })
        .collect::<Vec<_>>();

    if matching_host.len() == 1 {
        matching_host.into_iter().next()
    } else {
        None
    }
}

/// Locate the nearest `rust-toolchain.toml` at or above `start_dir`.
///
/// soldr#1766: the front door needs to distinguish "this repo pins a
/// toolchain" from "there is no pin anywhere", and it must do so by walking
/// ancestors. [`read_rust_toolchain_manifest`](super::read_rust_toolchain_manifest)
/// reads `start_dir` only, so asking it would report "unpinned" for every
/// build launched from a subdirectory of a pinned repo -- including this
/// workspace's own integration tests, which run with the package directory as
/// their cwd while the pin sits at the workspace root.
pub fn find_rust_toolchain_manifest(start_dir: &Path) -> Option<PathBuf> {
    find_in_ancestors(Some(start_dir), "rust-toolchain.toml")
}

fn find_in_ancestors(start_dir: Option<&Path>, relative_path: &str) -> Option<PathBuf> {
    let mut current = start_dir?.to_path_buf();
    loop {
        let candidate = current.join(relative_path);
        if candidate.exists() {
            return Some(candidate);
        }
        if !current.pop() {
            return None;
        }
    }
}

/// The nearest ancestor `.cargo/` that is a real repo-local `CARGO_HOME`:
/// one holding a `bin/` directory, which is what a repo-local home is for.
///
/// A `.cargo/` without `bin/` is Cargo's per-project *config* directory
/// (`.cargo/config.toml`), never a home. Exporting it as `CARGO_HOME` made
/// Cargo download a full crates.io registry cache into the repository
/// (`<repo>/.cargo/registry`). Such a directory is skipped and the walk
/// continues upward, so a home above it is still found -- but never to or
/// above the user's home: `~/.cargo` is Cargo's own default, not a
/// repository's (the same rule as `repo_local_rustup_home`, soldr#4855).
fn find_cargo_home_in_ancestors(start_dir: Option<&Path>) -> Option<PathBuf> {
    let user_home = super::home_dir().ok();
    let mut current = start_dir?.to_path_buf();
    loop {
        if user_home
            .as_deref()
            .is_some_and(|home| home.starts_with(&current))
        {
            return None;
        }
        let candidate = current.join(".cargo");
        if candidate.join("bin").is_dir() {
            return Some(candidate);
        }
        if !current.pop() {
            return None;
        }
    }
}

#[derive(Debug, Clone, Default, PartialEq, Eq)]
struct ImplicitToolchainHomes {
    cargo_home: Option<PathBuf>,
    rustup_home: Option<PathBuf>,
}

impl ImplicitToolchainHomes {
    fn from_env(
        start_dir: Option<&Path>,
        cargo_home_env: Option<&OsStr>,
        rustup_home_env: Option<&OsStr>,
    ) -> Self {
        Self {
            cargo_home: if cargo_home_env.is_none() {
                find_cargo_home_in_ancestors(start_dir)
            } else {
                None
            },
            rustup_home: implicit_rustup_home(start_dir, rustup_home_env),
        }
    }

    fn detect(start_dir: Option<&Path>) -> Self {
        Self::from_env(
            start_dir,
            super::toolchain_homes::ToolchainEnv::from_process()
                .cargo_home
                .as_deref(),
            super::toolchain_homes::ToolchainEnv::from_process()
                .rustup_home
                .as_deref(),
        )
    }

    fn apply_to_command(&self, command: &mut Command) {
        if let Some(cargo_home) = &self.cargo_home {
            command.env_key(crate::core::EnvKey::CargoHome, cargo_home);
        }
        if let Some(rustup_home) = &self.rustup_home {
            command.env_key(crate::core::EnvKey::RustupHome, rustup_home);
        }
    }
}

#[derive(Debug, Clone, Default)]
struct RuntimeResolveEnv {
    path: Option<std::ffi::OsString>,
    cargo_home: Option<std::ffi::OsString>,
    rustup_home: Option<std::ffi::OsString>,
    rustup_toolchain: Option<std::ffi::OsString>,
    /// When true (synthetic unit-test env), propagate the overridden env keys
    /// onto spawned child probes without mutating the process environment.
    apply_to_children: bool,
}

impl RuntimeResolveEnv {
    fn from_process() -> Self {
        let homes = super::toolchain_homes::ToolchainEnv::from_process();
        Self {
            path: crate::core::EnvKey::Path.get_os(),
            cargo_home: homes.cargo_home,
            rustup_home: homes.rustup_home,
            rustup_toolchain: homes.rustup_toolchain,
            apply_to_children: false,
        }
    }

    fn apply_overrides(&self, command: &mut Command) {
        if !self.apply_to_children {
            return;
        }
        for (key, value) in [
            (crate::core::EnvKey::Path, self.path.as_deref()),
            (crate::core::EnvKey::CargoHome, self.cargo_home.as_deref()),
            (crate::core::EnvKey::RustupHome, self.rustup_home.as_deref()),
            (
                crate::core::EnvKey::RustupToolchain,
                self.rustup_toolchain.as_deref(),
            ),
        ] {
            match value {
                Some(v) => {
                    command.env_key(key, v);
                }
                None => {
                    command.env_remove_key(key);
                }
            }
        }
    }
}

fn cargo_home_bin_dir_in(start_dir: Option<&Path>, env: &RuntimeResolveEnv) -> Option<PathBuf> {
    non_empty_env_path(env.cargo_home.as_deref())
        .map(|path| path.join("bin"))
        .or_else(|| {
            ImplicitToolchainHomes::from_env(
                start_dir,
                env.cargo_home.as_deref(),
                env.rustup_home.as_deref(),
            )
            .cargo_home
            .map(|path| path.join("bin"))
        })
}

fn rustup_home_dir_in(start_dir: Option<&Path>, env: &RuntimeResolveEnv) -> Option<PathBuf> {
    non_empty_env_path(env.rustup_home.as_deref()).or_else(|| {
        ImplicitToolchainHomes::from_env(
            start_dir,
            env.cargo_home.as_deref(),
            env.rustup_home.as_deref(),
        )
        .rustup_home
    })
}

fn rustup_toolchain_bin_dir_in(
    start_dir: Option<&Path>,
    env: &RuntimeResolveEnv,
) -> Option<PathBuf> {
    let toolchains_dir = rustup_home_dir_in(start_dir, env)?.join("toolchains");
    let mut candidates = std::fs::read_dir(toolchains_dir)
        .ok()?
        .filter_map(Result::ok)
        .map(|entry| entry.path())
        .filter(|path| path.is_dir())
        .map(|path| path.join("bin"))
        .filter(|path| path.is_dir())
        .collect::<Vec<_>>();

    if candidates.len() == 1 {
        candidates.pop()
    } else {
        None
    }
}

fn path_bin_dir_in(tool: &str, env: &RuntimeResolveEnv) -> Option<PathBuf> {
    env.path.as_deref().and_then(|value| {
        std::env::split_paths(value).find(|dir| find_executable_in_dir(dir, tool).is_some())
    })
}

fn rustup_toolchain_env_is_explicit(value: Option<&OsStr>) -> bool {
    value.is_some_and(|value| !value.is_empty())
}

fn executable_exists(path: &Path) -> bool {
    path.is_file()
}

/// PATHEXT-driven executable suffixes. Only meaningful on Windows, where
/// the bare `tool` name is resolved by appending each extension in order.
fn windows_pathexts() -> Vec<String> {
    let pathext = crate::core::EnvKey::Pathext
        .get_os()
        .and_then(|value| value.into_string().ok())
        .unwrap_or_else(|| ".COM;.EXE;.BAT;.CMD".to_string());
    pathext
        .split(';')
        .map(str::trim)
        .filter(|ext| !ext.is_empty())
        .map(|ext| ext.to_ascii_lowercase())
        .collect()
}

fn find_executable_in_dir(dir: &Path, tool: &str) -> Option<PathBuf> {
    let candidate = dir.join(tool);
    if executable_exists(&candidate) {
        return Some(candidate);
    }

    if crate::platform::host::facts::os() == crate::platform::host::facts::HostOs::Windows {
        let ext = candidate
            .extension()
            .and_then(OsStr::to_str)
            .map(|ext| format!(".{}", ext.to_ascii_lowercase()));
        if ext.is_some() {
            return None;
        }

        for suffix in windows_pathexts() {
            let suffixed = dir.join(format!("{tool}{suffix}"));
            if executable_exists(&suffixed) {
                return Some(suffixed);
            }
        }
    }

    None
}

pub fn apply_implicit_toolchain_homes(command: &mut Command, start_dir: Option<&Path>) {
    ImplicitToolchainHomes::detect(start_dir).apply_to_command(command);
}

/// Apply only the implicit Rustup home for a caller that selects Cargo's
/// home separately.
pub fn apply_implicit_rustup_home(command: &mut Command, start_dir: Option<&Path>) {
    if let Some(home) = implicit_rustup_home(
        start_dir,
        super::toolchain_homes::ToolchainEnv::from_process()
            .rustup_home
            .as_deref(),
    ) {
        command.env_key(crate::core::EnvKey::RustupHome, home);
    }
}

fn implicit_rustup_home(start_dir: Option<&Path>, explicit: Option<&OsStr>) -> Option<PathBuf> {
    if explicit.is_some() {
        return None;
    }
    // One rule for "repo-local" (soldr#4855): stop below the user's home, so
    // the standard `~/.rustup` is never mistaken for a repository's home.
    let user_home = super::home_dir().ok();
    super::toolchain_homes::repo_local_rustup_home(start_dir, user_home.as_deref())
        .map(|home| home.value)
}

pub fn suppress_windows_console_window(command: &mut Command) {
    crate::platform::process::command::suppress_console(command);
}

pub fn probe_toolchain_binary(tool: &str, start_dir: Option<&Path>) -> Option<PathBuf> {
    probe_toolchain_binary_in(tool, start_dir, &RuntimeResolveEnv::from_process())
}

fn probe_toolchain_binary_in(
    tool: &str,
    start_dir: Option<&Path>,
    env: &RuntimeResolveEnv,
) -> Option<PathBuf> {
    if rustup_toolchain_env_is_explicit(env.rustup_toolchain.as_deref()) {
        return None;
    }

    rustup_toolchain_bin_dir_in(start_dir, env)
        .and_then(|dir| find_executable_in_dir(&dir, tool))
        .or_else(|| {
            cargo_home_bin_dir_in(start_dir, env).and_then(|dir| find_executable_in_dir(&dir, tool))
        })
        .or_else(|| path_bin_dir_in(tool, env).and_then(|dir| find_executable_in_dir(&dir, tool)))
}

#[derive(Debug, Clone, PartialEq, Eq, Hash)]
struct RuntimeHostTupleKey {
    rustc: PathBuf,
    len: u64,
    mtime_nanos: u128,
    rustup_toolchain: Option<std::ffi::OsString>,
    manifest_channel: Option<String>,
}

fn runtime_host_tuple_cache() -> &'static Mutex<HashMap<RuntimeHostTupleKey, Option<String>>> {
    static CACHE: OnceLock<Mutex<HashMap<RuntimeHostTupleKey, Option<String>>>> = OnceLock::new();
    CACHE.get_or_init(|| Mutex::new(HashMap::new()))
}

fn host_tuple_cache_key(
    rustc: &Path,
    start_dir: Option<&Path>,
    env: &RuntimeResolveEnv,
) -> Option<RuntimeHostTupleKey> {
    let meta = std::fs::metadata(rustc).ok()?;
    let mtime_nanos = meta
        .modified()
        .ok()
        .and_then(|t| t.duration_since(UNIX_EPOCH).ok())
        .map(|d| d.as_nanos())
        .unwrap_or(0);
    let rustup_toolchain = env.rustup_toolchain.clone();
    let manifest_channel = start_dir
        .and_then(|dir| read_rust_toolchain_manifest(dir).ok())
        .and_then(|manifest| manifest.channel);
    Some(RuntimeHostTupleKey {
        rustc: rustc.to_path_buf(),
        len: meta.len(),
        mtime_nanos,
        rustup_toolchain,
        manifest_channel,
    })
}

pub(super) fn detect_runtime_rustc_triple(start_dir: Option<&Path>) -> Option<String> {
    detect_runtime_rustc_triple_in(start_dir, &RuntimeResolveEnv::from_process())
}

fn detect_runtime_rustc_triple_in(
    start_dir: Option<&Path>,
    env: &RuntimeResolveEnv,
) -> Option<String> {
    let rustc = resolve_runtime_rustc_in(start_dir, env)?;
    let cache_key = host_tuple_cache_key(&rustc, start_dir, env);
    if let Some(ref key) = cache_key {
        let guard = runtime_host_tuple_cache().lock();
        if let Some(cached) = guard.get(key) {
            return cached.clone();
        }
    }

    // soldr#4931: `--print host-tuple` (stable since Rust 1.84) replaces the
    // non-existent `--print target-triple` request that every real rustc
    // rejected while wasting ~40 ms per call.
    let mut command =
        crate::core::tools::rustc::Rustc::with_options(crate::core::tools::rustc::RustcOptions {
            executable: crate::core::tools::rustc::RustcExecutable::Path(&rustc),
            working_dir: start_dir,
            homes: crate::core::tools::ToolchainHomePolicy::Implicit { start_dir },
            deadline: crate::core::tools::rustc::RustcDeadline::Custom(
                super::command_output_timeout(),
            ),
        })
        .render_request(crate::core::tools::rustc::Request::PrintHostTuple);
    env.apply_overrides(&mut command);
    let result = crate::core::command_output_with_timeout(&mut command, "rustc --print host-tuple")
        .ok()
        .filter(|output| output.status.success())
        .and_then(|output| {
            let triple = String::from_utf8_lossy(&output.stdout).trim().to_string();
            (!triple.is_empty()).then_some(triple)
        });

    if let Some(key) = cache_key {
        let mut guard = runtime_host_tuple_cache().lock();
        guard.insert(key, result.clone());
    }
    result
}

#[cfg(test)]
fn resolve_runtime_rustc(start_dir: Option<&Path>) -> Option<PathBuf> {
    resolve_runtime_rustc_in(start_dir, &RuntimeResolveEnv::from_process())
}

fn resolve_runtime_rustc_in(start_dir: Option<&Path>, env: &RuntimeResolveEnv) -> Option<PathBuf> {
    if let Some(toolchain) = env
        .rustup_toolchain
        .clone()
        .map(PathBuf::from)
        .filter(|path| path.is_absolute())
    {
        return find_executable_in_dir(&toolchain.join("bin"), "rustc");
    }
    if let Some(rustc) = probe_toolchain_binary_in("rustc", start_dir, env) {
        return Some(rustc);
    }

    let rustup_exe =
        path_bin_dir_in("rustup", env).and_then(|dir| find_executable_in_dir(&dir, "rustup"));
    let executable = match &rustup_exe {
        Some(path) => crate::core::tools::rustup::RustupExecutable::Path(path),
        None if env.apply_to_children => return None,
        None => crate::core::tools::rustup::RustupExecutable::Ambient,
    };
    let mut rustup = crate::core::tools::rustup::Rustup::with_options(
        crate::core::tools::rustup::RustupOptions {
            executable,
            homes: crate::core::tools::ToolchainHomePolicy::Implicit { start_dir },
            working_dir: start_dir,
            deadline: crate::core::tools::rustup::RustupDeadline::Custom(
                super::command_output_timeout(),
            ),
        },
    )
    .render_request(crate::core::tools::rustup::Request::Which {
        tool: crate::core::tools::rustup::ToolchainTool::RUSTC,
        toolchain: None,
    });
    env.apply_overrides(&mut rustup);
    let output =
        crate::core::command_output_with_timeout(&mut rustup, "rustup which rustc").ok()?;
    if output.status.success() {
        let path = String::from_utf8_lossy(&output.stdout).trim().to_string();
        if !path.is_empty() {
            return Some(PathBuf::from(path));
        }
    }

    Some(PathBuf::from("rustc"))
}

#[cfg(test)]
#[path = "toolchain_resolve_tests.rs"]
mod tests;
