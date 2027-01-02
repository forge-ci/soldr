//! Cache-aware unified validation command (soldr#1721).
//!
//! Compiler and dependency checks use Soldr's cached Cargo front door.
//! Non-compiling commands such as deny and audit need no compiler session.

use crate::cargo_front_door;
#[cfg(test)]
use crate::cargo_metadata_soldr::DylintTarget;
use crate::cargo_metadata_soldr::LintStep;
use crate::clippy_in_dylint::ClippyPass;
use crate::core::CommandEnvExt as _;
use crate::core::SoldrError;
use crate::current_soldr_binary;
use crate::lint_ci;
use crate::lint_ci::model::OutputFormat;
use crate::lint_python::{self, PythonFixMode, PythonLintFlags};
use crate::lint_shell;
use crate::lint_steps::{self, PlannedStep};
use std::borrow::Cow;
use std::path::PathBuf;
use std::process::{Child, Command};
use std::time::Duration;

#[path = "lint_attest_plan.rs"]
pub(crate) mod attest_plan;

#[path = "lint_nightly.rs"]
mod nightly;

#[path = "lint_cmd_strategy.rs"]
mod lint_cmd_strategy;
use lint_cmd_strategy::{
    add_all_features, append_configured_steps, resolve_builtin_rust_steps, BuiltinRustPlan,
    LintMatrixStrategy, LintMode, LintSweepMode, RustStepBuildInput,
};
#[cfg(test)]
use lint_cmd_strategy::{build_rust_step_args, has_target_selector, lint_clippy_args};

#[derive(Clone, Debug, PartialEq, Eq)]
#[expect(clippy::struct_excessive_bools, reason = "baseline, soldr#5136")]
struct LintPlan {
    mode: LintMode,
    scope: Vec<String>,
    /// Output format for the `ci` suite; ignored by other suites.
    ci_format: OutputFormat,
    /// `--target <triple>` values (repeatable), in the order given. Overrides
    /// the workspace's declared `[workspace.metadata.soldr].targets` list.
    /// Only meaningful for the `rust`/`all` suites (soldr#3378).
    explicit_targets: Vec<crate::core::TargetSpec>,
    /// `--host-only`: skip cross-target Clippy entirely, even when the
    /// workspace declares targets. Only meaningful for `rust`/`all`.
    host_only: bool,
    /// Opt in to one Dylint workspace analysis pass per selected cross target.
    cross_dylint: bool,
    /// soldr#4006: reformat in place before the fmt check, so a fmt-only
    /// problem never costs a second run. Off under `--check` or in CI.
    fmt_fix: bool,
    /// `--check`: verify formatting only, never rewrite.
    check_only: bool,
    /// `--remote-only`: require remote worker execution and signed v2
    /// attestation, failing closed without local Rust compilation (soldr#4490).
    remote_only: bool,
    /// `--full`: force full `--all-targets` sweep across every target instead
    /// of `OrthogonalBatched` (soldr#5558).
    sweep_mode: LintSweepMode,
    python: PythonLintFlags,
    check_filter: crate::lint_checks::CheckFilter,
}

impl LintPlan {
    fn reject_retired_ci(args: &[String]) -> Result<(), SoldrError> {
        // soldr#5885: `soldr lint ci` is retired in favor of plain `soldr lint`
        // (or `--only ci` / `--ci-only` for CI checks alone).
        if args.first().map(String::as_str) == Some("ci") {
            return Err(SoldrError::InvalidConfiguration {
                message: "`soldr lint ci` has been retired (soldr#5885); use `soldr lint` (or `soldr lint --only ci` / `soldr lint --ci-only` for CI policy checks alone)".into(),
            });
        }
        Ok(())
    }

