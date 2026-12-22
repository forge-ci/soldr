//! Compiler identity probes for the Dylint toolchain (`rustc -vV`).

use std::path::Path;

use crate::apply_implicit_toolchain_homes;
use crate::core::{command_output_with_timeout, suppress_windows_console_window, SoldrError};
use crate::resolve_toolchain_binary_for_channel;

pub(super) fn observe_compiler(channel: &str) -> Result<(String, String), SoldrError> {
    let binary = resolve_toolchain_binary_for_channel(concat!("rust", "c"), Some(channel))?;
    observe_compiler_binary(&binary, channel)
}

pub(super) fn observe_compiler_verbose_output(
    binary: &Path,
    description: &str,
) -> Result<String, SoldrError> {
    let mut command = std::process::Command::new(binary);
    command.arg("-vV");
    apply_implicit_toolchain_homes(&mut command);
    suppress_windows_console_window(&mut command);
    let output = command_output_with_timeout(&mut command, "Dylint compiler identity")?;
    if !output.status.success() {
        return Err(SoldrError::Other(format!(
            "{description} identity probe failed with {}",
            output.status
        )));
    }
    Ok(String::from_utf8_lossy(&output.stdout).into_owned())
}

pub(super) fn observe_compiler_binary(
    binary: &Path,
    description: &str,
) -> Result<(String, String), SoldrError> {
    parse_compiler_verbose(&observe_compiler_verbose_output(binary, description)?)
}

pub(super) fn observe_compiler_host(
    binary: &Path,
    description: &str,
) -> Result<String, SoldrError> {
    parse_compiler_host(&observe_compiler_verbose_output(binary, description)?)
}

pub(super) fn parse_compiler_verbose(output: &str) -> Result<(String, String), SoldrError> {
    let mut release = None;
    let mut commit = None;
    for line in output.lines() {
        if let Some(value) = line.strip_prefix("release:") {
            release = Some(value.trim().to_string());
        } else if let Some(value) = line.strip_prefix("commit-hash:") {
            commit = Some(value.trim().to_string());
        }
    }
    match (release, commit) {
        (Some(release), Some(commit)) if commit.len() == 40 => Ok((release, commit)),
        _ => Err(SoldrError::Other(
            "compiler identity lacks a release or full commit hash".into(),
        )),
    }
}

pub(super) fn parse_compiler_host(output: &str) -> Result<String, SoldrError> {
    output
        .lines()
        .find_map(|line| line.strip_prefix("host:").map(str::trim))
        .filter(|host| !host.is_empty())
        .map(str::to_string)
        .ok_or_else(|| SoldrError::Other("compiler identity lacks a host triple".into()))
}

pub(super) fn verify_installed_identity(
    plan: &super::DylintToolchainPlan,
) -> Result<(), SoldrError> {
    verify_installed_identity_and_host(plan).map(|_| ())
}

pub(super) fn verify_installed_identity_and_host(
    plan: &super::DylintToolchainPlan,
) -> Result<String, SoldrError> {
    let binary = resolve_toolchain_binary_for_channel(concat!("rust", "c"), Some(&plan.channel))?;
    let verbose = observe_compiler_verbose_output(&binary, &plan.channel)?;
    let observed = parse_compiler_verbose(&verbose)?;
    if observed.0 != plan.compiler_release || observed.1 != plan.compiler_commit {
        return Err(SoldrError::Other(format!(
            "installed {} differs from catalogue: expected {} {}, got {} {}",
            plan.channel, plan.compiler_release, plan.compiler_commit, observed.0, observed.1
        )));
    }
    parse_compiler_host(&verbose)
}

pub(super) fn major_minor(value: &str) -> Option<String> {
    let value = value
        .strip_prefix(concat!("rust", "c", " "))
        .unwrap_or(value);
    let version = value
        .split_whitespace()
        .next()?
        .trim_end_matches("-nightly");
    let mut parts = version.split('.');
    let major = parts.next()?;
    let minor = parts.next()?;
    (major.bytes().all(|byte| byte.is_ascii_digit())
        && minor.bytes().all(|byte| byte.is_ascii_digit()))
    .then(|| format!("{major}.{minor}"))
}
