//! Step construction helpers for `soldr lint attest-plan` (soldr#5464).
//!
//! Builds the orthogonal Clippy matrix (`#4779`), declarative `dylint_targets`
//! (`#4776`), Linux cross-target batches, `#3787` cross-Dylint proof skips,
//! longest-first ordering, and the full Python + guard local steps with zero
//! bare `python3` spawns.

use std::collections::{BTreeMap, BTreeSet};
use std::path::Path;

use super::{scope, AttestPlanOptions, AttestPlanStep, PlanStepKind, PY_DIRS};
use crate::core::TargetTriple;

fn build_clippy_argv(
    cargo_scope: &scope::CargoScope,
    targets: &[String],
    include_target_flags: bool,
) -> Vec<String> {
    let mut argv = vec!["clippy".to_owned()];
    argv.extend(cargo_scope.to_cargo_args());
    if include_target_flags {
        for target in targets {
            argv.push("--target".into());
            argv.push(target.clone());
        }
    }
    argv.extend(["--".into(), "-D".into(), "warnings".into()]);
    argv
}

fn build_dylint_argv(
    cargo_scope: &scope::CargoScope,
    dylint_ws_flags: &[String],
    targets: &[String],
    include_target_flags: bool,
) -> Vec<String> {
    let mut argv = vec!["dylint".into(), "--all".into(), "--".into()];
    if cargo_scope.is_workspace() {
        argv.push("--workspace".into());
        argv.extend(dylint_ws_flags.iter().cloned());
    } else {
        argv.extend(cargo_scope.to_cargo_args());
    }
    if include_target_flags {
        for target in targets {
            argv.push("--target".into());
            argv.push(target.clone());
        }
    }
    argv
}

pub(crate) struct RustCompilePlanInputs<'a> {
    pub(crate) ordered: &'a [String],
    pub(crate) host: &'a str,
    pub(crate) full: bool,
    pub(crate) kernal_api_changed: bool,
    pub(crate) dylint_ws_scope: &'a scope::CargoScope,
    pub(crate) dylint_ws_flags: &'a [String],
    pub(crate) skip_cross_dylint: bool,
}

struct RankedCollector {
    items: Vec<(u8, usize, AttestPlanStep)>,
}

impl RankedCollector {
    fn new() -> Self {
        Self { items: Vec::new() }
    }

    fn push(&mut self, rank: u8, step: AttestPlanStep) {
        let seq = self.items.len();
        self.items.push((rank, seq, step));
    }

    fn into_sorted_steps(mut self) -> Vec<AttestPlanStep> {
        self.items.sort_by_key(|(rank, seq, _)| (*rank, *seq));
        self.items.into_iter().map(|(_, _, step)| step).collect()
    }
}

fn linux_cross_targets(host: &str, cross: &[String]) -> Vec<String> {
    let host_is_linux = TargetTriple::from_triple(host)
        .map(|t| scope::is_linux_triple(&t))
        .unwrap_or(false);
    if !host_is_linux {
        return Vec::new();
    }
    cross
        .iter()
        .filter(|t| {
            TargetTriple::from_triple(t)
                .map(|triple| scope::is_linux_triple(&triple))
                .unwrap_or(false)
        })
        .cloned()
        .collect()
}

fn push_clippy_steps(
    inputs: &RustCompilePlanInputs<'_>,
    cross: &[String],
    linux_cross: &[String],
    collector: &mut RankedCollector,
) {
    let host_scope = scope::CargoScope::all_targets();
    collector.push(
        scope::cost_rank(scope::RustLintTool::Clippy, &host_scope, true),
        AttestPlanStep {
            gate: format!("rust/{}/clippy", inputs.host),
            kind: PlanStepKind::RustCompile,
            label: "clippy".into(),
            tool: scope::RustLintTool::Clippy.wire().into(),
            target: inputs.host.to_owned(),
            argv: build_clippy_argv(&host_scope, &[], false),
            covered_gates: Vec::new(),
        },
    );

    let mut groups: BTreeMap<scope::CargoScope, Vec<String>> = BTreeMap::new();
    for target in linux_cross {
        let s =
            scope::clippy_scope_for(target, inputs.host, inputs.full, inputs.kernal_api_changed);
        groups.entry(s).or_default().push(target.clone());
    }
    let mut batched: BTreeSet<String> = BTreeSet::new();
    for (s, members) in &groups {
        if members.len() > 1 {
            let batch_target = s.batch_name().to_owned();
            let covered = members.iter().map(|m| format!("rust/{m}/clippy")).collect();
            collector.push(
                scope::cost_rank(scope::RustLintTool::Clippy, s, false),
                AttestPlanStep {
                    gate: format!("rust/{batch_target}/clippy"),
                    kind: PlanStepKind::RustCompile,
                    label: format!("clippy --target {batch_target}"),
                    tool: scope::RustLintTool::Clippy.wire().into(),
                    target: batch_target,
                    argv: build_clippy_argv(s, members, true),
                    covered_gates: covered,
                },
            );
            batched.extend(members.iter().cloned());
        }
    }
    for target in cross {
        if batched.contains(target) {
            continue;
        }
        let s =
            scope::clippy_scope_for(target, inputs.host, inputs.full, inputs.kernal_api_changed);
        collector.push(
            scope::cost_rank(scope::RustLintTool::Clippy, &s, false),
            AttestPlanStep {
                gate: format!("rust/{target}/clippy"),
                kind: PlanStepKind::RustCompile,
                label: format!("clippy --target {target}"),
                tool: scope::RustLintTool::Clippy.wire().into(),
                target: target.clone(),
                argv: build_clippy_argv(&s, std::slice::from_ref(target), true),
                covered_gates: Vec::new(),
            },
        );
    }
}