    fn parse(args: &[String]) -> Result<Self, SoldrError> {
        Self::reject_retired_ci(args)?;
        // soldr#4347: `--ci-only` is the scan-only form of plain `soldr lint`
        // (used by `soldr ci-test` / `ci/local_gate.py`): pure built-in CI
        // policy scan with no cargo step and no network.
        if args.iter().any(|arg| arg == "--ci-only") {
            return Self::parse_ci_only(args);
        }

        let (mode, mut scope) = match args.first().map(String::as_str) {
            None => (LintMode::Default, Vec::new()),
            Some("python") => (LintMode::Python, args[1..].to_vec()),
            Some("rust") => (LintMode::Rust, args[1..].to_vec()),
            Some("deps") => (LintMode::Deps, args[1..].to_vec()),
            Some("all") => (LintMode::All, args[1..].to_vec()),
            Some(value) if value.starts_with('-') => (LintMode::Default, args.to_vec()),
            Some(value) => {
                return Err(SoldrError::Other(format!(
                    "lint: unknown suite {value:?}; expected rust, python, deps, or all"
                )))
            }
        };

        if scope.iter().any(|arg| arg == "--") {
            return Err(SoldrError::Other(
                "lint: compiler arguments after -- are not supported; pass cargo scope flags before the suite".into(),
            ));
        }

        // soldr#3378: `--target`/`--host-only` are Soldr-level cross-compile
        // selectors, not cargo scope flags -- strip them before the remaining
        // scope reaches fmt/Clippy/Dylint verbatim.
        let cross_dylint = scope.iter().any(|arg| arg == "--cross-dylint");
        scope.retain(|arg| arg != "--cross-dylint");
        let check_only = scope.iter().any(|arg| arg == "--check");
        scope.retain(|arg| arg != "--check");
        let remote_only_flag = scope.iter().any(|arg| arg == "--remote-only");
        scope.retain(|arg| arg != "--remote-only");
        let sweep_mode = if scope.iter().any(|arg| arg == "--full") {
            LintSweepMode::Full
        } else {
            LintSweepMode::Orthogonal
        };
        scope.retain(|arg| arg != "--full");
        let explicit_fix = scope.iter().any(|arg| arg == "--fix");
        let python = PythonLintFlags {
            black: scope.iter().any(|arg| arg == "--black"),
            isort: scope
                .iter()
                .any(|arg| matches!(arg.as_str(), "--isort" | "--sort")),
            fix_mode: if explicit_fix {
                PythonFixMode::ExplicitFix
            } else {
                PythonFixMode::CheckOnly
            },
        };
        scope.retain(|arg| !matches!(arg.as_str(), "--black" | "--isort" | "--sort" | "--fix"));
        if explicit_fix && check_only {
            return Err(SoldrError::InvalidConfiguration {
                message: "lint: --fix conflicts with --check".into(),
            });
        }
        if mode == LintMode::Deps && python != PythonLintFlags::default() {
            return Err(SoldrError::Other(
                "lint: Python flags require the rust, all, or python suite".into(),
            ));
        }
        let ci_format = extract_ci_format(&mut scope)?;
        let check_filter = crate::lint_checks::extract_check_flags(&mut scope)?;
        let (explicit_targets, host_only) = extract_target_flags(&mut scope)?;
        if !matches!(mode, LintMode::Default | LintMode::Rust | LintMode::All)
            && (host_only
                || cross_dylint
                || remote_only_flag
                || sweep_mode == LintSweepMode::Full
                || !explicit_targets.is_empty())
        {
            return Err(SoldrError::Other(
                "lint: --target, --host-only, --cross-dylint, --remote-only, and --full are only valid for the rust or all suites".into(),
            ));
        }
        if mode == LintMode::Python {
            if let Some(arg) = scope.first() {
                return Err(SoldrError::Other(format!(
                    "lint python: unexpected argument {arg:?}"
                )));
            }
        }
        if host_only && cross_dylint {
            return Err(SoldrError::Other(
                "lint: --cross-dylint cannot be combined with --host-only".into(),
            ));
        }

        Ok(Self {
            mode,
            scope,
            ci_format,
            explicit_targets,
            host_only,
            cross_dylint,
            fmt_fix: false,
            check_only,
            remote_only: remote_only_flag,
            sweep_mode,
            python,
            check_filter,
        })
    }

    /// `soldr lint --ci-only [--ci-format F]` (soldr#4347).
    fn parse_ci_only(args: &[String]) -> Result<Self, SoldrError> {
        let mut rest: Vec<String> = args.iter().filter(|a| *a != "--ci-only").cloned().collect();
        let ci_format = extract_ci_format(&mut rest)?;
        if let Some(arg) = rest.first() {
            return Err(SoldrError::Other(format!(
                "lint --ci-only: unexpected argument {arg:?}; only --ci-format json|human is supported"
            )));
        }
        Ok(Self {
            mode: LintMode::Ci,
            scope: Vec::new(),
            ci_format,
            explicit_targets: Vec::new(),
            host_only: false,
            cross_dylint: false,
            fmt_fix: false,
            check_only: false,
            remote_only: false,
            sweep_mode: LintSweepMode::Orthogonal,
            python: PythonLintFlags::default(),
            check_filter: crate::lint_checks::CheckFilter::default(),
        })
    }

