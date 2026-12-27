//! Single scheduled attestation plan for `./push` (soldr#4493).
//!
//! Replaces `ci/push_lint.py`'s multi-process fan-out (18 separate `soldr cargo`
//! invocations) with one unified plan inside `soldr`:
//! - resolves workspace scope and declared targets once,
//! - shares target stdlib preparation and the embedded `soldr-daemon` + zccache
//!   store across one bounded-parallel wave with disjoint cross-target dirs,
//! - optionally overlaps local repository guards and conditional Python checks,
//! - emits a versioned JSON report retaining every required gate's outcome, and
//! - strictly refuses authorization if any required gate failed, was skipped,
//!   was missing, or had a scope mismatch.

use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::io::Write as _;
use std::path::{Path, PathBuf};
use std::process::Command;
use std::time::Instant;

use serde::{Deserialize, Serialize};

use crate::core::SoldrError;
use crate::lint_steps::{self, PlannedStep};
use crate::lint_steps_parallel;
use crate::remote_build::attestation_v2::{
    step_evidence_from_cargo, step_matches_push_scope, StepEvidence, StepStatus,
};

#[path = "lint_attest_steps.rs"]
mod plan_steps;
#[path = "lint_attest_scope.rs"]
pub(crate) mod scope;

#[cfg(test)]
pub(crate) use plan_steps::python_lint_steps;

pub(crate) const PLAN_SCHEMA_VERSION: u32 = 1;

#[derive(Debug, Default, Clone, PartialEq, Eq)]
#[expect(clippy::struct_excessive_bools, reason = "baseline, soldr#5136")]
pub(crate) struct AttestPlanOptions {
    pub(crate) explain_plan: bool,
    pub(crate) json: bool,
    pub(crate) report_out: Option<PathBuf>,
    pub(crate) base_ref: Option<String>,
    pub(crate) with_guards: bool,
    pub(crate) python_changed: Option<bool>,
    pub(crate) with_python_tests: bool,
    pub(crate) remote_only: bool,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub(crate) enum PlanStepKind {
    RustCompile,
    Format,
    Guard,
    PythonLint,
    PythonTest,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) struct AttestPlanStep {
    pub(crate) gate: String,
    pub(crate) kind: PlanStepKind,
    pub(crate) label: String,
    pub(crate) tool: String,
    pub(crate) target: String,
    pub(crate) argv: Vec<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub(crate) covered_gates: Vec<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) struct AttestationPlan {
    pub(crate) schema_version: u32,
    pub(crate) host: String,
    pub(crate) targets: Vec<String>,
    pub(crate) required_gates: Vec<String>,
    pub(crate) steps: Vec<AttestPlanStep>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) rust_unchanged_reason: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub(crate) cross_dylint_skip_reason: Option<String>,
    #[serde(default, skip_serializing_if = "Vec::is_empty")]
    pub(crate) proof_covered_gates: Vec<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) struct AttestationPlanReport {
    pub(crate) schema_version: u32,
    pub(crate) host: String,
    pub(crate) targets: Vec<String>,
    pub(crate) required_gates: Vec<String>,
    pub(crate) steps: Vec<StepEvidence>,
    pub(crate) failed_gates: Vec<String>,
    pub(crate) skipped_gates: Vec<String>,
    pub(crate) missing_gates: Vec<String>,
    pub(crate) scope_mismatched_gates: Vec<String>,
    pub(crate) authorized: bool,
    pub(crate) exit_code: i32,
}