fn push_dylint_steps(
    inputs: &RustCompilePlanInputs<'_>,
    cross: &[String],
    linux_cross: &[String],
    collector: &mut RankedCollector,
    proof_covered_gates: &mut Vec<String>,
) {
    collector.push(
        scope::cost_rank(scope::RustLintTool::Dylint, inputs.dylint_ws_scope, true),
        AttestPlanStep {
            gate: format!("rust/{}/dylint", inputs.host),
            kind: PlanStepKind::RustCompile,
            label: "dylint".into(),
            tool: scope::RustLintTool::Dylint.wire().into(),
            target: inputs.host.to_owned(),
            argv: build_dylint_argv(inputs.dylint_ws_scope, inputs.dylint_ws_flags, &[], false),
            covered_gates: Vec::new(),
        },
    );

    if inputs.skip_cross_dylint {
        for target in cross {
            proof_covered_gates.push(format!("rust/{target}/dylint"));
        }
        return;
    }

    let mut groups: BTreeMap<scope::CargoScope, Vec<String>> = BTreeMap::new();
    for target in linux_cross {
        let s = scope::dylint_scope_for(
            target,
            inputs.host,
            inputs.full,
            inputs.kernal_api_changed,
            inputs.dylint_ws_scope,
        );
        groups.entry(s).or_default().push(target.clone());
    }
    let mut batched: BTreeSet<String> = BTreeSet::new();
    for (s, members) in &groups {
        if members.len() > 1 {
            let batch_target = if s == inputs.dylint_ws_scope {
                "linux-batch"
            } else {
                "linux-batch-platform"
            }
            .to_owned();
            let covered = members.iter().map(|m| format!("rust/{m}/dylint")).collect();
            collector.push(
                scope::cost_rank(scope::RustLintTool::Dylint, s, false),
                AttestPlanStep {
                    gate: format!("rust/{batch_target}/dylint"),
                    kind: PlanStepKind::RustCompile,
                    label: format!("dylint --target {batch_target}"),
                    tool: scope::RustLintTool::Dylint.wire().into(),
                    target: batch_target,
                    argv: build_dylint_argv(s, inputs.dylint_ws_flags, members, true),
                    covered_gates: covered,
                },
            );
            batched.extend(members.iter().cloned());
        }
    }
    for target in cross {
        if batched.contains(target) {
            continue;
        }
        let s = scope::dylint_scope_for(
            target,
            inputs.host,
            inputs.full,
            inputs.kernal_api_changed,
            inputs.dylint_ws_scope,
        );
        collector.push(
            scope::cost_rank(scope::RustLintTool::Dylint, &s, false),
            AttestPlanStep {
                gate: format!("rust/{target}/dylint"),
                kind: PlanStepKind::RustCompile,
                label: format!("dylint --target {target}"),
                tool: scope::RustLintTool::Dylint.wire().into(),
                target: target.clone(),
                argv: build_dylint_argv(
                    &s,
                    inputs.dylint_ws_flags,
                    std::slice::from_ref(target),
                    true,
                ),
                covered_gates: Vec::new(),
            },
        );
    }
}

pub(crate) fn push_rust_compile_steps(
    inputs: &RustCompilePlanInputs<'_>,
    steps: &mut Vec<AttestPlanStep>,
    required_gates: &mut Vec<String>,
    proof_covered_gates: &mut Vec<String>,
) {
    for target in inputs.ordered {
        required_gates.push(format!("rust/{target}/clippy"));
        required_gates.push(format!("rust/{target}/dylint"));
    }
    let cross: Vec<String> = inputs
        .ordered
        .iter()
        .filter(|t| t.as_str() != inputs.host)
        .cloned()
        .collect();
    let linux_cross = linux_cross_targets(inputs.host, &cross);
    let mut collector = RankedCollector::new();
    push_clippy_steps(inputs, &cross, &linux_cross, &mut collector);
    push_dylint_steps(
        inputs,
        &cross,
        &linux_cross,
        &mut collector,
        proof_covered_gates,
    );
    steps.extend(collector.into_sorted_steps());
}

