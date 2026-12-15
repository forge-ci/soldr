//! Replay client environment variables into compiler child processes.
//!
//! When a client (e.g. `cc` invoked by `make`) is replayed by the daemon, we
//! clear the daemon's inherited env and substitute the client's vars — minus
//! a few that name process-local file descriptors. Lineage markers are then
//! layered on top so orphan trackers attribute the compiler to zccache.

use super::*;

/// Apply client environment variables to a compiler command, then overlay
/// spawn-lineage markers so orphan trackers can attribute the child to
/// zccache (see `super::super::lineage`).
///
/// If `client_env` is `Some`, the inherited env is cleared and replaced with
/// the client's vars. Lineage env vars are layered on top in either case so
/// the child always carries the chain.
pub(super) fn apply_client_env_builder(
    builder: kernal_api::SpawnSpec,
    client_env: &Option<Vec<(String, String)>>,
    lineage: &super::super::lineage::Lineage,
    is_dylint_driver: bool,
) -> kernal_api::SpawnSpec {
    apply_client_env_slice_builder(builder, client_env.as_deref(), lineage, is_dylint_driver)
}

/// Slice-taking counterpart of [`apply_client_env_builder`].
pub(super) fn apply_client_env_slice_builder(
    mut builder: kernal_api::SpawnSpec,
    client_env: Option<&[(String, String)]>,
    lineage: &super::super::lineage::Lineage,
    is_dylint_driver: bool,
) -> kernal_api::SpawnSpec {
    if let Some(vars) = client_env {
        builder = builder.clear_env(true);
        for (key, val) in vars {
            if client_env_var_is_safe_to_replay(key) {
                builder = builder.env(key, val);
            }
        }
    }
    if let Some(ld_library_path) = dylint_nix_ld_library_path(client_env, is_dylint_driver) {
        builder = builder.env("LD_LIBRARY_PATH", ld_library_path);
    }
    lineage.apply_to_async_builder(builder, client_env)
}

/// True when `path` is a bare executable name with no directory components
/// (e.g. `clang`, `gcc`, `cl.exe`), as opposed to an absolute or path-qualified
/// executable (`./clang`, `bin/clang`, `/usr/bin/clang`).
fn is_bare_compiler_name(path: &Path) -> bool {
    let mut components = path.components();
    matches!(components.next(), Some(std::path::Component::Normal(_)))
        && components.next().is_none()
}

/// Resolve a bare compiler name against `client_env`'s `PATH` (or the daemon's
/// own `PATH` only when `client_env` is `None`).
///
/// Paths that already carry directory components are returned unchanged. When
/// `client_env` is `Some`, the daemon's own `PATH` is never consulted so a
/// compiler absent from the client environment cannot accidentally resolve to
/// an unrelated host binary.
pub(super) fn resolve_bare_compiler_in_client_env<'a>(
    compiler: &'a NormalizedPath,
    client_env: Option<&[(String, String)]>,
    cwd: Option<&Path>,
) -> std::borrow::Cow<'a, NormalizedPath> {
    if !is_bare_compiler_name(compiler.as_path()) {
        return std::borrow::Cow::Borrowed(compiler);
    }
    let path_value: std::ffi::OsString = match client_env {
        Some(vars) => {
            let Some(value) = vars
                .iter()
                .rev()
                .find(|(key, _)| key.eq_ignore_ascii_case("PATH"))
                .map(|(_, value)| value.as_str())
            else {
                return std::borrow::Cow::Borrowed(compiler);
            };
            std::ffi::OsString::from(value)
        }
        None => {
            let Some(value) = std::env::var_os("PATH") else {
                return std::borrow::Cow::Borrowed(compiler);
            };
            value
        }
    };
    let directories: Vec<std::path::PathBuf> = std::env::split_paths(&path_value)
        .filter_map(|dir| {
            if dir.as_os_str().is_empty() {
                cwd.map(Path::to_path_buf)
            } else if dir.is_absolute() {
                Some(dir)
            } else {
                cwd.map(|base| base.join(&dir)).or(Some(dir))
            }
        })
        .collect();
    match crate::platform::executable::find_in_paths(compiler.as_os_str(), &directories) {
        Some(resolved) => std::borrow::Cow::Owned(NormalizedPath::new(resolved)),
        None => std::borrow::Cow::Borrowed(compiler),
    }
}

/// Return the `LD_LIBRARY_PATH` a Linux Dylint-driver child needs, if the
/// daemon has a Nix loader path to contribute. Client entries remain first so
/// their library selection wins; without a replayed client environment, the
/// daemon's inherited `LD_LIBRARY_PATH` remains first for the same reason.
fn dylint_nix_ld_library_path(
    client_env: Option<&[(String, String)]>,
    is_dylint_driver: bool,
) -> Option<std::ffi::OsString> {
    if !crate::platform::host::is_linux() || !is_dylint_driver {
        return None;
    }
    let nix_ld_library_path = std::env::var_os("NIX_LD_LIBRARY_PATH")?;
    if nix_ld_library_path.is_empty() {
        return None;
    }

    let ld_library_path = client_env
        .and_then(|vars| {
            vars.iter()
                .rev()
                .find_map(|(key, value)| (key == "LD_LIBRARY_PATH").then_some(value))
                .map(std::ffi::OsString::from)
        })
        .or_else(|| {
            client_env
                .is_none()
                .then(|| std::env::var_os("LD_LIBRARY_PATH"))
                .flatten()
        });
    Some(match ld_library_path {
        Some(ld_library_path) => {
            let mut combined = ld_library_path;
            combined.push(":");
            combined.push(nix_ld_library_path);
            combined
        }
        None => nix_ld_library_path,
    })
}

/// Cargo jobserver env vars name process-local file descriptors. The daemon
/// receives those names through IPC, not the fds themselves, so replaying them
/// into daemon-spawned compilers produces Cargo's stale-jobserver warning.
pub(super) fn client_env_var_is_safe_to_replay(key: &str) -> bool {
    !matches!(
        key,
        "MAKEFLAGS" | "CARGO_MAKEFLAGS" | crate::compiler::DYLINT_CACHE_INPUT_HASH_ENV
    )
}

/// Sync-command counterpart of [`apply_client_env_builder`].
#[cfg(test)]
pub(super) fn apply_client_env_sync(
    cmd: &mut std::process::Command,
    client_env: Option<&[(String, String)]>,
    lineage: &super::super::lineage::Lineage,
    is_dylint_driver: bool,
) {
    if let Some(vars) = client_env {
        cmd.env_clear();
        for (key, val) in vars {
            if client_env_var_is_safe_to_replay(key) {
                cmd.env(key, val);
            }
        }
    }
    if let Some(ld_library_path) = dylint_nix_ld_library_path(client_env, is_dylint_driver) {
        cmd.env("LD_LIBRARY_PATH", ld_library_path);
    }
    lineage.apply_to_sync(cmd, client_env);
}

/// Look up the client PID for a session. Returns `None` if the session is
/// unknown (already ended) — callers should still emit lineage with whatever
/// they know.
pub(super) fn session_client_pid(state: &SharedState, sid: &SessionId) -> Option<u32> {
    state.sessions.get(sid).map(|s| s.client_pid)
}