impl AttestPlanOptions {
    pub(crate) fn parse(args: &[String]) -> Result<Self, SoldrError> {
        let mut opts = Self::default();
        let mut index = 0;
        while index < args.len() {
            match args[index].as_str() {
                "--explain-plan" => opts.explain_plan = true,
                "--with-guards" => opts.with_guards = true,
                "--python-changed" => opts.python_changed = Some(true),
                "--python-unchanged" => opts.python_changed = Some(false),
                "--with-python-tests" => opts.with_python_tests = true,
                "--remote-only" => opts.remote_only = true,
                "--format" => {
                    let value = args.get(index + 1).ok_or_else(|| {
                        SoldrError::Other(
                            "lint attest-plan: --format requires json or human".into(),
                        )
                    })?;
                    opts.json = parse_format(value)?;
                    index += 1;
                }
                arg if arg.starts_with("--format=") => {
                    let value = &arg["--format=".len()..];
                    opts.json = parse_format(value)?;
                }
                "--report-out" => {
                    let value = args.get(index + 1).ok_or_else(|| {
                        SoldrError::Other("lint attest-plan: --report-out requires a path".into())
                    })?;
                    opts.report_out = Some(PathBuf::from(value));
                    index += 1;
                }
                arg if arg.starts_with("--report-out=") => {
                    opts.report_out = Some(PathBuf::from(&arg["--report-out=".len()..]));
                }
                "--base-ref" => {
                    let value = args.get(index + 1).ok_or_else(|| {
                        SoldrError::Other("lint attest-plan: --base-ref requires a git ref".into())
                    })?;
                    opts.base_ref = Some(value.clone());
                    index += 1;
                }
                arg if arg.starts_with("--base-ref=") => {
                    opts.base_ref = Some(arg["--base-ref=".len()..].to_owned());
                }
                other => {
                    return Err(SoldrError::Other(format!(
                        "lint attest-plan: unknown argument {other:?}"
                    )));
                }
            }
            index += 1;
        }
        Ok(opts)
    }
}

fn parse_format(value: &str) -> Result<bool, SoldrError> {
    crate::core::OutputFormat::parse_strict(value)
        .map(crate::core::OutputFormat::is_json)
        .ok_or_else(|| {
            SoldrError::Other(format!(
                "lint attest-plan: unknown --format {value:?}; expected json or human"
            ))
        })
}

/// Construct the canonical ordered attestation plan for a workspace root.
pub(crate) fn build_plan(
    root: &Path,
    host: &str,
    opts: &AttestPlanOptions,
) -> Result<AttestationPlan, SoldrError> {
    let ordered = resolve_ordered_targets(root, host)?;
    let env_cfg = scope::AttestPlanEnvConfig::from_env();
    let full_sweep = env_cfg.full_sweep;
    let decision = scope::decide_rust_plan(root, opts.base_ref.as_deref(), &ordered, env_cfg);
    build_plan_with_decision(root, host, opts, ordered, full_sweep, decision)
}

/// Build the orthogonal + batched Rust compile steps for a Forge remote lint
/// worker (soldr#5479), reusing the exact `#4779` Clippy scopes, `#4776`
/// declarative `dylint_targets`, Linux cross-target batching, and longest-first
/// ordering used by `soldr lint attest-plan`.
pub(crate) fn build_worker_rust_steps(
    host: &str,
    cross_targets: &[String],
    dylint_targets: Option<&[crate::cargo_metadata_soldr::DylintTarget]>,
    cross_dylint: bool,
    kernal_api_changed: bool,
) -> Vec<(crate::cargo_metadata_soldr::LintStep, String, Vec<String>)> {
    use crate::cargo_metadata_soldr::{DylintTarget, LintStep};

    let mut ordered = Vec::with_capacity(1 + cross_targets.len());
    ordered.push(host.to_owned());
    for target in cross_targets {
        if target != host && !ordered.contains(target) {
            ordered.push(target.clone());
        }
    }
    let (dylint_ws_scope, dylint_ws_flags) = match dylint_targets {
        Some(targets) if !targets.is_empty() => {
            let flags: Vec<String> = targets.iter().map(|t| t.cargo_flag().to_owned()).collect();
            let ws_scope = if targets.contains(&DylintTarget::AllTargets) {
                scope::CargoScope::all_targets()
            } else if targets == [DylintTarget::Lib] {
                scope::CargoScope {
                    packages: Vec::new(),
                    selection: scope::TargetSelection::LibOnly,
                }
            } else {
                scope::CargoScope::lib_bins()
            };
            (ws_scope, flags)
        }
        _ => (
            scope::CargoScope::all_targets(),
            vec!["--all-targets".into()],
        ),
    };
    let inputs = plan_steps::RustCompilePlanInputs {
        ordered: &ordered,
        host,
        full: false,
        kernal_api_changed,
        dylint_ws_scope: &dylint_ws_scope,
        dylint_ws_flags: &dylint_ws_flags,
        skip_cross_dylint: !cross_dylint,
    };
    let mut steps = Vec::new();
    let mut required_gates = Vec::new();
    let mut proof_covered_gates = Vec::new();
    plan_steps::push_rust_compile_steps(
        &inputs,
        &mut steps,
        &mut required_gates,
        &mut proof_covered_gates,
    );
    steps
        .into_iter()
        .map(|step| {
            let kind = if step.tool == scope::RustLintTool::Dylint.wire() {
                LintStep::Dylint
            } else {
                LintStep::Clippy
            };
            (kind, step.label, step.argv)
        })
        .collect()
}

