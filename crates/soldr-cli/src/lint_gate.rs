//! Plan the CI policy step of `soldr lint` using the project's ci.toml pin.
//! Standalone workflows use the bundled pin and workflow-only precheck.

use crate::core::SoldrError;
use crate::lint_steps::{self, ExtraCommand, PlannedStep};
use soldr_cli_build::tools::uv::{PrecheckScope, UvOptions, UvRequest, UvTool};
use soldr_cli_build::tools::{GitHubPin, TimeoutProfile};
use std::path::{Path, PathBuf};

/// Step label used when `soldr lint` runs the repository's `ci.toml`-pinned
/// `ci-lint` policy scan (`soldr#5885`).
pub(crate) const CI_LINT_STEP_LABEL: &str = "ci: ci-lint";

/// The ci.yml ref used when `ci.toml` declares no `linter` pin. Kept equal to
/// soldr's own `ci.toml` pin when it is bumped.
pub const DEFAULT_CI_YML_PIN: &str = "forge-ci/ci.yml@a0ea5e46774d0337bea1b9efec030aa95482e61d";

/// The `PY-002`/`PY-003` ratchet file that ci-lint documents. Its counts may
/// only go down, and a file it does not list must have none.
const PY_LINT_BASELINE: &str = "ci/py-lint-baseline.json";

/// The ratchet file, relative to `root`, when the repository has one.
pub(crate) fn py_lint_baseline(root: &Path) -> Option<&'static Path> {
    root.join(PY_LINT_BASELINE)
        .is_file()
        .then(|| Path::new(PY_LINT_BASELINE))
}

/// Where the resolved pin came from.
#[derive(Debug, PartialEq, Eq)]
pub enum PinSource {
    CiToml(PathBuf),
    Default,
}

/// Repositories with workflows but no ci.toml use the compiled-in pin.
pub(crate) fn has_ci_surface(root: &Path) -> bool {
    root.join("ci.toml").is_file() || root.join(".github/workflows").is_dir()
}

pub(crate) fn ci_lint_argv_for_root(root: &Path) -> Result<Option<Vec<String>>, SoldrError> {
    if !has_ci_surface(root) {
        return Ok(None);
    }
    let ci_toml = root.join("ci.toml");
    let doc = if ci_toml.is_file() {
        read_ci_toml(&ci_toml)?
    } else {
        toml::Table::new()
    };
    let (raw_pin, _) = pin_from_doc(&doc, &ci_toml)?;
    let pin = GitHubPin::parse(&raw_pin).map_err(|err| SoldrError::InvalidConfiguration {
        message: format!("lint: invalid linter pin {raw_pin:?}: {err}"),
    })?;
    let has_local_gate = root.join("local-gate.toml").is_file()
        || doc
            .get("local")
            .and_then(toml::Value::as_table)
            .and_then(|local| local.get("gate"))
            .is_some();
    let uv = UvTool::new(UvOptions::default());
    let request = if has_local_gate {
        UvRequest::UvxCiLintLocalGateLint {
            pin: &pin,
            repo: Path::new("."),
        }
    } else {
        UvRequest::UvxCiLintPrecheck {
            scope: if ci_toml.is_file() {
                PrecheckScope::Project
            } else {
                PrecheckScope::Workflows
            },
            pin: &pin,
            repo: Path::new("."),
        }
    };
    let args =
        uv.plan_argv(request)
            .to_utf8_argv()
            .map_err(|err| SoldrError::InvalidConfiguration {
                message: format!("lint: ci-lint argv is not UTF-8: {err}"),
            })?;
    Ok(Some(args))
}

pub(crate) fn ci_lint_args_for_root(root: &Path) -> Result<Option<Vec<String>>, SoldrError> {
    Ok(ci_lint_argv_for_root(root)?.map(|argv| argv.into_iter().skip(1).collect()))
}

/// Plan the automatic `ci.toml`-pinned `ci-lint` step for `soldr lint`
/// (`soldr#5885`). Returns `Ok(None)` when the project has no CI surface.
pub(crate) fn plan_ci_lint_step(root: &Path) -> Result<Option<PlannedStep>, SoldrError> {
    let Some(args) = ci_lint_args_for_root(root)? else {
        return Ok(None);
    };
    pinned_step(root, CI_LINT_STEP_LABEL, args).map(Some)
}

