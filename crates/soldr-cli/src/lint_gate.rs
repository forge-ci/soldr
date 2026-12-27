//! `soldr lint gate [args...]` (soldr#4347, strategy (a)): a passthrough to
//! the pinned zackees/ci.yml local gate,
//! `uvx --with pyyaml --from git+https://github.com/zackees/ci.yml@<sha> ci-lint local-gate run [args...]`.
//!
//! The pin is the `linter = "zackees/ci.yml@<sha>"` key of the nearest
//! `ci.toml` (the repository's one canonical ci-lint pin, soldr#3616). With no
//! pin, the compiled-in [`DEFAULT_CI_YML_PIN`] is used and stderr says so.
//! Arguments, stdio and the exit code pass through unchanged; `--dry-run`
//! (consumed by soldr) prints the resolved command instead of running it.

use crate::core::SoldrError;
use std::path::{Path, PathBuf};
use std::process::Command;

/// The ci.yml ref used when `ci.toml` declares no `linter` pin. Kept equal to
/// soldr's own `ci.toml` pin when it is bumped.
pub const DEFAULT_CI_YML_PIN: &str = "forge-ci/ci.yml@3819e0d5ec81ffb5cf77dae5749afc4433f49f77";

/// Where the resolved pin came from.
#[derive(Debug, PartialEq, Eq)]
pub enum PinSource {
    CiToml(PathBuf),
    Default,
}

/// Find the nearest `ci.toml` at or above `start` and read its `linter` pin.
pub fn resolve_pin(start: &Path) -> Result<(String, PinSource), SoldrError> {
    let Some(path) = start
        .ancestors()
        .map(|dir| dir.join("ci.toml"))
        .find(|path| path.is_file())
    else {
        return Ok((DEFAULT_CI_YML_PIN.to_string(), PinSource::Default));
    };
    let text = std::fs::read_to_string(&path).map_err(|e| {
        SoldrError::Other(format!("lint gate: cannot read {}: {e}", path.display()))
    })?;
    let doc: toml::Table = toml::from_str(&text).map_err(|e| {
        SoldrError::Other(format!("lint gate: cannot parse {}: {e}", path.display()))
    })?;
    match doc.get("linter") {
        None => Ok((DEFAULT_CI_YML_PIN.to_string(), PinSource::Default)),
        Some(toml::Value::String(pin)) if parse_pin(pin).is_some() => {
            Ok((pin.clone(), PinSource::CiToml(path)))
        }
        Some(other) => Err(SoldrError::Other(format!(
            "lint gate: {}: `linter` must be \"<owner>/<repo>@<ref>\", got {other}",
            path.display()
        ))),
    }
}

/// Split `owner/repo@ref` into `("owner/repo", "ref")`.
fn parse_pin(pin: &str) -> Option<(&str, &str)> {
    let (repo, reference) = pin.split_once('@')?;
    (repo.contains('/') && !reference.is_empty()).then_some((repo, reference))
}

/// The full argv the gate runs.
pub fn gate_argv(pin: &str, args: &[String]) -> Vec<String> {
    let (repo, reference) = parse_pin(pin).unwrap_or(("forge-ci/ci.yml", pin));
    let mut argv: Vec<String> = [
        "uvx",
        "--with",
        "pyyaml",
        "--from",
        &format!("git+https://github.com/{repo}@{reference}"),
        "ci-lint",
        "local-gate",
    ]
    .iter()
    .map(|s| s.to_string())
    .collect();
    let args = match args.split_first() {
        Some((prefix, rest)) if prefix == "local-gate" => rest,
        _ => args,
    };
    if args.first().is_none_or(|arg| arg.starts_with('-')) {
        argv.push("run".to_string());
    }
    argv.extend_from_slice(args);
    argv
}

pub(crate) fn run(args: &[String]) -> Result<i32, SoldrError> {
    let dry_run = args.iter().any(|arg| arg == "--dry-run");
    let args: Vec<String> = args.iter().filter(|a| *a != "--dry-run").cloned().collect();
    let cwd = std::env::current_dir().map_err(|e| {
        SoldrError::Other(format!("lint gate: cannot resolve current directory: {e}"))
    })?;
    let (pin, source) = resolve_pin(&cwd)?;
    match &source {
        PinSource::CiToml(path) => {
            eprintln!("soldr lint gate: ci.yml pin {pin} from {}", path.display())
        }
        PinSource::Default => eprintln!(
            "soldr lint gate: no `linter` pin in ci.toml; using the compiled-in default {pin}"
        ),
    }
    crate::exit_guard::mark_spoke();
    let argv = gate_argv(&pin, &args);
    if dry_run {
        println!("{}", argv.join(" "));
        return Ok(0);
    }
    let mut command = Command::new(&argv[0]);
    command.args(&argv[1..]);
    let status = crate::platform::wait::status_for(&mut command, crate::platform::wait::LONG_CHILD)
        .map_err(|e| SoldrError::Other(format!("lint gate: failed to start `uvx`: {e}")))?;
    Ok(status.code().unwrap_or(1))
}

#[cfg(test)]
#[path = "lint_gate_tests.rs"]
mod tests;