pub(crate) fn build_plan_with_decision(
    root: &Path,
    host: &str,
    opts: &AttestPlanOptions,
    ordered: Vec<String>,
    full: bool,
    decision: scope::RustPlanDecision,
) -> Result<AttestationPlan, SoldrError> {
    let mut steps = Vec::new();
    let mut required_gates = Vec::new();
    let mut rust_unchanged_reason = None;
    let mut cross_dylint_skip_reason = None;
    let mut proof_covered_gates = Vec::new();

    match decision {
        scope::RustPlanDecision::UnchangedFastPath { base_sha, trust } => {
            required_gates.push(scope::RUST_UNCHANGED_GATE.to_owned());
            let base_desc = match trust {
                scope::BaseTrust::CryptographicTrailers => format!("verified base {base_sha}"),
                scope::BaseTrust::ProtectedDefaultBranch { ref_name } => {
                    format!("protected base {base_sha} ({ref_name})")
                }
            };
            rust_unchanged_reason = Some(format!(
                "0 Rust/build/include_str! inputs changed vs {base_desc}"
            ));
        }
        scope::RustPlanDecision::Compile {
            cross_dylint_skip_reason: skip_reason,
            kernal_api_changed,
        } => {
            let (dylint_ws_scope, dylint_ws_flags) = scope::dylint_workspace_scope_from(root)?;
            let inputs = plan_steps::RustCompilePlanInputs {
                ordered: &ordered,
                host,
                full,
                kernal_api_changed,
                dylint_ws_scope: &dylint_ws_scope,
                dylint_ws_flags: &dylint_ws_flags,
                skip_cross_dylint: skip_reason.is_some(),
            };
            plan_steps::push_rust_compile_steps(
                &inputs,
                &mut steps,
                &mut required_gates,
                &mut proof_covered_gates,
            );
            plan_steps::push_format_step(&mut steps, &mut required_gates);
            cross_dylint_skip_reason = skip_reason;
        }
    }
    plan_steps::push_local_gate_steps(root, opts, &mut steps, &mut required_gates);
    Ok(AttestationPlan {
        schema_version: PLAN_SCHEMA_VERSION,
        host: host.to_owned(),
        targets: ordered,
        required_gates,
        steps,
        rust_unchanged_reason,
        cross_dylint_skip_reason,
        proof_covered_gates,
    })
}

fn resolve_ordered_targets(root: &Path, host: &str) -> Result<Vec<String>, SoldrError> {
    let declared = crate::cargo_metadata_soldr::declared_targets_from(root)?;
    let mut resolved = Vec::with_capacity(declared.len().max(1));
    for raw in &declared {
        let triple = crate::target_alias::resolve_soldr_target_for_host(raw, host)
            .map_err(|err| err.into_soldr_error(crate::target_alias::TargetSurface::Lint))?
            .rust_triple
            .triple();
        if !resolved.contains(&triple) {
            resolved.push(triple);
        }
    }
    if resolved.is_empty() {
        resolved.push(host.to_owned());
    }
    // Order matches `ci/push_rust_lint.py`: host first, then remaining declared targets.
    let mut ordered = Vec::with_capacity(resolved.len());
    if resolved.iter().any(|t| t == host) {
        ordered.push(host.to_owned());
    }
    for target in &resolved {
        if target != host {
            ordered.push(target.clone());
        }
    }
    Ok(ordered)
}

