//! Disk-backed cache for read-only `rustc` metadata probes (`-vV`, `-V`,
//! `--version`, `--print ...`) (soldr#4639).
//!
//! Keyed on the compiler binary's canonical path + size + modification time
//! (invalidated automatically when a toolchain is upgraded or replaced), the
//! exact probe arguments, and sorted `RUST*` / `CARGO_ENCODED_RUSTFLAGS`
//! environment variables. Only zero-exit, read-only metadata probes are
//! cached — never compiling invocations, `--emit=dep-info`, or stdin (`-`).

use serde::{Deserialize, Serialize};
use std::io::Write as _;
use std::path::{Path, PathBuf};
use std::time::UNIX_EPOCH;

use crate::core::SoldrError;

const CACHE_SUBDIR: &str = "rustc-probes";
const SCHEMA_VERSION: u32 = 1;

#[derive(Serialize, Deserialize, Debug, Clone, PartialEq, Eq)]
pub(crate) struct CachedProbeOutput {
    pub schema_version: u32,
    pub exit_code: i32,
    pub stdout: Vec<u8>,
    pub stderr: Vec<u8>,
}

/// Return `true` only when `args` (the arguments *after* the compiler binary)
/// represent a pure read-only metadata probe whose stdout/stderr depend solely
/// on the binary identity, args, and `RUST*` env.
pub(crate) fn is_cacheable_probe_args(args: &[String]) -> bool {
    if args.is_empty() {
        return false;
    }
    let mut has_probe_flag = false;
    for arg in args {
        if arg == "-"
            || arg == "--emit"
            || arg.starts_with("--emit=")
            || arg == "-o"
            || arg == "--out-dir"
            || arg.starts_with("--out-dir=")
            || arg.starts_with('@')
        {
            return false;
        }
        if arg == "-vV"
            || arg == "-V"
            || arg == "--version"
            || arg == "--print"
            || arg.starts_with("--print=")
        {
            has_probe_flag = true;
        }
    }
    has_probe_flag
}

/// Compute a deterministic BLAKE3 cache key for a compiler metadata probe.
/// Returns `None` if the compiler binary cannot be stat'd.
pub(crate) fn probe_cache_key(
    tool_path: &Path,
    args: &[String],
    env_vars: &[(String, String)],
) -> Option<String> {
    let canonical = std::fs::canonicalize(tool_path).unwrap_or_else(|_| tool_path.to_path_buf());
    let meta = std::fs::metadata(&canonical).ok()?;
    let mtime_ns = meta
        .modified()
        .ok()
        .and_then(|t| t.duration_since(UNIX_EPOCH).ok())
        .map(|d| d.as_nanos())
        .unwrap_or(0);

    let mut relevant_env: Vec<(&str, &str)> = env_vars
        .iter()
        .filter(|(k, _)| {
            k.starts_with("RUST")
                || k == "CARGO_ENCODED_RUSTFLAGS"
                || k == "CARGO_ENCODED_RUSTDOCFLAGS"
        })
        .map(|(k, v)| (k.as_str(), v.as_str()))
        .collect();
    relevant_env.sort_unstable();

    let mut payload = Vec::with_capacity(512);
    payload.extend_from_slice(b"soldr-rustc-probe-v1\0");
    payload.extend_from_slice(canonical.to_string_lossy().as_bytes());
    payload.push(0);
    payload.extend_from_slice(&meta.len().to_le_bytes());
    payload.extend_from_slice(&mtime_ns.to_le_bytes());
    for arg in args {
        payload.extend_from_slice(&(arg.len() as u32).to_le_bytes());
        payload.extend_from_slice(arg.as_bytes());
    }
    payload.push(0xff);
    for (k, v) in relevant_env {
        payload.extend_from_slice(&(k.len() as u32).to_le_bytes());
        payload.extend_from_slice(k.as_bytes());
        payload.extend_from_slice(&(v.len() as u32).to_le_bytes());
        payload.extend_from_slice(v.as_bytes());
    }
    let digest = zccache::hash::hash_bytes(&payload);
    Some(digest.to_hex())
}

fn cache_entry_path(cache_root: &Path, key: &str) -> PathBuf {
    cache_root.join(CACHE_SUBDIR).join(format!("{key}.json"))
}