    /// Resolve additional cross-compile targets (`--host-only`, `--target`, or
    /// `[workspace.metadata.soldr].targets`), dropping the host triple (soldr#3378).
    fn resolve_cross_targets(&self) -> Result<Vec<String>, SoldrError> {
        if self.host_only {
            return Ok(Vec::new());
        }
        let raw = if !self.explicit_targets.is_empty() {
            self.explicit_targets
                .iter()
                .map(crate::core::TargetSpec::triple)
                .collect()
        } else {
            crate::cargo_metadata_soldr::declared_targets_from(&self.manifest_scope_dir()?)?
        };
        resolve_target_triples(&raw)
    }

    /// The manifest path/dir declared-target resolution should start from:
    /// `--manifest-path` out of the lint scope when present, else `cwd`.
    fn manifest_scope_dir(&self) -> Result<PathBuf, SoldrError> {
        let mut synthetic = Vec::with_capacity(self.scope.len() + 1);
        synthetic.push("check".to_string());
        synthetic.extend(self.scope.iter().cloned());
        if let Some(path) = soldr_core::cargo_args::CargoInvocation::parse(&synthetic).manifest_path
        {
            return Ok(path);
        }
        std::env::current_dir().map_err(|e| SoldrError::Other(format!("lint: cwd: {e}")))
    }

    /// The built-in steps as `(kind, label, argv)`, in today's order:
    /// fmt, host Clippy plus one Clippy per cross target, then Dylint.
    #[cfg(test)]
    fn rust_step_args(
        &self,
        all_features: bool,
        cross_targets: &[String],
        profile: Option<&crate::cargo_metadata_canonical::CanonicalProfile>,
        dylint_targets: Option<&[DylintTarget]>,
    ) -> Result<Vec<(LintStep, String, Vec<String>)>, SoldrError> {
        let input = RustStepBuildInput {
            scope: &self.scope,
            fmt_fix: self.fmt_fix,
            cross_dylint: self.cross_dylint,
            all_features,
            sweep_mode: self.sweep_mode,
            cross_targets,
            dylint_targets,
        };
        build_rust_step_args(&input, profile, LintMatrixStrategy::Standard)
    }

    /// The built-in steps for the unconfigured default (all of them).
    #[cfg(test)]
    fn rust_steps(
        &self,
        all_features: bool,
        cross_targets: &[String],
    ) -> Result<Vec<Vec<String>>, SoldrError> {
        Ok(self
            .rust_step_args(all_features, cross_targets, None, None)?
            .into_iter()
            .map(|(_, _, args)| args)
            .collect())
    }

    /// The rust-suite plan (soldr#3958): the declared built-ins in declared
    /// order (all of them when `[workspace.metadata.soldr.lint]` is absent),
    /// then the declared `extra` repo commands. Invalid metadata and missing
    /// extra tools fail here, before any step runs.
    async fn rust_plan(
        &self,
        all_features: bool,
        cross_targets: &[String],
    ) -> Result<Vec<PlannedStep>, SoldrError> {
        self.rust_plan_from(&self.manifest_scope_dir()?, all_features, cross_targets)
            .await
    }

    async fn rust_plan_from(
        &self,
        start: &std::path::Path,
        all_features: bool,
        cross_targets: &[String],
    ) -> Result<Vec<PlannedStep>, SoldrError> {
        let include_extras = !crate::core::flag(crate::remote_build::auto::WORKER_BUILD_ENV);
        self.rust_plan_from_with_extras(start, all_features, cross_targets, include_extras)
            .await
    }