/// The Python trees CI's Lint job formats and checks (`ci/local_gate.py`
/// `PY_DIRS`, `./lint`). Vendored and fixture trees stay out, so the attested
/// gate and the hosted gate judge the same files.
pub(crate) const PY_DIRS: [&str; 7] = [
    "src",
    "tests",
    ".github/scripts",
    ".github/actions",
    "ci",
    "tools",
    ".claude/hooks",
];

/// Evaluate completed step evidence against the plan's required gates.
/// Never authorizes if any required gate failed, was skipped, was missing, or
/// had a scope mismatch.
pub(crate) fn evaluate_plan_report(
    plan: &AttestationPlan,
    steps: Vec<StepEvidence>,
) -> AttestationPlanReport {
    let mut by_gate: BTreeMap<String, &StepEvidence> = BTreeMap::new();
    for step in &steps {
        if let Some(gate) = &step.gate {
            by_gate.insert(gate.clone(), step);
        }
    }
    let mut planned_by_gate: BTreeMap<&str, &AttestPlanStep> = BTreeMap::new();
    for step in &plan.steps {
        if step.covered_gates.is_empty() {
            planned_by_gate.insert(step.gate.as_str(), step);
        } else {
            for covered in &step.covered_gates {
                planned_by_gate.insert(covered.as_str(), step);
            }
        }
    }
    let proof_covered_set: BTreeSet<&str> = plan
        .proof_covered_gates
        .iter()
        .map(String::as_str)
        .collect();
    let host_dylint_gate = format!("rust/{}/dylint", plan.host);
    let host_dylint_passed = by_gate
        .get(&host_dylint_gate)
        .is_some_and(|s| s.status == StepStatus::Passed && s.exit_code == Some(0));

    let mut failed_gates = Vec::new();
    let mut skipped_gates = Vec::new();
    let mut missing_gates = Vec::new();
    let mut scope_mismatched_gates = Vec::new();

    let required_set: BTreeSet<&str> = plan.required_gates.iter().map(String::as_str).collect();
    for gate in required_set {
        let Some(recorded) = by_gate.get(gate) else {
            missing_gates.push(gate.to_owned());
            continue;
        };
        match recorded.status {
            StepStatus::Passed => {
                if proof_covered_set.contains(gate) {
                    if !host_dylint_passed || recorded.exit_code != Some(0) {
                        failed_gates.push(gate.to_owned());
                    }
                } else if let Some(planned) = planned_by_gate.get(gate) {
                    if planned.kind == PlanStepKind::RustCompile {
                        let gate_target = gate
                            .strip_prefix("rust/")
                            .and_then(|rest| rest.rsplit_once('/'))
                            .map_or(planned.target.as_str(), |(target, _)| target);
                        if !step_matches_push_scope(
                            recorded,
                            &planned.tool,
                            gate_target,
                            &plan.host,
                        ) {
                            scope_mismatched_gates.push(gate.to_owned());
                        } else if recorded.exit_code != Some(0) {
                            failed_gates.push(gate.to_owned());
                        }
                    } else if recorded.exit_code != Some(0) {
                        failed_gates.push(gate.to_owned());
                    }
                } else if recorded.exit_code != Some(0) {
                    failed_gates.push(gate.to_owned());
                }
            }
            StepStatus::Failed => failed_gates.push(gate.to_owned()),
            StepStatus::Skipped => skipped_gates.push(gate.to_owned()),
            StepStatus::Missing => missing_gates.push(gate.to_owned()),
        }
    }

    let authorized = failed_gates.is_empty()
        && skipped_gates.is_empty()
        && missing_gates.is_empty()
        && scope_mismatched_gates.is_empty()
        && !plan.required_gates.is_empty();
    let exit_code = if authorized {
        0
    } else {
        steps
            .iter()
            .find_map(|s| s.exit_code.filter(|&c| c != 0))
            .unwrap_or(1)
    };

    AttestationPlanReport {
        schema_version: PLAN_SCHEMA_VERSION,
        host: plan.host.clone(),
        targets: plan.targets.clone(),
        required_gates: plan.required_gates.clone(),
        steps,
        failed_gates,
        skipped_gates,
        missing_gates,
        scope_mismatched_gates,
        authorized,
        exit_code,
    }
}

