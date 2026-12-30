//! Compiler identity probes for the Dylint toolchain (`rustc -vV`).

use std::path::Path;
use std::time::Duration;

use crate::core::tools::rustc::{Rustc, RustcDeadline, RustcError, RustcExecutable, RustcOptions};
use crate::core::SoldrError;
use crate::resolve_toolchain_binary_for_channel;

pub(super) fn observe_compiler(channel: &str) -> Result<(String, String), SoldrError> {
    let binary = resolve_toolchain_binary_for_channel(concat!("rust", "c"), Some(channel))?;
    observe_compiler_binary(&binary, channel)
}

pub(super) fn observe_compiler_verbose_output(
    binary: &Path,
    description: &str,
) -> Result<String, SoldrError> {
    let overlay = crate::binaries::implicit_toolchain_home_env();
    let timeout = crate::core::command_output_timeout();
    let client = Rustc::with_options(RustcOptions {
        executable: RustcExecutable::Path(binary),
        env_overlay: Some(&overlay),
        deadline: RustcDeadline::Custom(timeout),
        ..RustcOptions::default()
    });
    let info = crate::cli_runtime::drive_sync_tool(
        client.verbose_version(),
        timeout.saturating_add(Duration::from_secs(5)),
    )
    .map_err(|err| SoldrError::CommandWait {
        context: "Dylint compiler identity".to_owned(),
        source: std::io::Error::other(err.to_string()),
    })?
    .map_err(|err| match err {
        RustcError::Run(run_err) => run_err,
        RustcError::Exit { status, .. } => {
            SoldrError::Other(format!("{description} identity probe failed with {status}"))
        }
        RustcError::InvalidOutput(reason) => SoldrError::CommandFailed {
            message: format!("{description} identity probe failed: {reason}"),
        },
    })?;
    Ok(info.raw)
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