    async fn rust_plan_from_with_extras(
        &self,
        start: &std::path::Path,
        all_features: bool,
        cross_targets: &[String],
        include_extras: bool,
    ) -> Result<Vec<PlannedStep>, SoldrError> {
        let (config, root) = crate::cargo_metadata_soldr::lint_config_from(start)?;
        let rust_only = self.mode == LintMode::Rust;
        let python_only = self.mode == LintMode::Python;
        let start_dir = if start.is_file() {
            start.parent().unwrap_or(start)
        } else {
            start
        };
        // soldr#5484: explicit `soldr lint rust` is strictly scoped to the
        // Rust workspace and must never invoke `shellcheck` or walk outside
        // the target workspace into an ambient parent directory or `.git`.
        let python_root = if rust_only {
            root.as_ref()
                .map(crate::core::WorkspaceRoot::as_path)
                .unwrap_or(start_dir)
                .to_path_buf()
        } else {
            lint_python::root_from(
                start,
                root.as_ref().map(crate::core::WorkspaceRoot::as_path),
            )?
        };
        let mut plan = Vec::new();
        if include_extras && matches!(self.mode, LintMode::Default | LintMode::All) {
            plan = crate::lint_gate::policy_steps(&python_root, &self.check_filter, &self.scope)?;
        }
        if self.check_filter.only_ci_steps()
            && matches!(self.mode, LintMode::Default | LintMode::All)
        {
            return crate::lint_checks::filter_steps_with_builtin_ci(
                plan,
                &self.check_filter,
                true,
            );
        }
        // A repo with no Cargo manifest at all but Python, shell, or ci.toml
        // files has no Rust steps to plan; a manifest without a lint table
        // keeps its Rust built-ins.
        let has_no_cargo = root.is_none()
            && !start.is_file()
            && crate::cargo_metadata_soldr::find_cargo_toml(start).is_none();
        let non_cargo_repo = !rust_only
            && has_no_cargo
            && (python_root.join("pyproject.toml").is_file()
                || lint_python::enabled(&python_root, &config)
                || !lint_shell::shell_files(&python_root).await.is_empty()
                || crate::lint_gate::has_ci_surface(&python_root));
        let ws_root = root
            .as_ref()
            .map(crate::core::WorkspaceRoot::as_path)
            .unwrap_or(&python_root);
        let BuiltinRustPlan {
            steps: built_ins,
            strategy,
        } = if python_only || non_cargo_repo {
            BuiltinRustPlan {
                steps: Vec::new(),
                strategy: LintMatrixStrategy::Standard,
            }
        } else {
            let input = RustStepBuildInput {
                scope: &self.scope,
                fmt_fix: self.fmt_fix,
                cross_dylint: self.cross_dylint,
                all_features,
                sweep_mode: self.sweep_mode,
                cross_targets,
                dylint_targets: config.dylint_targets.as_deref(),
            };
            resolve_builtin_rust_steps(start, ws_root, &input, include_extras).await?
        };
        append_configured_steps(
            &mut plan,
            &config,
            &built_ins,
            strategy,
            &python_root,
            self.mode,
            self.python,
        )
        .await?;
        if include_extras {
            let extra_root = root
                .as_ref()
                .map(crate::core::WorkspaceRoot::as_path)
                .unwrap_or(&python_root);
            self.append_repo_extras(&mut plan, &config, &python_root, extra_root, python_only)?;
        }
        let has_builtin_ci = matches!(
            self.mode,
            LintMode::Default | LintMode::Rust | LintMode::All
        );
        let selected = crate::lint_checks::filter_steps_with_builtin_ci(
            plan,
            &self.check_filter,
            has_builtin_ci,
        )?;
        // `--only` and `--skip` name the two passes, so they choose first.
        Ok(
            match crate::clippy_in_dylint::clippy_pass(&config, ws_root) {
                ClippyPass::InDylint => crate::clippy_in_dylint::fold_lint_steps(selected),
                ClippyPass::Separate => selected,
            },
        )
    }

    fn append_repo_extras(
        &self,
        plan: &mut Vec<PlannedStep>,
        config: &crate::cargo_metadata_soldr::LintConfig,
        python_root: &std::path::Path,
        extra_root: &std::path::Path,
        python_only: bool,
    ) -> Result<(), SoldrError> {
        if python_only {
            if config.steps.contains(&LintStep::Python) && lint_python::enabled(python_root, config)
            {
                let extras = config
                    .extra
                    .iter()
                    .filter(|command| {
                        lint_python::invokes(command, "ruff")
                            || lint_python::invokes(command, "pyrighter")
                            || lint_python::invokes(command, "basedpyright")
                    })
                    .cloned()
                    .collect::<Vec<_>>();
                plan.extend(
                    lint_steps::plan_extras(&extras, extra_root)?
                        .into_iter()
                        .map(|step| match step {
                            PlannedStep::Extra(extra) => PlannedStep::Python(extra),
                            PlannedStep::Cargo { .. }
                            | PlannedStep::Python(_)
                            | PlannedStep::Ci(_)
                            | PlannedStep::Check(_) => step,
                        }),
                );
            }
        } else {
            plan.extend(lint_steps::plan_extras(&config.extra, extra_root)?);
            plan.extend(crate::lint_checks::plan_checks(
                &config.checks,
                extra_root,
                self.python.fix_mode.fixes_declared_checks(),
            )?);
        }
        Ok(())
    }

    /// soldr#4006 / soldr#5816: locally (outside `--check`, `CI`, and Forge
    /// workers), reformat Rust and auto-apply Ruff isort + Black formatting
    /// before verification so style-only diffs never require a second run.
    fn apply_local_autofix(&mut self, ci_env: bool, worker_env: bool) {
        let local_autofix = !self.check_only && !ci_env && !worker_env;
        self.fmt_fix = local_autofix;
        if local_autofix && self.python.fix_mode == PythonFixMode::CheckOnly {
            self.python.fix_mode = PythonFixMode::AutoFormat;
        }
    }