/// Entrypoint for `soldr lint attest-plan`.
pub(crate) async fn run(
    args: &[String],
    policy: crate::front_door_policy::FrontDoorPolicy,
) -> Result<i32, SoldrError> {
    let opts = AttestPlanOptions::parse(args)?;
    let cwd = std::env::current_dir()
        .map_err(|e| SoldrError::Other(format!("lint attest-plan: cwd: {e}")))?;
    let host = crate::pyo3_detect::host_triple().to_owned();
    let plan = build_plan(&cwd, &host, &opts)?;

    if opts.explain_plan {
        return print_explain_plan(&plan, opts.json);
    }
    let mut evidence = execute_plan_steps(&plan, &cwd, &host, &opts, policy).await?;
    if opts.python_changed == Some(false) {
        evidence.push(StepEvidence {
            gate: Some("python/all/unchanged".into()),
            label: "python-unchanged".into(),
            tool: "python-gate".into(),
            target: "all".into(),
            args: Vec::new(),
            status: StepStatus::Passed,
            exit_code: Some(0),
            duration_ms: 0,
            reason: Some("no Python inputs changed".into()),
        });
    }
    let report = evaluate_plan_report(&plan, evidence);
    if let Some(report_out) = &opts.report_out {
        write_report(report_out, &report)?;
    }
    emit_plan_report(&report, opts.json)?;
    Ok(report.exit_code)
}

fn print_explain_plan(plan: &AttestationPlan, json: bool) -> Result<i32, SoldrError> {
    if json {
        println!(
            "{}",
            serde_json::to_string_pretty(plan)
                .map_err(|e| SoldrError::Other(format!("lint attest-plan: json: {e}")))?
        );
    } else {
        println!(
            "soldr lint attest-plan: {} step(s) across {} target(s) (host={})",
            plan.steps.len(),
            plan.targets.len(),
            plan.host
        );
        for step in &plan.steps {
            println!("  [{}] {}", step.gate, step.argv.join(" "));
        }
    }
    Ok(0)
}

async fn execute_plan_steps(
    plan: &AttestationPlan,
    cwd: &Path,
    host: &str,
    opts: &AttestPlanOptions,
    policy: crate::front_door_policy::FrontDoorPolicy,
) -> Result<Vec<StepEvidence>, SoldrError> {
    let rust_steps: Vec<&AttestPlanStep> = plan
        .steps
        .iter()
        .filter(|s| s.kind == PlanStepKind::RustCompile)
        .collect();
    let mut local_steps: Vec<AttestPlanStep> = plan
        .steps
        .iter()
        .filter(|s| s.kind != PlanStepKind::RustCompile)
        .cloned()
        .collect();
    // Format with this soldr, not whichever one `PATH` finds first.
    if local_steps.iter().any(|s| s.kind == PlanStepKind::Format) {
        let this_soldr = crate::current_soldr_binary()?.display().to_string();
        for step in &mut local_steps {
            if step.kind == PlanStepKind::Format {
                if let Some(program) = step.argv.first_mut() {
                    program.clone_from(&this_soldr);
                }
            }
        }
    }
    execute_with_local_steps(cwd.to_path_buf(), local_steps, async {
        if let Some(reason) = &plan.rust_unchanged_reason {
            eprintln!("soldr lint attest-plan: rust/all/unchanged ({reason})");
            return Ok(vec![StepEvidence {
                gate: Some(scope::RUST_UNCHANGED_GATE.into()),
                label: "rust-unchanged".into(),
                tool: "rust-gate".into(),
                target: "all".into(),
                args: Vec::new(),
                status: StepStatus::Passed,
                exit_code: Some(0),
                duration_ms: 0,
                reason: Some(reason.clone()),
            }]);
        }
        if opts.remote_only {
            let mut evidence = run_remote_only_rust_matrix(plan, policy.cache_enabled()).await?;
            append_proof_covered_dylint_evidence(plan, host, &mut evidence);
            return Ok(evidence);
        }
        let rust_planned: Vec<PlannedStep> = rust_steps
            .iter()
            .map(|step| PlannedStep::Cargo {
                label: step.label.clone(),
                args: step.argv.clone(),
            })
            .collect();
        lint_steps::prepare_plan_targets(&rust_planned)?;
        let soldr = crate::current_soldr_binary()?;
        let mut evidence =
            execute_rust_wave(&rust_steps, &rust_planned, &soldr, cwd, host, policy)?;
        append_proof_covered_dylint_evidence(plan, host, &mut evidence);
        Ok(evidence)
    })
    .await
}

