//! Matrix strategy selection, built-in Rust step-argument builders, and
//! configured step ordering for `soldr lint` (soldr#1721, soldr#3378,
//! soldr#5479).

use crate::cargo_front_door;
use crate::cargo_metadata_soldr::{DylintTarget, LintConfig, LintStep};
use crate::core::SoldrError;
use crate::lint_cmd::attest_plan;
use crate::lint_invocation::{
    build_dylint_steps, parse_target_spec, CargoLintInvocation, LintCargoTool, TargetKindScope,
};
use crate::lint_python::{self, PythonLintFlags};
use crate::lint_shell;
use crate::lint_steps::{self, PlannedStep};
use std::path::Path;

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum LintMatrixStrategy {
    /// Standard per-target `--workspace --all-targets` steps (explicit scope,
    /// `--full`, non-default canonical profile, or non-soldr-platform workspace).
    Standard,
    /// Orthogonal Clippy (#4779), declarative `dylint_targets` (#4776), Linux
    /// target batching, and longest-first scheduling for both local `soldr lint`
    /// and remote Forge worker lint (soldr#5479, soldr#5558).
    OrthogonalBatched { kernal_api_changed: bool },
}

#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(crate) enum LintSweepMode {
    #[default]
    Orthogonal,
    Full,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum LintExecutionOrigin {
    Local,
    ForgeWorker,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum WorkspacePlatformLayout {
    Generic,
    SoldrPlatform { kernal_api_changed: bool },
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum LintSweepKind {
    DefaultUnscoped,
    ExplicitOrFull,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) struct LintMatrixStrategyInput {
    pub(crate) origin: LintExecutionOrigin,
    pub(crate) layout: WorkspacePlatformLayout,
    pub(crate) sweep: LintSweepKind,
}

pub(crate) fn select_lint_matrix_strategy(input: LintMatrixStrategyInput) -> LintMatrixStrategy {
    match (input.origin, input.layout, input.sweep) {
        (
            LintExecutionOrigin::Local | LintExecutionOrigin::ForgeWorker,
            WorkspacePlatformLayout::SoldrPlatform { kernal_api_changed },
            LintSweepKind::DefaultUnscoped,
        ) => LintMatrixStrategy::OrthogonalBatched { kernal_api_changed },
        (
            LintExecutionOrigin::Local | LintExecutionOrigin::ForgeWorker,
            WorkspacePlatformLayout::Generic | WorkspacePlatformLayout::SoldrPlatform { .. },
            LintSweepKind::DefaultUnscoped | LintSweepKind::ExplicitOrFull,
        ) => LintMatrixStrategy::Standard,
    }
}

/// True when `[workspace.metadata.soldr.cargo]` leaves package, feature,
/// dev-target, and Clippy flag selection at the standard workspace defaults
/// compatible with `OrthogonalBatched` (soldr#5558).
pub(crate) fn is_default_canonical_profile(
    profile: &crate::cargo_metadata_canonical::CanonicalProfile,
) -> bool {
    use crate::cargo_metadata_canonical::{CanonicalFeatures, CanonicalPackages};
    profile.packages == CanonicalPackages::Workspace
        && profile.exclude.is_empty()
        && profile.features == CanonicalFeatures::Explicit(Vec::new())
        && profile.default_features
        && profile.dev_targets
        && (profile.clippy_args.is_empty() || profile.clippy_args == ["-D", "warnings"])
}

pub(super) struct BuiltinRustPlan {
    pub(super) steps: Vec<(LintStep, String, Vec<String>)>,
    pub(super) strategy: LintMatrixStrategy,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(super) enum LintMode {
    /// Plain `soldr lint [flags]` (no explicit suite selector): runs the repo's
    /// configured default suite (Rust + Python + Shell + extras + checks).
    Default,
    /// Explicit `soldr lint rust`: strictly scoped to the Rust workspace
    /// (fmt, clippy, dylint, plus declared extras/checks); never invokes
    /// `shellcheck` or walks outside the target workspace (soldr#5484).
    Rust,
    Python,
    Deps,
    /// soldr#2038 — CI/build-surface policy suite (`soldr lint ci`).
    Ci,
    All,
}

pub(super) struct RustStepBuildInput<'a> {
    pub(super) scope: &'a [String],
    pub(super) fmt_fix: bool,
    pub(super) cross_dylint: bool,
    pub(super) all_features: bool,
    pub(super) sweep_mode: LintSweepMode,
    pub(super) cross_targets: &'a [String],
    pub(super) dylint_targets: Option<&'a [DylintTarget]>,
}

#[cfg(test)]
pub(super) fn build_rust_step_args(
    input: &RustStepBuildInput<'_>,
    profile: Option<&crate::cargo_metadata_canonical::CanonicalProfile>,
    strategy: LintMatrixStrategy,
) -> Result<Vec<(LintStep, String, Vec<String>)>, SoldrError> {
    build_rust_step_args_with_config_target(input, profile, strategy, None)
}

pub(super) fn build_rust_step_args_with_config_target(
    input: &RustStepBuildInput<'_>,
    profile: Option<&crate::cargo_metadata_canonical::CanonicalProfile>,
    strategy: LintMatrixStrategy,
    cargo_config_target: Option<&str>,
) -> Result<Vec<(LintStep, String, Vec<String>)>, SoldrError> {
    let mut compiler_scope = input.scope.to_vec();
    if input.all_features && profile.is_none() {
        add_all_features(&mut compiler_scope)?;
    }

    let mut fmt = vec!["fmt".into(), "--all".into()];
    fmt.extend(fmt_compatible_scope(input.scope));
    fmt.extend(["--".into(), "--check".into()]);

    let mut steps = Vec::new();
    if input.fmt_fix {
        let mut fix = vec!["fmt".into(), "--all".into()];
        fix.extend(fmt_compatible_scope(input.scope));
        fix.extend(["--".into(), "-l".into()]);
        steps.push((LintStep::Fmt, lint_steps::FMT_FIX_LABEL.to_string(), fix));
    }
    steps.push((LintStep::Fmt, "fmt".to_string(), fmt));

    if let LintMatrixStrategy::OrthogonalBatched { kernal_api_changed } = strategy {
        let host = crate::pyo3_detect::host_triple();
        let host_target_mode = profile.map_or_else(
            || {
                // ADV-7-12: when `.cargo/config.toml` sets `[build].target = "<host>"`,
                // emit explicit `--target <host>` so lint steps match Cargo's
                // `target/<host>/` layout and `-C metadata` hashes.
                if cargo_config_target
                    .is_some_and(|t| crate::target_lifecycle::target_matches_host(t, host))
                {
                    crate::cargo_metadata_canonical::CanonicalTarget::ExplicitHost
                } else {
                    crate::cargo_metadata_canonical::CanonicalTarget::Implicit
                }
            },
            |p| p.target,
        );
        steps.extend(attest_plan::build_worker_rust_steps(
            host,
            input.cross_targets,
            input.dylint_targets,
            input.cross_dylint,
            kernal_api_changed,
            host_target_mode,
        ));
        return Ok(steps);
    }

    let primary_target = if profile.is_none() {
        cargo_config_target
    } else {
        None
    };
    let clippy = lint_clippy_args(profile, &compiler_scope, primary_target)?;
    steps.push((LintStep::Clippy, "clippy".to_string(), clippy));

    // soldr#3378: one additional Clippy pass per declared/explicit cross
    // target, each landing under cargo's own `target/<triple>/`
    // subdirectory so the host tree's fingerprints stay untouched.
    for target in input.cross_targets {
        let cross_clippy = lint_clippy_args(profile, &compiler_scope, Some(target))?;
        steps.push((
            LintStep::Clippy,
            format!("clippy --target {target}"),
            cross_clippy,
        ));
    }

    // soldr#3930 / soldr#4537: a workspace whose Dylint is pre-expansion
    // (it forbids `#[cfg]` outside the platform boundary) cannot be linted
    // with `--all-targets`, because test and bench targets are full of it.
    // Precedence: explicit CLI target selectors > declarative
    // `[workspace.metadata.soldr.lint].dylint_targets` > `--all-targets`.
    for (label, args) in build_dylint_steps(
        input.scope,
        &compiler_scope,
        input.cross_targets,
        input.cross_dylint,
        profile,
        input.dylint_targets,
        has_target_selector,
    )? {
        steps.push((LintStep::Dylint, label, args));
    }

    Ok(steps)
}

pub(super) async fn resolve_builtin_rust_steps(
    start: &Path,
    ws_root: &Path,
    input: &RustStepBuildInput<'_>,
    include_extras: bool,
) -> Result<BuiltinRustPlan, SoldrError> {
    let origin = if include_extras {
        LintExecutionOrigin::Local
    } else {
        LintExecutionOrigin::ForgeWorker
    };
    let profile = crate::cargo_metadata_canonical::profile_from(start)?;
    let layout = if ws_root.join("crates/soldr-platform/Cargo.toml").is_file() {
        WorkspacePlatformLayout::SoldrPlatform {
            kernal_api_changed: attest_plan::scope::kernal_api_changed_in_workspace(ws_root).await,
        }
    } else {
        WorkspacePlatformLayout::Generic
    };
    let profile_compatible = profile
        .as_ref()
        .is_none_or(|(p, _)| is_default_canonical_profile(p));
    let sweep = if input.scope.is_empty()
        && profile_compatible
        && input.sweep_mode == LintSweepMode::Orthogonal
        && !attest_plan::scope::full_sweep_requested()
        && !input.all_features
    {
        LintSweepKind::DefaultUnscoped
    } else {
        LintSweepKind::ExplicitOrFull
    };
    let strategy = select_lint_matrix_strategy(LintMatrixStrategyInput {
        origin,
        layout,
        sweep,
    });
    let cargo_config_target = crate::target_lifecycle::cargo_config_build_target(ws_root);
    let steps = build_rust_step_args_with_config_target(
        input,
        profile.as_ref().map(|(profile, _)| profile),
        strategy,
        cargo_config_target.as_deref(),
    )?;
    Ok(BuiltinRustPlan { steps, strategy })
}

pub(super) async fn append_configured_steps(
    plan: &mut Vec<PlannedStep>,
    config: &LintConfig,
    built_ins: &[(LintStep, String, Vec<String>)],
    strategy: LintMatrixStrategy,
    python_root: &Path,
    mode: LintMode,
    python_flags: PythonLintFlags,
) -> Result<(), SoldrError> {
    let python_only = mode == LintMode::Python;
    let rust_only = mode == LintMode::Rust;
    let preserve_ranked_compile_wave =
        matches!(strategy, LintMatrixStrategy::OrthogonalBatched { .. })
            && config.steps.contains(&LintStep::Clippy)
            && config.steps.contains(&LintStep::Dylint);
    let mut emitted_ranked_compile_wave = false;
    for kind in &config.steps {
        if *kind == LintStep::Python && !rust_only {
            plan.extend(lint_python::plan(python_root, config, python_flags)?);
        }
        if *kind == LintStep::Shell && !python_only && !rust_only {
            plan.extend(lint_shell::plan(python_root, config).await?);
        }
        if preserve_ranked_compile_wave && matches!(kind, LintStep::Clippy | LintStep::Dylint) {
            if !emitted_ranked_compile_wave {
                emitted_ranked_compile_wave = true;
                plan.extend(
                    built_ins
                        .iter()
                        .filter(|(step, _, _)| matches!(step, LintStep::Clippy | LintStep::Dylint))
                        .map(|(_, label, args)| PlannedStep::Cargo {
                            label: label.clone(),
                            args: args.clone(),
                        }),
                );
            }
            continue;
        }
        plan.extend(built_ins.iter().filter(|(step, _, _)| step == kind).map(
            |(_, label, args)| PlannedStep::Cargo {
                label: label.clone(),
                args: args.clone(),
            },
        ));
    }
    Ok(())
}

pub(super) fn lint_clippy_args(
    profile: Option<&crate::cargo_metadata_canonical::CanonicalProfile>,
    scope: &[String],
    target: Option<&str>,
) -> Result<Vec<String>, SoldrError> {
    if let Some(profile) = profile {
        let mut profile = profile.clone();
        if target.is_some() {
            profile.target = crate::cargo_metadata_canonical::CanonicalTarget::ExplicitHost;
        }
        let host = crate::core::TargetTriple::host()?.triple();
        return Ok(cargo_front_door::canonical::scoped_args(
            &profile,
            cargo_front_door::canonical::CompilingVerb::Clippy,
            target.unwrap_or(&host),
            scope,
        ));
    }
    let inv = CargoLintInvocation::from_scope(
        LintCargoTool::Clippy,
        scope,
        TargetKindScope::AllTargets,
        target.and_then(parse_target_spec),
        vec!["-D".into(), "warnings".into()],
    );
    Ok(inv.to_cargo_args())
}

/// Does this cargo scope name the targets to build?
///
/// The Dylint stage widens an unscoped call to `--all-targets`; a scope that
/// already selects targets (`--lib --bins` for a pre-expansion boundary lint,
/// soldr#3930) must be passed through as given, never widened. Both the bare
/// and the `--flag=value` spellings count.
pub(super) fn has_target_selector(scope: &[String]) -> bool {
    const SELECTORS: [&str; 10] = [
        "--lib",
        "--bins",
        "--bin",
        "--tests",
        "--test",
        "--benches",
        "--bench",
        "--examples",
        "--example",
        "--all-targets",
    ];
    scope.iter().any(|arg| {
        let flag = arg.split('=').next().unwrap_or(arg.as_str());
        SELECTORS.contains(&flag)
    })
}

pub(super) fn fmt_compatible_scope(scope: &[String]) -> Vec<String> {
    let mut out = Vec::new();
    let mut index = 0;
    while index < scope.len() {
        let arg = &scope[index];
        if arg == "--manifest-path" || arg == "--package" || arg == "-p" {
            out.push(arg.clone());
            if let Some(value) = scope.get(index + 1) {
                out.push(value.clone());
                index += 1;
            }
        } else if arg.starts_with("--manifest-path=") || arg.starts_with("--package=") {
            out.push(arg.clone());
        }
        index += 1;
    }
    out
}

pub(super) fn add_all_features(scope: &mut Vec<String>) -> Result<(), SoldrError> {
    if scope.iter().any(|arg| arg == "--no-default-features") {
        return Err(SoldrError::Other(
            "lint all always validates every feature and cannot be combined with --no-default-features".into(),
        ));
    }
    if !scope.iter().any(|arg| arg == "--all-features") {
        scope.push("--all-features".into());
    }
    Ok(())
}

#[cfg(test)]
mod adv_7_12_tests {
    use super::*;

    #[test]
    fn cargo_config_build_target_propagates_to_standard_clippy_step() {
        let input = RustStepBuildInput {
            scope: &[],
            fmt_fix: false,
            cross_dylint: false,
            all_features: false,
            sweep_mode: LintSweepMode::Orthogonal,
            cross_targets: &[],
            dylint_targets: None,
        };
        let steps = build_rust_step_args_with_config_target(
            &input,
            None,
            LintMatrixStrategy::Standard,
            Some("x86_64-unknown-linux-gnu"),
        )
        .expect("build steps");
        let clippy = steps
            .iter()
            .find(|(kind, label, _)| *kind == LintStep::Clippy && label == "clippy")
            .expect("clippy step");
        assert!(
            clippy
                .2
                .windows(2)
                .any(|w| w == ["--target", "x86_64-unknown-linux-gnu"]),
            "ADV-7-12: .cargo/config.toml [build].target must reach lint clippy args: {:?}",
            clippy.2
        );
    }
}