    fn dependency_steps(&self) -> Result<Vec<Vec<String>>, SoldrError> {
        let (remaining, _) =
            soldr_core::cargo_args::strip_flag(&self.scope, "--manifest-path", true);
        if !remaining.is_empty() {
            return Err(SoldrError::Other(
                "lint deps accepts only an optional --manifest-path scope; dependency tools do not share Cargo package/feature flags".into(),
            ));
        }
        let trailing_bare_manifest_flags = self
            .scope
            .iter()
            .rev()
            .take_while(|arg| arg.as_str() == "--manifest-path")
            .count();
        if trailing_bare_manifest_flags % 2 == 1 {
            return Err(SoldrError::Other(
                "lint deps: --manifest-path requires a path".into(),
            ));
        }
        Ok(vec![
            prepend("deny", &["check"], &self.scope),
            prepend("audit", &[], &self.scope),
            prepend("machete", &[], &self.scope),
        ])
    }

    fn exhaustive_steps(&self) -> Result<Vec<Vec<String>>, SoldrError> {
        let mut scope = self.scope.clone();
        add_all_features(&mut scope)?;
        let mut udeps = vec!["udeps".into(), "--workspace".into(), "--all-targets".into()];
        udeps.extend(scope);
        Ok(vec![udeps, vec!["semver-checks".into()]])
    }
}

#[path = "lint_cmd_targets.rs"]
mod lint_cmd_targets;
use lint_cmd_targets::{extract_target_flags, resolve_target_triples};

fn prepend(subcommand: &str, fixed: &[&str], scope: &[String]) -> Vec<String> {
    let mut args = Vec::with_capacity(1 + fixed.len() + scope.len());
    args.extend(scope.iter().cloned());
    args.push(subcommand.into());
    args.extend(fixed.iter().map(|arg| (*arg).into()));
    args
}

/// soldr#4340: `--ci-format json|human` selects the CI policy scan's report
/// format for plain `soldr lint`; it is a Soldr flag, never a cargo flag.
fn extract_ci_format(scope: &mut Vec<String>) -> Result<OutputFormat, SoldrError> {
    let mut format = OutputFormat::Human;
    let mut index = 0;
    while index < scope.len() {
        let value = if scope[index] == "--ci-format" {
            let value = scope.get(index + 1).cloned().ok_or_else(|| {
                SoldrError::Other("lint: --ci-format requires a value (json or human)".into())
            })?;
            scope.drain(index..index + 2);
            value
        } else if let Some(value) = scope[index].strip_prefix("--ci-format=") {
            let value = value.to_string();
            scope.remove(index);
            value
        } else {
            index += 1;
            continue;
        };
        format = OutputFormat::parse(&value).ok_or_else(|| {
            SoldrError::Other(format!(
                "lint: unknown --ci-format {value:?}; expected json or human"
            ))
        })?;
    }
    Ok(format)
}

/// soldr#4340: the CI policy scan that plain `soldr lint` and
/// `soldr lint rust --attest` run first, failing fast before any compile.
pub(crate) fn ci_policy_gate(
    root: &std::path::Path,
    format: OutputFormat,
) -> Result<i32, SoldrError> {
    let code = lint_ci::gate(root, format)?;
    if code != 0 {
        crate::exit_guard::mark_spoke();
    }
    Ok(code)
}

pub(crate) async fn attestation_plan(
    root: &std::path::Path,
) -> Result<Vec<PlannedStep>, SoldrError> {
    let plan = LintPlan::parse(&["--check".into()])?;
    let targets = crate::cargo_metadata_soldr::declared_targets_from(root)?;
    plan.rust_plan_from(root, false, &resolve_target_triples(&targets)?)
        .await
}

/// soldr#5159: `lint <suite> --help` must not reach the policy scan.
fn help_requested(args: &[String]) -> bool {
    args.iter()
        .take_while(|arg| *arg != "--")
        .any(|arg| arg == "--help" || arg == "-h")
}

/// The `soldr lint --help` text, for `--help` after a suite name.
fn print_lint_help() -> Result<(), SoldrError> {
    let mut command = <crate::cli_args::Cli as clap::CommandFactory>::command();
    command.build();
    match command.find_subcommand_mut("lint") {
        Some(lint) => Ok(lint.print_long_help()?),
        None => Err(SoldrError::InvalidConfiguration {
            message: "lint: help text is unavailable".into(),
        }),
    }
}