async fn execute_with_local_steps(
    cwd: PathBuf,
    local_steps: Vec<AttestPlanStep>,
    rust: impl std::future::Future<Output = Result<Vec<StepEvidence>, SoldrError>>,
) -> Result<Vec<StepEvidence>, SoldrError> {
    if local_steps.is_empty() {
        return rust.await;
    }
    let (guards, python): (Vec<_>, Vec<_>) = local_steps
        .into_iter()
        .partition(|step| matches!(step.kind, PlanStepKind::Format | PlanStepKind::Guard));
    let guard_cwd = cwd.clone();
    let guards =
        kernal_api::rt::tokio::task::spawn_blocking(move || run_local_steps(&guard_cwd, &guards));
    let python =
        kernal_api::rt::tokio::task::spawn_blocking(move || run_local_steps(&cwd, &python));
    let (rust_result, guard_result, python_result) =
        kernal_api::rt::tokio::join!(rust, guards, python);
    let mut combined = rust_result?;
    for result in [guard_result, python_result] {
        combined.extend(result.map_err(|err| {
            SoldrError::Other(format!("lint attest-plan: local worker failed: {err}"))
        })??);
    }
    Ok(combined)
}

fn emit_plan_report(report: &AttestationPlanReport, json: bool) -> Result<(), SoldrError> {
    if json {
        println!(
            "{}",
            serde_json::to_string_pretty(report)
                .map_err(|e| SoldrError::Other(format!("lint attest-plan: json: {e}")))?
        );
    } else {
        eprintln!(
            "soldr lint attest-plan: authorized={} ({}/{} required gates passed)",
            report.authorized,
            report.required_gates.len().saturating_sub(
                report.failed_gates.len()
                    + report.skipped_gates.len()
                    + report.missing_gates.len()
                    + report.scope_mismatched_gates.len()
            ),
            report.required_gates.len()
        );
    }
    Ok(())
}

async fn run_remote_only_rust_matrix(
    plan: &AttestationPlan,
    cache_enabled: bool,
) -> Result<Vec<StepEvidence>, SoldrError> {
    let require_cross_dylint = plan.cross_dylint_skip_reason.is_none();
    let mut args = vec!["rust".to_owned(), "--check".to_owned()];
    if require_cross_dylint {
        args.push("--cross-dylint".to_owned());
    }
    args.push("--remote-only".to_owned());
    let (code, v2_path) =
        crate::remote_build::auto::remote_only::run_remote_only_lint_with_evidence(
            &args,
            cache_enabled,
            &plan.targets,
            require_cross_dylint,
        )
        .await?;
    remote_step_evidence(code, v2_path)
}

fn remote_step_evidence(
    code: i32,
    v2_path: Option<PathBuf>,
) -> Result<Vec<StepEvidence>, SoldrError> {
    let v2_path = v2_path.ok_or_else(|| {
        SoldrError::Other(format!(
            "lint attest-plan --remote-only exited {code} without publishing step evidence"
        ))
    })?;
    let bytes = fs::read(&v2_path).map_err(|e| {
        SoldrError::Other(format!(
            "lint attest-plan --remote-only: missing {}: {e}",
            v2_path.display()
        ))
    })?;
    let envelope: crate::remote_build::attestation_v2::SignedAttestationV2 =
        serde_json::from_slice(&bytes).map_err(|e| {
            SoldrError::Other(format!(
                "lint attest-plan --remote-only: malformed {}: {e}",
                v2_path.display()
            ))
        })?;
    if code != 0
        && envelope
            .statement
            .steps
            .iter()
            .all(|step| step.status == StepStatus::Passed)
    {
        return Err(SoldrError::Other(format!(
            "lint attest-plan --remote-only exited {code} without evidence of a failed or skipped step"
        )));
    }
    Ok(envelope.statement.steps)
}

