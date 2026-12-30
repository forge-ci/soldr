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
use soldr_cli_build::tools::uv::{UvOptions, UvRequest, UvTool};
use soldr_cli_build::tools::{GitHubPin, TimeoutProfile};
use std::path::{Path, PathBuf};

/// The ci.yml ref used when `ci.toml` declares no `linter` pin. Kept equal to
/// soldr's own `ci.toml` pin when it is bumped.
pub const DEFAULT_CI_YML_PIN: &str = "forge-ci/ci.yml@9386559e4b302462bb32e74893df368889c518bf";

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
        Some(toml::Value::String(pin)) if GitHubPin::parse(pin).is_ok() => {
            Ok((pin.clone(), PinSource::CiToml(path)))
        }
        Some(other) => Err(SoldrError::Other(format!(
            "lint gate: {}: `linter` must be \"<owner>/<repo>@<ref>\", got {other}",
            path.display()
        ))),
    }
}

fn parsed_pin_or_default(pin: &str) -> GitHubPin {
    GitHubPin::parse(pin)
        .or_else(|_| GitHubPin::parse(&format!("forge-ci/ci.yml@{pin}")))
        .unwrap_or_else(|_| {
            GitHubPin::parse(DEFAULT_CI_YML_PIN).expect("DEFAULT_CI_YML_PIN is valid")
        })
}

/// The full argv the gate runs.
pub fn gate_argv(pin: &str, args: &[String]) -> Vec<String> {
    let parsed = parsed_pin_or_default(pin);
    let uv = UvTool::new(UvOptions::default());
    uv.plan_argv(UvRequest::UvxCiLintLocalGate {
        pin: &parsed,
        forwarded_args: args,
    })
    .to_utf8_argv()
    .unwrap_or_default()
}

pub(crate) async fn run(args: &[String]) -> Result<i32, SoldrError> {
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
    let parsed = parsed_pin_or_default(&pin);
    let uv = UvTool::new(UvOptions::default().with_timeout(TimeoutProfile::LongChild));
    let request = UvRequest::UvxCiLintLocalGate {
        pin: &parsed,
        forwarded_args: &args,
    };
    if dry_run {
        let argv = uv.plan_argv(request).to_utf8_argv().unwrap_or_default();
        println!("{}", argv.join(" "));
        return Ok(0);
    }
    let status = uv
        .run_status(request)
        .await
        .map_err(|e| SoldrError::Other(format!("lint gate: failed to start `uvx`: {e}")))?;
    Ok(status.code().unwrap_or(1))
}

#[cfg(test)]
#[path = "lint_gate_tests.rs"]
mod tests;