async fn run_remote_only_lint_mode(
    cwd: &std::path::Path,
    args: &[String],
    plan: &LintPlan,
    cross_targets: &[String],
    policy: crate::front_door_policy::FrontDoorPolicy,
) -> Result<i32, SoldrError> {
    let host = crate::pyo3_detect::host_triple().to_owned();
    let mut all_targets = vec![host];
    all_targets.extend(cross_targets.iter().cloned());
    let effective_cross_dylint = if plan.cross_dylint {
        let env_cfg = attest_plan::scope::AttestPlanEnvConfig::from_env();
        match attest_plan::scope::decide_rust_plan_async(cwd, None, &all_targets, env_cfg).await {
            attest_plan::scope::RustPlanDecision::Compile {
                cross_dylint_skip_reason: Some(reason),
                ..
            } => {
                eprintln!("soldr lint --remote-only: {reason}");
                false
            }
            attest_plan::scope::RustPlanDecision::Compile {
                cross_dylint_skip_reason: None,
                ..
            }
            | attest_plan::scope::RustPlanDecision::UnchangedFastPath { .. } => true,
        }
    } else {
        false
    };
    crate::remote_build::auto::remote_only::run_remote_only_lint(
        args,
        policy.cache_enabled(),
        &all_targets,
        effective_cross_dylint,
    )
    .await
}

/// Canonicalize suite selectors once, before attestation and remote dispatch.
/// Check filters (`--only <check>`) and Cargo scope values stay in order.
fn normalize_suite(args: &[String]) -> Result<Cow<'_, [String]>, SoldrError> {
    let mut selection = None;
    let mut canonical = Vec::with_capacity(args.len());
    let mut changed = false;
    for arg in args {
        match arg.as_str() {
            "--just-python" | "--just-rust" => {
                if selection
                    .replace(arg.trim_start_matches("--just-"))
                    .is_some()
                {
                    return Err(SoldrError::InvalidConfiguration {
                        message: "lint: use just one of --just-python or --just-rust".into(),
                    });
                }
                changed = true;
            }
            "--skip-python" | "--skip-rust" => {
                canonical.push("--skip".to_owned());
                canonical.push(arg.trim_start_matches("--skip-").to_owned());
                changed = true;
            }
            "--python" | "--rust" | "--only-python" | "--only-rust" => {
                return Err(SoldrError::InvalidConfiguration {
                    message: format!("lint: use --just-python or --just-rust instead of {arg}"),
                });
            }
            _ => canonical.push(arg.clone()),
        }
    }
    if !changed {
        return Ok(Cow::Borrowed(args));
    }
    if let Some(suite) = selection {
        if canonical.first().is_some_and(|arg| !arg.starts_with('-'))
            || canonical
                .iter()
                .any(|arg| arg == "--ci-only" || arg == &format!("--skip={suite}"))
            || canonical
                .windows(2)
                .any(|pair| pair[0] == "--skip" && pair[1] == suite)
        {
            return Err(SoldrError::InvalidConfiguration {
                message: format!("lint: --just-{suite} conflicts with another suite selector"),
            });
        }
        canonical.insert(0, suite.into());
    }
    Ok(Cow::Owned(canonical))
}