fn append_proof_covered_dylint_evidence(
    plan: &AttestationPlan,
    host: &str,
    evidence: &mut Vec<StepEvidence>,
) {
    if plan.proof_covered_gates.is_empty() {
        return;
    }
    let host_gate = format!("rust/{host}/dylint");
    let host_passed = evidence.iter().any(|step| {
        step.gate.as_deref() == Some(host_gate.as_str())
            && step.status == StepStatus::Passed
            && step.exit_code == Some(0)
    });
    for gate in &plan.proof_covered_gates {
        let target = gate
            .strip_prefix("rust/")
            .and_then(|rest| rest.strip_suffix("/dylint"))
            .unwrap_or("all")
            .to_owned();
        if host_passed {
            evidence.push(StepEvidence {
                gate: Some(gate.clone()),
                label: format!("dylint --target {target}"),
                tool: scope::RustLintTool::Dylint.wire().into(),
                target,
                args: Vec::new(),
                status: StepStatus::Passed,
                exit_code: Some(0),
                duration_ms: 0,
                reason: plan.cross_dylint_skip_reason.clone(),
            });
        } else {
            evidence.push(StepEvidence {
                gate: Some(gate.clone()),
                label: format!("dylint --target {target}"),
                tool: scope::RustLintTool::Dylint.wire().into(),
                target,
                args: Vec::new(),
                status: StepStatus::Missing,
                exit_code: None,
                duration_ms: 0,
                reason: Some("host dylint did not pass; cross-dylint proof invalid".into()),
            });
        }
    }
}

fn expand_rust_step_evidence(
    planned_step: &AttestPlanStep,
    args: &[String],
    host: &str,
    status: StepStatus,
    exit_code: Option<i32>,
    duration_ms: u64,
    reason: Option<String>,
) -> Vec<StepEvidence> {
    if planned_step.covered_gates.is_empty() {
        return vec![step_evidence_from_cargo(
            &planned_step.label,
            args,
            host,
            status,
            exit_code,
            duration_ms,
            reason,
        )];
    }
    planned_step
        .covered_gates
        .iter()
        .map(|gate| {
            let target = gate
                .strip_prefix("rust/")
                .and_then(|rest| rest.rsplit_once('/'))
                .map_or(planned_step.target.as_str(), |(t, _)| t)
                .to_owned();
            StepEvidence {
                gate: Some(gate.clone()),
                label: planned_step.label.clone(),
                tool: planned_step.tool.clone(),
                target,
                args: args.to_vec(),
                status,
                exit_code,
                duration_ms,
                reason: reason.clone(),
            }
        })
        .collect()
}

fn execute_rust_wave(
    rust_steps: &[&AttestPlanStep],
    planned: &[PlannedStep],
    soldr: &Path,
    cwd: &Path,
    host: &str,
    policy: crate::front_door_policy::FrontDoorPolicy,
) -> Result<Vec<StepEvidence>, SoldrError> {
    if planned.is_empty() {
        return Ok(Vec::new());
    }
    let refs: Vec<&PlannedStep> = planned.iter().collect();
    let plan = crate::lint_memory::resolve_lint_plan(refs.len(), cwd)?;
    eprintln!("{}", plan.note);
    let wave = lint_steps_parallel::run_parallel_wave(
        &refs,
        soldr,
        cwd,
        policy,
        &plan,
        lint_steps_parallel::WaveMode::Standard(
            crate::front_door_policy::ProgressVerbosity::Verbose,
        ),
    )?;

    let mut stderr = std::io::stderr().lock();
    let mut completed_indices = BTreeSet::new();
    let mut evidence = Vec::with_capacity(planned.len());
    for result in &wave.results {
        completed_indices.insert(result.index);
        if result.outcome.exit_code != 0 && !result.output.is_empty() {
            let _ = stderr.write_all(&result.output);
            if !result.output.ends_with(b"\n") {
                let _ = stderr.write_all(b"\n");
            }
        }
        let status = if result.outcome.exit_code == 0 {
            StepStatus::Passed
        } else {
            StepStatus::Failed
        };
        if let Some(planned_step) = rust_steps.get(result.index) {
            evidence.extend(expand_rust_step_evidence(
                planned_step,
                &result.args,
                host,
                status,
                Some(result.outcome.exit_code),
                result.outcome.duration_ms,
                None,
            ));
        } else {
            evidence.push(step_evidence_from_cargo(
                &result.label,
                &result.args,
                host,
                status,
                Some(result.outcome.exit_code),
                result.outcome.duration_ms,
                None,
            ));
        }
    }
    let _ = stderr.flush();
    drop(stderr);

    for (index, step) in planned.iter().enumerate() {
        if !completed_indices.contains(&index) {
            if let PlannedStep::Cargo { label, args } = step {
                if let Some(planned_step) = rust_steps.get(index) {
                    evidence.extend(expand_rust_step_evidence(
                        planned_step,
                        args,
                        host,
                        StepStatus::Missing,
                        None,
                        0,
                        Some("not executed after earlier step failure".into()),
                    ));
                } else {
                    evidence.push(step_evidence_from_cargo(
                        label,
                        args,
                        host,
                        StepStatus::Missing,
                        None,
                        0,
                        Some("not executed after earlier step failure".into()),
                    ));
                }
            }
        }
    }
    Ok(evidence)
}