pub(crate) fn load_cached_probe(cache_root: &Path, key: &str) -> Option<CachedProbeOutput> {
    let raw = std::fs::read(cache_entry_path(cache_root, key)).ok()?;
    let entry: CachedProbeOutput = serde_json::from_slice(&raw).ok()?;
    (entry.schema_version == SCHEMA_VERSION && entry.exit_code == 0).then_some(entry)
}

pub(crate) fn store_cached_probe(cache_root: &Path, key: &str, entry: &CachedProbeOutput) {
    if entry.exit_code != 0 {
        return;
    }
    let dir = cache_root.join(CACHE_SUBDIR);
    if std::fs::create_dir_all(&dir).is_err() {
        return;
    }
    let Ok(bytes) = serde_json::to_vec(entry) else {
        return;
    };
    if let Ok(mut temp) = kernal_api::fs::TemporaryFile::new_in(&dir) {
        if temp.write_all(&bytes).is_ok() {
            let _ = temp.persist(cache_entry_path(cache_root, key));
        }
    }
}

/// Run a read-only probe with disk-backed memoization. Returns `(output, hit)`.
pub(crate) fn run_or_load_probe(
    cache_root: &Path,
    tool_path: &Path,
    args: &[String],
    env_vars: &[(String, String)],
    spawn: impl FnOnce() -> Result<CachedProbeOutput, SoldrError>,
) -> Result<(CachedProbeOutput, bool), SoldrError> {
    if !is_cacheable_probe_args(args) {
        return Ok((spawn()?, false));
    }
    let key = probe_cache_key(tool_path, args, env_vars);
    if let Some(ref k) = key {
        if let Some(cached) = load_cached_probe(cache_root, k) {
            return Ok((cached, true));
        }
    }
    let output = spawn()?;
    if let Some(ref k) = key {
        store_cached_probe(cache_root, k, &output);
    }
    Ok((output, false))
}

pub(crate) fn current_process_env() -> Vec<(String, String)> {
    crate::core::snapshot_vars_os()
        .map(|(k, v)| {
            (
                k.to_string_lossy().into_owned(),
                v.to_string_lossy().into_owned(),
            )
        })
        .collect()
}

/// Spawn a metadata probe directly (capturing stdout/stderr without failing on
/// non-zero exit) and package it as [`CachedProbeOutput`].
pub(crate) fn spawn_probe_command(
    tool_path: &Path,
    args: &[String],
    apply_toolchain_homes: bool,
) -> Result<CachedProbeOutput, SoldrError> {
    let mut command = crate::core::tools::passthrough::PassthroughCommand::from_program(
        crate::core::tools::passthrough::PassthroughKind::ToolchainTrampoline,
        tool_path,
    )?
    .render_strings(crate::core::ChildEnvPolicy::Probe, args);
    if apply_toolchain_homes {
        crate::binaries::apply_resolved_toolchain_homes(&mut command, tool_path);
    }
    let raw = crate::core::tool_output::run_small_tool(
        &mut command,
        &format!("{} probe", tool_path.display()),
    )?;
    Ok(CachedProbeOutput {
        schema_version: SCHEMA_VERSION,
        exit_code: raw.status.code().unwrap_or(1),
        stdout: raw.stdout,
        stderr: raw.stderr,
    })
}

/// Verify an explicit `rustc` binary with a memoized `-vV` probe (soldr#4639).
pub(crate) fn verify_rustc_binary(rustc: &Path) -> Result<(), SoldrError> {
    let args = vec!["-vV".to_string()];
    let output = if let Ok(paths) = crate::core::SoldrPaths::new() {
        let env_vars = current_process_env();
        let (out, _) = run_or_load_probe(&paths.cache, rustc, &args, &env_vars, || {
            spawn_probe_command(rustc, &args, false)
        })?;
        out
    } else {
        spawn_probe_command(rustc, &args, false)?
    };
    if output.exit_code != 0 {
        return Err(SoldrError::Other(format!(
            "{} -vV failed with exit code {}",
            rustc.display(),
            output.exit_code
        )));
    }
    Ok(())
}

#[cfg(test)]
#[path = "probe_cache_tests.rs"]
mod tests;