pub(crate) async fn run_lint(
    args: &[String],
    policy: crate::front_door_policy::FrontDoorPolicy,
) -> Result<i32, SoldrError> {
    if help_requested(args) {
        print_lint_help()?;
        return Ok(0);
    }
    let canonical = normalize_suite(args)?;
    nightly::validate(&canonical)?;
    let args = canonical.as_ref();
    if args.first().is_some_and(|arg| arg == "attest-plan") {
        return attest_plan::run(&args[1..], policy).await;
    }
    if args.first().is_some_and(|arg| arg == "plan") {
        return crate::lint_attest::print_plan(&args[1..]);
    }
    if args.iter().any(|arg| arg == "--attest") {
        return crate::lint_attest::run(args, policy).await;
    }
    if args.first().is_some_and(|arg| arg == "gate") {
        return crate::lint_gate::run(&args[1..]).await;
    }
    let mut plan = LintPlan::parse(args)?;
    plan.apply_local_autofix(
        crate::core::flag("CI"),
        crate::core::flag(crate::remote_build::auto::WORKER_BUILD_ENV),
    );
    match plan.mode {
        LintMode::Default | LintMode::Rust => {
            let cwd = std::env::current_dir().map_err(|e| {
                SoldrError::Other(format!("lint: cannot resolve current directory: {e}"))
            })?;
            if plan.check_filter.includes_ci_policy() {
                let code = ci_policy_gate(&cwd, plan.ci_format)?;
                if code != 0 {
                    return Ok(code);
                }
            }
            if plan.check_filter.only_ci_steps() {
                let steps = plan.rust_plan(false, &[]).await?;
                if steps.is_empty() {
                    return Ok(0);
                }
                if cargo_front_door::porcelain_lint::requested() {
                    return lint_steps::run_porcelain(steps, policy).await;
                }
                return lint_steps::run_planned_steps(steps, policy).await;
            }
            // soldr#3378: resolved (and validated) before any compile starts.
            let cross_targets = plan.resolve_cross_targets()?;
            if crate::remote_build::auto::remote_only::remote_only_requested(plan.remote_only) {
                return run_remote_only_lint_mode(&cwd, args, &plan, &cross_targets, policy).await;
            }
            let mut steps = plan.rust_plan(false, &cross_targets).await?;
            if cargo_front_door::porcelain_lint::requested() {
                // soldr#3958: one folded summary for the whole plan.
                return lint_steps::run_porcelain(steps, policy).await;
            }
            if let Some(code) = try_remote_lint(args, &mut steps, policy).await? {
                return Ok(code);
            }
            lint_steps::run_planned_steps(steps, policy).await
        }
        LintMode::Python => {
            let steps = plan.rust_plan(false, &[]).await?;
            if cargo_front_door::porcelain_lint::requested() {
                return lint_steps::run_porcelain(steps, policy).await;
            }
            lint_steps::run_planned_steps(steps, policy).await
        }
        LintMode::Deps => {
            run_dependency_steps(plan.dependency_steps()?, policy.trust_inherited_env())
        }
        LintMode::Ci => run_ci_suite(plan.ci_format),
        LintMode::All => {
            // soldr#2038 — run the pure-filesystem CI policy scan first so a
            // policy violation fails fast without starting any compile.
            if plan.check_filter.includes_ci_policy() {
                let code = run_ci_suite(plan.ci_format)?;
                if code != 0 {
                    return Ok(code);
                }
            }
            // soldr#3378: resolved (and validated) before any compile starts.
            let cross_targets = plan.resolve_cross_targets()?;
            let code =
                lint_steps::run_planned_steps(plan.rust_plan(true, &cross_targets).await?, policy)
                    .await?;
            if code != 0 {
                return Ok(code);
            }
            let code =
                run_dependency_steps(plan.dependency_steps()?, policy.trust_inherited_env())?;
            if code != 0 {
                return Ok(code);
            }
            lint_steps::run_compile_steps(plan.exhaustive_steps()?, policy).await
        }
    }
}

fn split_extra_steps(steps: &mut Vec<PlannedStep>) -> Vec<PlannedStep> {
    let mut extras = Vec::new();
    let mut index = 0;
    while index < steps.len() {
        if matches!(
            steps[index],
            PlannedStep::Extra(_) | PlannedStep::Ci(_) | PlannedStep::Check(_)
        ) {
            extras.push(steps.remove(index));
        } else {
            index += 1;
        }
    }
    extras
}

async fn try_remote_lint(
    args: &[String],
    steps: &mut Vec<PlannedStep>,
    policy: crate::front_door_policy::FrontDoorPolicy,
) -> Result<Option<i32>, SoldrError> {
    let Some(worker) =
        crate::remote_build::auto::LintWorker::connect(args, policy.cache_enabled()).await?
    else {
        return Ok(None);
    };
    if steps
        .first()
        .is_some_and(|step| step.label() == lint_steps::FMT_FIX_LABEL)
    {
        let code = lint_steps::run_planned_steps(vec![steps.remove(0)], policy).await?;
        if code != 0 {
            return Ok(Some(code));
        }
    }
    let extras = split_extra_steps(steps);
    match worker.run(args).await? {
        Some(0) if !extras.is_empty() => {
            Ok(Some(lint_steps::run_planned_steps(extras, policy).await?))
        }
        Some(code) => Ok(Some(code)),
        None => {
            steps.extend(extras);
            Ok(None)
        }
    }
}

/// Run the `ci` policy suite (soldr#2038). Pure filesystem scan over the
/// current directory: no cargo front door, no compiler cache, no workspace
/// requirement.
fn run_ci_suite(format: OutputFormat) -> Result<i32, SoldrError> {
    let root = std::env::current_dir().map_err(|e| {
        SoldrError::Other(format!("lint ci: cannot resolve current directory: {e}"))
    })?;
    let code = lint_ci::run(&root, format)?;
    // The suite always renders a report (findings or a clean summary), so a
    // non-zero exit is never unexplained — suppress the exit-guard's #2024
    // "soldr emitted no diagnostic" annotation.
    crate::exit_guard::mark_spoke();
    Ok(code)
}