fn run_local_steps(cwd: &Path, steps: &[AttestPlanStep]) -> Result<Vec<StepEvidence>, SoldrError> {
    let mut evidence = Vec::with_capacity(steps.len());
    for (idx, step) in steps.iter().enumerate() {
        let Some((program, rest)) = step.argv.split_first() else {
            continue;
        };
        let mut cmd = Command::new(program);
        cmd.args(rest).current_dir(cwd);
        let started = Instant::now();
        let output =
            crate::platform::wait::output_for(&mut cmd, crate::platform::wait::WHOLE_COMMAND)
                .map_err(|err| {
                    SoldrError::Other(format!(
                        "lint attest-plan: failed to run step `{}`: {err}",
                        step.label
                    ))
                })?;
        let duration_ms = u64::try_from(started.elapsed().as_millis()).unwrap_or(u64::MAX);
        let code = output.status.code().unwrap_or(1);
        if code != 0 {
            let mut stderr = std::io::stderr().lock();
            let _ = stderr.write_all(&output.stdout);
            let _ = stderr.write_all(&output.stderr);
            let _ = stderr.flush();
        }
        evidence.push(StepEvidence {
            gate: Some(step.gate.clone()),
            label: step.label.clone(),
            tool: step.tool.clone(),
            target: step.target.clone(),
            args: step.argv.clone(),
            status: if code == 0 {
                StepStatus::Passed
            } else {
                StepStatus::Failed
            },
            exit_code: Some(code),
            duration_ms,
            reason: None,
        });
        if code != 0 {
            for remaining in &steps[idx + 1..] {
                evidence.push(StepEvidence {
                    gate: Some(remaining.gate.clone()),
                    label: remaining.label.clone(),
                    tool: remaining.tool.clone(),
                    target: remaining.target.clone(),
                    args: remaining.argv.clone(),
                    status: StepStatus::Missing,
                    exit_code: None,
                    duration_ms: 0,
                    reason: Some("not executed after earlier local step failure".into()),
                });
            }
            break;
        }
    }
    Ok(evidence)
}

fn write_report(path: &Path, report: &AttestationPlanReport) -> Result<(), SoldrError> {
    let parent = path
        .parent()
        .filter(|p| !p.as_os_str().is_empty())
        .unwrap_or_else(|| Path::new("."));
    fs::create_dir_all(parent)
        .map_err(|e| SoldrError::Other(format!("lint attest-plan: create report dir: {e}")))?;
    let bytes = serde_json::to_vec_pretty(report)
        .map_err(|e| SoldrError::Other(format!("lint attest-plan: encode report: {e}")))?;
    let mut staging = kernal_api::fs::TemporaryFile::new_in(parent)
        .map_err(|e| SoldrError::Other(format!("lint attest-plan: stage report: {e}")))?;
    staging
        .write_all(&bytes)
        .map_err(|e| SoldrError::Other(format!("lint attest-plan: write report: {e}")))?;
    staging
        .persist(path)
        .map_err(|e| SoldrError::Other(format!("lint attest-plan: persist report: {}", e.error)))?;
    Ok(())
}

#[cfg(test)]
#[path = "lint_attest_plan_tests.rs"]
mod tests;
