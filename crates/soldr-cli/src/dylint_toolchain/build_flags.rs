//! Compiler flags shared by the Dylint toolchain scope and source driver build.

use crate::core::{CommandEnvExt as _, EnvKey};
use std::path::Path;

const SERIAL_FRONTEND: &str = "-Zthreads=1";

pub(crate) fn disable_parallel_frontend_in_cache(command: &mut std::process::Command) {
    // The embedded daemon can otherwise inject --jobs-frontend for compiles
    // whose Cargo invocation has no explicit thread count (soldr#4967).
    command.env_key(EnvKey::ZccacheFrontendJobs, "1");
}

/// Pin Dylint to one frontend thread without changing any flag Cargo can see.
///
/// [`disable_parallel_frontend_in_cache`] is the pin: it stops the daemon
/// from adding `--jobs-frontend`, and rustc alone runs one frontend thread.
/// Cargo hashes RUSTFLAGS and profile rustflags into every unit's
/// `-C metadata`, so adding `-Zthreads=1` here gave each dependency a second
/// identity, and Dylint rebuilt what Clippy had just compiled on the same
/// nightly.
///
/// Flags are only touched when the caller already asked for a frontend width:
/// those differ from Clippy's anyway, and a width above one is the rustc ICE
/// of soldr#4967.
pub(super) fn apply_build_rustflags(command: &mut std::process::Command) {
    if let Some(mut flags) = encoded_rustflags(command) {
        if requests_frontend_width(&flags, "\x1f") {
            append_serial_frontend(&mut flags, "\x1f");
            command.env_key(EnvKey::CargoEncodedRustflags, flags);
        }
    } else {
        override_requested_width(command, EnvKey::Rustflags);
    }
    // cargo-dylint clears RUSTFLAGS for the lint library; these survive it.
    for key in [
        EnvKey::CargoProfileDevRustflags,
        EnvKey::CargoProfileReleaseRustflags,
    ] {
        override_requested_width(command, key);
    }
}

fn override_requested_width(command: &mut std::process::Command, key: EnvKey) {
    let Some(mut flags) = crate::toolchain_dir_name::effective_command_env(command, key) else {
        return;
    };
    if requests_frontend_width(&flags, " ") {
        append_serial_frontend(&mut flags, " ");
        command.env_key(key, flags);
    }
}

/// `--jobs-frontend` is left alone: rustc rejects it next to `-Zthreads`.
fn requests_frontend_width(flags: &std::ffi::OsStr, separator: &str) -> bool {
    flags.to_string_lossy().split(separator).any(|flag| {
        flag.strip_prefix("-Z")
            .unwrap_or(flag)
            .starts_with("threads=")
    })
}

fn encoded_rustflags(command: &std::process::Command) -> Option<std::ffi::OsString> {
    let key = EnvKey::CargoEncodedRustflags;
    command
        .get_envs()
        .find(|(name, _)| *name == key.name())
        .map_or_else(
            || key.get_os(),
            |(_, value)| value.map(|value| value.to_os_string()),
        )
}

fn append_serial_frontend(flags: &mut std::ffi::OsString, separator: &str) {
    if flags.to_string_lossy().rsplit(separator).next() == Some(SERIAL_FRONTEND) {
        return;
    }
    if !flags.is_empty() {
        flags.push(separator);
    }
    flags.push(SERIAL_FRONTEND);
}

#[cfg(test)]
pub(crate) fn apply_driver_build_rustflags(
    command: &mut std::process::Command,
    rpath: Option<&Path>,
) {
    disable_parallel_frontend_in_cache(command);
    let (key, separator, mut flags) = if let Some(flags) = encoded_rustflags(command) {
        (EnvKey::CargoEncodedRustflags, "\x1f", flags)
    } else {
        (
            EnvKey::Rustflags,
            " ",
            crate::toolchain_dir_name::effective_command_env(command, EnvKey::Rustflags)
                .unwrap_or_default(),
        )
    };
    if let Some(path) = rpath {
        if !flags.is_empty() {
            flags.push(separator);
        }
        flags.push("-C");
        flags.push(separator);
        flags.push("link-args=-Wl,-rpath,");
        flags.push(path);
    }
    append_serial_frontend(&mut flags, separator);
    command.env_key(key, flags);
}

/// Typed [`ToolEnvOverlay`] twin of [`apply_driver_build_rustflags`] (`soldr#5729`).
pub(crate) fn apply_driver_build_rustflags_env(
    env: &mut crate::core::tools::ToolEnvOverlay,
    rpath: Option<&Path>,
) {
    env.set_key(EnvKey::ZccacheFrontendJobs, "1");
    let encoded = match env.explicit(EnvKey::CargoEncodedRustflags) {
        Some(explicit) => explicit.map(std::ffi::OsStr::to_os_string),
        None => EnvKey::CargoEncodedRustflags.get_os(),
    };
    let (key, separator, mut flags) = if let Some(flags) = encoded {
        (EnvKey::CargoEncodedRustflags, "\x1f", flags)
    } else {
        (
            EnvKey::Rustflags,
            " ",
            env.effective(EnvKey::Rustflags).unwrap_or_default(),
        )
    };
    if let Some(path) = rpath {
        if !flags.is_empty() {
            flags.push(separator);
        }
        flags.push("-C");
        flags.push(separator);
        flags.push("link-args=-Wl,-rpath,");
        flags.push(path);
    }
    append_serial_frontend(&mut flags, separator);
    env.set_key(key, flags);
}

#[cfg(test)]
#[path = "build_flags_tests.rs"]
mod tests;