pub(crate) fn dependency_step_command(
    soldr: &std::path::Path,
    args: &[String],
    trust_inherited_soldr_env: bool,
) -> Command {
    use soldr_cli_build::tools::soldr::{
        EnvTrust, SoldrOptions, SoldrRequest, SoldrTool, WrapperPolicy,
    };
    let options = SoldrOptions::new(soldr).with_env_trust(if trust_inherited_soldr_env {
        EnvTrust::TrustInherited
    } else {
        EnvTrust::Isolated
    });
    let mut command = SoldrTool::new(options).plan_command(SoldrRequest::CargoStep {
        args,
        preserve_dylint_scope: false,
        inherit_process_group: false,
        wrapper: WrapperPolicy::RemoveOwned,
    });
    cargo_front_door::configure_cargo_child_for_timeout(&mut command);
    command.env_key(crate::core::EnvKey::SoldrInternalInheritProcessGroup, "1");
    command
}

fn run_dependency_steps(
    steps: Vec<Vec<String>>,
    trust_inherited_soldr_env: bool,
) -> Result<i32, SoldrError> {
    let soldr = current_soldr_binary()?;
    let mut children = Vec::with_capacity(steps.len());
    for args in steps {
        let label = format!("cargo {}", args.join(" "));
        let mut command = dependency_step_command(&soldr, &args, trust_inherited_soldr_env);
        crate::exit_guard::mark_spoke(); // soldr#2726: inherited stdio
        let spawn_guard = crate::core::spawn_exclusion::spawn_shared(); // soldr#3098
        let child = command.spawn();
        drop(spawn_guard);
        let child = child.map_err(|error| {
            SoldrError::Other(format!(
                "lint deps: failed to start child Soldr process for `{label}`: {error}"
            ))
        })?;
        children.push((label, child));
    }
    wait_for_parallel_children(&mut children)
}

/// Waits for every `(label, child)` pair, reporting each child's exit on
/// stderr as it completes. The per-leg line is diagnostic load-bearing, not
/// decoration: soldr#2589's Windows lane loses one dependency-check
/// invocation while `lint deps` still exits 0, and without the observed
/// pid + exit status per leg a recurrence cannot distinguish "child ran and
/// its effects vanished" from "child never ran but reported success".
fn wait_for_parallel_children(children: &mut [(String, Child)]) -> Result<i32, SoldrError> {
    let mut reported = vec![false; children.len()];
    loop {
        let mut complete = 0;
        for index in 0..children.len() {
            let (label, child) = &mut children[index];
            if let Some(status) = child.try_wait()? {
                complete += 1;
                if !reported[index] {
                    reported[index] = true;
                    eprintln!(
                        "soldr: lint deps: `{label}` (pid {}) exited with {status}",
                        child.id()
                    );
                }
                if !status.success() {
                    let failed_id = child.id();
                    for (other_label, other) in children.iter_mut() {
                        if other.id() != failed_id {
                            // soldr#2605: this outcome used to be discarded. A
                            // cancellation that only reached the direct child
                            // leaves a descendant running -- and holding the
                            // stdio it inherited -- while this loop still
                            // reports a clean cancel. Five sightings produced
                            // no evidence beyond a wall-clock number because
                            // nothing here ever said which kind of kill it got.
                            match cargo_front_door::kill_cargo_process_tree(other) {
                                Ok(kind) => eprintln!(
                                    "soldr: lint deps: `{other_label}` (pid {}) {kind}",
                                    other.id()
                                ),
                                Err(error) => eprintln!(
                                    "soldr: lint deps: `{other_label}` (pid {}) could not be                                      terminated: {error}",
                                    other.id()
                                ),
                            }
                            if let Ok(other_status) =
                                crate::platform::wait::wait_for(other, crate::platform::wait::PROBE)
                            {
                                eprintln!(
                                    "soldr: lint deps: `{other_label}` (pid {}) canceled with {other_status}",
                                    other.id()
                                );
                            }
                        }
                    }
                    return Ok(status.code().unwrap_or(1));
                }
            }
        }
        if complete == children.len() {
            return Ok(0);
        }
        std::thread::sleep(Duration::from_millis(20));
    }
}

#[cfg(test)]
#[path = "lint_cmd_tests.rs"]
mod tests;