fn pinned_step(root: &Path, label: &str, args: Vec<String>) -> Result<PlannedStep, SoldrError> {
    let uvx = lint_steps::resolve_tool("uvx", root).ok_or_else(|| {
        SoldrError::InvalidConfiguration {
            message:
                "lint: ci-lint requires `uvx` on PATH to run ci.toml's pinned linter (pass `--skip ci` to omit this step)"
                    .into(),
        }
    })?;
    Ok(PlannedStep::Ci(ExtraCommand {
        label: label.into(),
        program: uvx,
        args,
        cwd: root.to_path_buf(),
    }))
}

/// The mirror lint alone does not check GEN-039. Repositories with a local
/// gate need that scan too. Only opt into Python policy for a py-static lane.
pub(crate) fn policy_steps(
    root: &Path,
    filter: &crate::lint_checks::CheckFilter,
    scope: &[String],
) -> Result<Vec<PlannedStep>, SoldrError> {
    let mut steps = Vec::new();
    if filter.includes_ci_lint() {
        steps.extend(plan_ci_lint_step(root)?);
    }
    let gate = root.join("local-gate.toml");
    let automatic = gate.is_file()
        && filter.includes_ci_lint()
        && (filter.only.is_empty() || filter.only.iter().any(|key| key == "ci"));
    let python = filter.only.iter().any(|key| key == "py-policy")
        || (automatic
            && read_ci_toml(&gate)?
                .get("gate")
                .and_then(|table| table.get("lanes"))
                .and_then(|lanes| lanes.get("py-static"))
                .is_some());
    let entry = automatic || filter.only.iter().any(|key| key == "lint-entrypoint");
    if !python && !entry {
        return Ok(steps);
    }
    let (raw, _) = resolve_pin(root)?;
    let pin = GitHubPin::parse(&raw).map_err(|err| SoldrError::InvalidConfiguration {
        message: format!("lint: invalid linter pin {raw:?}: {err}"),
    })?;
    let uv = UvTool::new(UvOptions::default());
    let step = |label: &str, request: UvRequest<'_>| {
        let argv = uv.plan_argv(request).to_utf8_argv().map_err(|err| {
            SoldrError::InvalidConfiguration {
                message: format!("lint: {label}: {err}"),
            }
        })?;
        pinned_step(root, label, argv.into_iter().skip(1).collect())
    };
    if entry {
        let base = match scope {
            [flag, value] if flag == "--base-ref" && !value.is_empty() => Some(value.as_str()),
            _ if filter.only_ci_steps() && !scope.is_empty() => {
                return Err(SoldrError::InvalidConfiguration {
                    message: "lint-entrypoint expects --base-ref <ref>".into(),
                });
            }
            _ => None,
        };
        steps.push(step(
            "lint-entrypoint",
            UvRequest::UvxCiLintEntrypoint { pin: &pin, base },
        )?);
    }
    if python {
        steps.push(step(
            "py-policy",
            UvRequest::UvxCiLintPyLint {
                pin: Some(&pin),
                root: Path::new("."),
                baseline: py_lint_baseline(root),
                excludes: &["_vender/zccache/**"],
            },
        )?);
    }
    Ok(steps)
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
    pin_from_doc(&read_ci_toml(&path)?, &path)
}

fn read_ci_toml(path: &Path) -> Result<toml::Table, SoldrError> {
    let text = std::fs::read_to_string(path).map_err(|e| {
        SoldrError::Other(format!("lint gate: cannot read {}: {e}", path.display()))
    })?;
    toml::from_str(&text)
        .map_err(|e| SoldrError::Other(format!("lint gate: cannot parse {}: {e}", path.display())))
}

fn pin_from_doc(doc: &toml::Table, path: &Path) -> Result<(String, PinSource), SoldrError> {
    match doc.get("linter") {
        None => Ok((DEFAULT_CI_YML_PIN.to_string(), PinSource::Default)),
        Some(toml::Value::String(pin)) if GitHubPin::parse(pin).is_ok() => {
            Ok((pin.clone(), PinSource::CiToml(path.to_owned())))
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
    let command = match args.split_first() {
        Some((prefix, rest)) if prefix == "local-gate" => rest.first(),
        _ => args.first(),
    };
    // The legacy renderer treats a missing subcommand or leading flag as
    // "run". Reject those spellings too, keeping verify/lanes/check-push.
    if command.is_none_or(|arg| arg.starts_with('-') || matches!(arg.as_str(), "run" | "lint")) {
        return Err(SoldrError::InvalidConfiguration {
            message:
                "`soldr lint gate run` is retired; use `soldr lint` (or `soldr lint --only ci`)"
                    .into(),
        });
    }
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
