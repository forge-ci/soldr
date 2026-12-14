//! Compiler flags shared by the Dylint toolchain scope and source driver build.

use crate::core::{CommandEnvExt as _, EnvKey};
use std::path::Path;

const SERIAL_FRONTEND: &str = "-Zthreads=1";

pub(crate) fn disable_parallel_frontend_in_cache(command: &mut std::process::Command) {
    // The embedded daemon can otherwise inject --jobs-frontend for compiles
    // whose Cargo invocation has no explicit thread count (soldr#4967).
    command.env_key(EnvKey::ZccacheFrontendJobs, "1");
}

pub(super) fn apply_build_rustflags(command: &mut std::process::Command) {
    if let Some(mut flags) = encoded_rustflags(command) {
        append_serial_frontend(&mut flags, "\x1f");
        command.env_key(EnvKey::CargoEncodedRustflags, flags);
        return;
    }
    if let Some(mut flags) =
        crate::toolchain_dir_name::effective_command_env(command, EnvKey::Rustflags)
    {
        append_serial_frontend(&mut flags, " ");
        command.env_key(EnvKey::Rustflags, flags);
    }

    // cargo-dylint clears RUSTFLAGS when building the lint library. Profile
    // rustflags survive that boundary and let Cargo retain the library's
    // configured linker and the workspace's own rustflags when no env flags
    // are set. Keep Cargo's crate-level parallelism for this rustc ICE (#4967).
    command.env_key(EnvKey::CargoUnstableProfileRustflags, "true");
    for key in [
        EnvKey::CargoProfileDevRustflags,
        EnvKey::CargoProfileReleaseRustflags,
    ] {
        let mut flags =
            crate::toolchain_dir_name::effective_command_env(command, key).unwrap_or_default();
        append_serial_frontend(&mut flags, " ");
        command.env_key(key, flags);
    }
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