/// `rust/all/ci-static` covers formatting (soldr#5261), so no Rust-compile
/// plan authorizes without rustfmt.
pub(crate) fn push_format_step(steps: &mut Vec<AttestPlanStep>, required_gates: &mut Vec<String>) {
    let gate = "rust/all/ci-static".to_owned();
    required_gates.push(gate.clone());
    steps.push(AttestPlanStep {
        gate,
        kind: PlanStepKind::Format,
        label: "rustfmt".into(),
        tool: "fmt".into(),
        target: "all".into(),
        argv: ["soldr", "cargo", "fmt", "--all", "--", "--check"]
            .map(str::to_owned)
            .into(),
        covered_gates: Vec::new(),
    });
}

fn uv_python_prefix() -> Vec<String> {
    vec![
        "uv".into(),
        "run".into(),
        "--no-project".into(),
        "--python".into(),
        "3.13".into(),
        "python".into(),
    ]
}

pub(crate) fn python_lint_steps(root: &Path) -> Vec<(&'static str, &'static str, Vec<String>)> {
    let with_dirs = |mut argv: Vec<String>| {
        argv.extend(PY_DIRS.iter().map(|d| (*d).to_owned()));
        argv
    };
    let to_vec =
        |items: &[&str]| -> Vec<String> { items.iter().map(|s| (*s).to_owned()).collect() };
    let ci_lint_from = scope::ci_lint_pin_from(root)
        .map(|pin| format!("git+https://github.com/{pin}"))
        .unwrap_or_else(|| "git+https://github.com/forge-ci/ci.yml".to_owned());
    let mut stringly_argv = uv_python_prefix();
    stringly_argv.push(".github/scripts/lint_stringly.py".into());

    vec![
        (
            "python/all/ruff-format",
            "ruff-format",
            with_dirs(to_vec(&[
                "uv",
                "run",
                "--no-project",
                "--python",
                "3.13",
                "--with",
                "ruff==0.12.12",
                "ruff",
                "format",
                "--check",
                "--line-length",
                "88",
            ])),
        ),
        (
            "python/all/ruff-check",
            "ruff-check",
            with_dirs(to_vec(&[
                "uv",
                "run",
                "--no-project",
                "--python",
                "3.13",
                "--with",
                "ruff==0.12.12",
                "ruff",
                "check",
                "--no-fix",
                "--extend-select",
                "I",
            ])),
        ),
        (
            "python/all/basedpyright",
            "basedpyright",
            vec![
                "uv".into(),
                "run".into(),
                "--no-project".into(),
                "--python".into(),
                "3.13".into(),
                "--with".into(),
                "basedpyright==1.40.0".into(),
                "--with".into(),
                "pytest>=8.0".into(),
                "--with".into(),
                "PyYAML".into(),
                "--with".into(),
                "types-PyYAML".into(),
                "basedpyright".into(),
                "--threads".into(),
                crate::lint_python::basedpyright_threads().to_string(),
                "--baselinemode".into(),
                "discard".into(),
            ],
        ),
        (
            "python/all/py-policy",
            "ci-lint",
            vec![
                "uvx".into(),
                "--from".into(),
                ci_lint_from,
                "--with".into(),
                "pyyaml".into(),
                "ci-lint".into(),
                "py".into(),
                "lint".into(),
                "--root".into(),
                ".".into(),
                "--exclude".into(),
                "_vender/zccache/**".into(),
            ],
        ),
        ("python/all/lint-stringly", "lint-stringly", stringly_argv),
    ]
}

pub(crate) fn push_local_gate_steps(
    root: &Path,
    opts: &AttestPlanOptions,
    steps: &mut Vec<AttestPlanStep>,
    required_gates: &mut Vec<String>,
) {
    if opts.with_guards {
        let mut argv = uv_python_prefix();
        argv.extend(["ci/local_gate.py".into(), "--lane".into(), "guards".into()]);
        if let Some(base) = &opts.base_ref {
            argv.extend(["--base-ref".into(), base.clone()]);
        }
        let gate = "general/all/lint-policy".to_owned();
        required_gates.push(gate.clone());
        steps.push(AttestPlanStep {
            gate,
            kind: PlanStepKind::Guard,
            label: "guards".into(),
            tool: "local_gate".into(),
            target: "all".into(),
            argv,
            covered_gates: Vec::new(),
        });
    }
    if opts.python_changed == Some(true) {
        for (gate, tool, argv) in python_lint_steps(root) {
            required_gates.push(gate.to_owned());
            steps.push(AttestPlanStep {
                gate: gate.to_owned(),
                kind: PlanStepKind::PythonLint,
                label: tool.to_owned(),
                tool: tool.to_owned(),
                target: "all".into(),
                argv,
                covered_gates: Vec::new(),
            });
        }
    }
    if opts.with_python_tests {
        let gate = "python/all/tests".to_owned();
        required_gates.push(gate.clone());
        let mut argv = uv_python_prefix();
        argv.extend([
            "ci/local_gate.py".into(),
            "--lane".into(),
            "python-tests".into(),
        ]);
        steps.push(AttestPlanStep {
            gate,
            kind: PlanStepKind::PythonTest,
            label: "python-tests".into(),
            tool: "pytest".into(),
            target: "all".into(),
            argv,
            covered_gates: Vec::new(),
        });
    }
}
