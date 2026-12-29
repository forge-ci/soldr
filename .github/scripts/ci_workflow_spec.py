#!/usr/bin/env python3
"""Typed Workflow Gate Spec & `--check` drift verifier for `ci.yml` (soldr#5607, #5753).

Defines the Stage-2 workflow orchestration contract for `.github/workflows/ci.yml`
using shared `# pyright: strict` `PlanRef[CiPlan]` / `PlanRef[WindowsE2ePlan]` /
`Expr[T]` primitives from `_workflow_spec_dsl.py`, plus `CiJobId` enum parity and
artifact/reusable-call verification.

Usage:
    uv run --no-project --python 3.13 python .github/scripts/ci_workflow_spec.py --check
"""

# pyright: strict, reportUnnecessaryComparison=error, reportUnnecessaryContains=error, reportMatchNotExhaustive=error

from __future__ import annotations

import argparse
import re
import sys
from dataclasses import dataclass
from pathlib import Path

_SCRIPT_DIR = Path(__file__).resolve().parent
if str(_SCRIPT_DIR) not in sys.path:
    sys.path.insert(0, str(_SCRIPT_DIR))

from _workflow_spec_dsl import (  # noqa: E402
    DriftReport,
    Expr,
    GateExpr,
    JobGateExpectation,
    ParsedJob,
    PlanBinding,
    PlanField,
    PlannerBindingExpectation,
    PlanRef,
    WithInputExpectation,
    and_expr,
    check_flat_bool_gates,
    check_job_gates,
    check_job_id_enum_parity,
    check_planners,
    check_with_inputs,
    check_workflow_artifacts_and_calls,
    extract_jobs,
    not_expr,
    plan_ref,
    when_always_plan,
    when_plan,
)
from ci_plan import CiPlan  # noqa: E402
from ci_summary_diagnostics import (  # noqa: E402
    CiJobId,
    ci_job_wire,
    ci_workflow_job_ids,
)
from windows_e2e_policy import WindowsE2ePlan  # noqa: E402

__all__ = [
    "CI_PLAN",
    "DEFAULT_WORKFLOW",
    "WIN_E2E_PLAN",
    "CiWorkflowContract",
    "DriftReport",
    "Expr",
    "GateExpr",
    "JobGateExpectation",
    "PlanBinding",
    "PlanField",
    "PlanRef",
    "PlannerBindingExpectation",
    "WithInputExpectation",
    "and_expr",
    "build_contract",
    "check_workflow_drift",
    "main",
    "not_expr",
    "plan_ref",
    "when_always_plan",
    "when_plan",
]

REPO_ROOT = _SCRIPT_DIR.parents[1]
DEFAULT_WORKFLOW = REPO_ROOT / ".github" / "workflows" / "ci.yml"
CI_PLAN_SCRIPT_REL = ".github/scripts/ci_plan.py"
WIN_E2E_SCRIPT_REL = ".github/scripts/windows_e2e_policy.py"

_LEGACY_MODE_FULL_RE = re.compile(
    r"\bneeds\.ci-mode\.outputs\.mode\s*==\s*'full'",
    re.IGNORECASE,
)
_STAGE1_ROOT_JOBS: frozenset[str] = frozenset(
    {
        ci_job_wire(CiJobId.CI_PRE),
        ci_job_wire(CiJobId.CANCEL_SUPERSEDED),
        ci_job_wire(CiJobId.CI_MODE),
    }
)
_RAW_SINGLE_EVENT_PAYLOAD_RE = re.compile(
    r"\bgithub\.event\.(?:pull_request|merge_group|push|inputs|workflow_run|"
    r"release|issue|comment|schedule|head_commit)\."
)
_RAW_EVENT_OR_REF_PREDICATE_RE = re.compile(
    r"\bgithub\.(?:event_name|ref|ref_name)\s*(?:==|!=)"
)
_GHA_EXPR_BLOCK_RE = re.compile(r"\$\{\{(.*?)\}\}", re.DOTALL)


# --- Typed `ci.yml` orchestration contract ------------------------------------


CI_PLAN: PlanRef[CiPlan] = plan_ref(
    ci_job_wire(CiJobId.CI_MODE),
    CiPlan,
    script_path=CI_PLAN_SCRIPT_REL,
)

WIN_E2E_PLAN: PlanRef[WindowsE2ePlan] = plan_ref(
    ci_job_wire(CiJobId.WINDOWS_E2E_POLICY),
    WindowsE2ePlan,
    script_path=WIN_E2E_SCRIPT_REL,
)

GATE_SKIP_LINT: Expr[bool] = Expr(
    "fromJSON(needs.ci-mode.outputs.skip_lint)",
    (ci_job_wire(CiJobId.CI_MODE),),
)
MACOS_X64_BUILD_OK: Expr[bool] = Expr(
    "needs.e2e-macos-x64-build.result == 'success'",
    (ci_job_wire(CiJobId.E2E_MACOS_X64_BUILD),),
)
MACOS_ARM64_BUILD_OK: Expr[bool] = Expr(
    "needs.e2e-macos-arm64-build.result == 'success'",
    (ci_job_wire(CiJobId.E2E_MACOS_ARM64_BUILD),),
)
WINDOWS_X64_BUILD_OK: Expr[bool] = Expr(
    "needs.e2e-windows-x64-build.result == 'success'",
    (ci_job_wire(CiJobId.E2E_WINDOWS_X64_BUILD),),
)
WHEEL_MATRIX_NONEMPTY: Expr[bool] = Expr(
    "needs.wheel-cross-policy.outputs.matrix != '[]'",
    (ci_job_wire(CiJobId.WHEEL_CROSS_POLICY),),
)


@dataclass(frozen=True)
class CiWorkflowContract:
    """Typed orchestration contract for `.github/workflows/ci.yml`."""

    planners: tuple[PlannerBindingExpectation, ...]
    job_gates: tuple[JobGateExpectation, ...]
    with_inputs: tuple[WithInputExpectation, ...]
    lint_full_steps_expr: str
    lint_full_steps_always_expr: str
    lint_signed_main_expr: str
    lint_diff_base_expr: str
    lint_rust_scope_expr: str
    python_tests_skip_expr: str
    python_tests_run_expr: str
    cancel_is_pr_expr: str
    expected_head_sha_expr: str
    trusted_script_ref_expr: str


def _or_expr(*exprs: Expr[bool]) -> Expr[bool]:
    """Logical disjunction of typed boolean expressions (base.sha rollout fallback)."""
    if not exprs:
        raise ValueError("_or_expr requires at least one Expr[bool]")
    seen: list[str] = []
    for expr in exprs:
        for job in expr.needs_jobs:
            if job not in seen:
                seen.append(job)
    return Expr(" || ".join(e.raw for e in exprs), tuple(seen))


def build_contract() -> CiWorkflowContract:
    """Construct the `# pyright: strict` typed contract for `ci.yml`."""
    draft_skip = CI_PLAN.field(lambda p: p.draft_skip)
    run_lint = CI_PLAN.field(lambda p: p.run_lint)
    run_lint_docs = CI_PLAN.field(lambda p: p.run_lint_docs)
    run_lint_full_steps = CI_PLAN.field(lambda p: p.run_lint_full_steps)
    skip_python_tests = CI_PLAN.field(lambda p: p.skip_python_tests)
    run_signed_lint = CI_PLAN.field(lambda p: p.run_signed_lint)
    run_pr_attest = CI_PLAN.field(lambda p: p.run_pr_attest)
    run_build_serial = CI_PLAN.field(lambda p: p.run_build_linux_x64_serial)
    run_build_mq = CI_PLAN.field(lambda p: p.run_build_linux_x64_mq)
    skip_attested_lint = CI_PLAN.field(lambda p: p.skip_attested_lint)
    headless_ci_test = CI_PLAN.field(lambda p: p.headless_ci_test)
    cache_invalidation_expected = CI_PLAN.field(lambda p: p.cache_invalidation_expected)
    run_full_e2e = CI_PLAN.field(lambda p: p.run_full_e2e)
    run_test_tier = CI_PLAN.field(lambda p: p.run_test_tier)
    run_e2e_bootstrap = CI_PLAN.field(lambda p: p.run_e2e_bootstrap)
    run_linux_gnu_e2e = CI_PLAN.field(lambda p: p.run_linux_gnu_e2e)
    run_linux_musl_e2e = CI_PLAN.field(lambda p: p.run_linux_musl_e2e)
    run_windows_msvc_e2e = CI_PLAN.field(lambda p: p.run_windows_msvc_e2e)
    run_windows_gnu_e2e = CI_PLAN.field(lambda p: p.run_windows_gnu_e2e)
    run_macos_e2e = CI_PLAN.field(lambda p: p.run_macos_e2e)
    run_wheel_cross = CI_PLAN.field(lambda p: p.run_wheel_cross)
    run_pep517_smoke = CI_PLAN.field(lambda p: p.run_pep517_smoke)
    run_smoke_gates = CI_PLAN.field(lambda p: p.run_smoke_gates)
    run_macos_replay = CI_PLAN.field(lambda p: p.run_macos_recovery_replay)
    run_queue_janitor = CI_PLAN.field(lambda p: p.run_queue_cache_janitor)
    signed_main_lint = CI_PLAN.field(lambda p: p.signed_main_lint)
    diff_base_sha = CI_PLAN.field(lambda p: p.diff_base_sha)
    rust_lint_scope = CI_PLAN.field(lambda p: p.rust_lint_scope)
    is_pull_request = CI_PLAN.field(lambda p: p.is_pull_request)
    expected_head_sha = CI_PLAN.field(lambda p: p.expected_head_sha)
    trusted_script_ref = CI_PLAN.field(lambda p: p.trusted_script_ref)
    run_platform_e2e = WIN_E2E_PLAN.field(lambda p: p.run_platform_e2e)
    run_windows_e2e = WIN_E2E_PLAN.field(lambda p: p.run_windows_e2e)

    test_tier_gate = when_plan(run_test_tier)
    bootstrap_gate = when_plan(_or_expr(run_e2e_bootstrap, run_test_tier))
    windows_policy_gate = when_plan(_or_expr(run_e2e_bootstrap, run_full_e2e))
    linux_gnu_floor_gate = when_plan(_or_expr(run_linux_gnu_e2e, run_full_e2e))
    linux_gnu_platform_gate = when_plan(and_expr(run_linux_gnu_e2e, run_platform_e2e))
    linux_musl_platform_gate = when_plan(and_expr(run_linux_musl_e2e, run_platform_e2e))
    macos_x64_build_gate = when_plan(and_expr(run_macos_e2e, run_platform_e2e))
    macos_arm64_build_gate = when_plan(_or_expr(run_macos_e2e, run_test_tier))
    windows_msvc_build_gate = when_plan(and_expr(run_windows_msvc_e2e, run_windows_e2e))
    windows_msvc_run_gate = when_plan(_or_expr(run_windows_msvc_e2e, run_full_e2e))
    windows_gnu_build_gate = when_plan(and_expr(run_windows_gnu_e2e, run_windows_e2e))
    windows_gnu_run_gate = when_plan(_or_expr(run_windows_gnu_e2e, run_full_e2e))
    wheel_policy_gate = when_plan(_or_expr(run_wheel_cross, run_full_e2e))
    pep517_gate = when_plan(_or_expr(run_pep517_smoke, run_full_e2e))
    smoke_gates_gate = when_plan(_or_expr(run_smoke_gates, run_full_e2e))

    return CiWorkflowContract(
        planners=(
            PlannerBindingExpectation(
                ci_job_wire(CiJobId.CI_MODE),
                CI_PLAN.binding(),
                "${{ steps.plan.outputs.plan }}",
            ),
            PlannerBindingExpectation(
                ci_job_wire(CiJobId.WINDOWS_E2E_POLICY),
                WIN_E2E_PLAN.binding(),
                "${{ steps.policy.outputs.plan }}",
            ),
        ),
        job_gates=(
            JobGateExpectation(
                ci_job_wire(CiJobId.LINT_DOCS), when_plan(run_lint_docs)
            ),
            JobGateExpectation(
                ci_job_wire(CiJobId.LINT_POOL),
                when_plan(and_expr(run_lint, not_expr(GATE_SKIP_LINT))),
            ),
            JobGateExpectation(
                ci_job_wire(CiJobId.LINT),
                when_plan(and_expr(run_lint, not_expr(GATE_SKIP_LINT))),
            ),
            JobGateExpectation(
                ci_job_wire(CiJobId.SIGNED_LINT), when_plan(run_signed_lint)
            ),
            JobGateExpectation(
                ci_job_wire(CiJobId.PR_ATTEST), when_plan(run_pr_attest)
            ),
            JobGateExpectation(
                ci_job_wire(CiJobId.PYTHON_TESTS), when_plan(not_expr(draft_skip))
            ),
            JobGateExpectation(
                ci_job_wire(CiJobId.BUILD_LINUX_X64), when_plan(run_build_serial)
            ),
            JobGateExpectation(
                ci_job_wire(CiJobId.BUILD_LINUX_X64_MQ), when_plan(run_build_mq)
            ),
            JobGateExpectation(ci_job_wire(CiJobId.PEP517_DAEMON_SMOKE), pep517_gate),
            JobGateExpectation(ci_job_wire(CiJobId.E2E_LINUX_X64), test_tier_gate),
            JobGateExpectation(
                ci_job_wire(CiJobId.WINDOWS_E2E_POLICY), windows_policy_gate
            ),
            JobGateExpectation(
                ci_job_wire(CiJobId.E2E_CROSS_BOOTSTRAP_SOLDR), bootstrap_gate
            ),
            JobGateExpectation(
                ci_job_wire(CiJobId.E2E_LINUX_X64_GNU_BUILD), linux_gnu_floor_gate
            ),
            JobGateExpectation(
                ci_job_wire(CiJobId.E2E_LINUX_ARM64_BUILD), linux_gnu_platform_gate
            ),
            JobGateExpectation(
                ci_job_wire(CiJobId.E2E_LINUX_ARM64), linux_gnu_platform_gate
            ),
            JobGateExpectation(
                ci_job_wire(CiJobId.E2E_LINUX_X64_MUSL_BUILD), linux_musl_platform_gate
            ),
            JobGateExpectation(
                ci_job_wire(CiJobId.E2E_LINUX_X64_MUSL), linux_musl_platform_gate
            ),
            JobGateExpectation(
                ci_job_wire(CiJobId.E2E_LINUX_ARM64_MUSL_BUILD),
                linux_musl_platform_gate,
            ),
            JobGateExpectation(
                ci_job_wire(CiJobId.E2E_LINUX_ARM64_MUSL), linux_musl_platform_gate
            ),
            JobGateExpectation(
                ci_job_wire(CiJobId.E2E_MACOS_X64_BUILD), macos_x64_build_gate
            ),
            JobGateExpectation(
                ci_job_wire(CiJobId.E2E_MACOS_X64),
                when_plan(and_expr(run_macos_e2e, MACOS_X64_BUILD_OK)),
            ),
            JobGateExpectation(
                ci_job_wire(CiJobId.E2E_MACOS_ARM64_BUILD), macos_arm64_build_gate
            ),
            JobGateExpectation(
                ci_job_wire(CiJobId.E2E_MACOS_ARM64),
                when_plan(and_expr(run_macos_e2e, MACOS_ARM64_BUILD_OK)),
            ),
            JobGateExpectation(
                ci_job_wire(CiJobId.E2E_WINDOWS_X64_BUILD), windows_msvc_build_gate
            ),
            JobGateExpectation(
                ci_job_wire(CiJobId.E2E_WINDOWS_X64), windows_msvc_run_gate
            ),
            JobGateExpectation(
                ci_job_wire(CiJobId.E2E_WINDOWS_X64_GNU_BUILD), windows_gnu_build_gate
            ),
            JobGateExpectation(
                ci_job_wire(CiJobId.E2E_WINDOWS_X64_GNU), windows_gnu_run_gate
            ),
            JobGateExpectation(
                ci_job_wire(CiJobId.E2E_WINDOWS_ARM64_BUILD), windows_msvc_build_gate
            ),
            JobGateExpectation(
                ci_job_wire(CiJobId.E2E_WINDOWS_ARM64), windows_msvc_run_gate
            ),
            JobGateExpectation(
                ci_job_wire(CiJobId.WHEEL_CROSS_POLICY), wheel_policy_gate
            ),
            JobGateExpectation(
                ci_job_wire(CiJobId.WHEEL_CROSS_VERIFY),
                when_plan(and_expr(run_wheel_cross, WHEEL_MATRIX_NONEMPTY)),
            ),
            JobGateExpectation(
                ci_job_wire(CiJobId.RELD_DOGFOOD_PROOF_LINUX), test_tier_gate
            ),
            JobGateExpectation(
                ci_job_wire(CiJobId.RELD_LIVE_FETCH_WINDOWS_X64),
                when_plan(and_expr(run_windows_msvc_e2e, WINDOWS_X64_BUILD_OK)),
            ),
            JobGateExpectation(
                ci_job_wire(CiJobId.SETUP_SOLDR_ACTION), smoke_gates_gate
            ),
            JobGateExpectation(ci_job_wire(CiJobId.COOK_SIZE_GATE), smoke_gates_gate),
            JobGateExpectation(
                ci_job_wire(CiJobId.MACOS_RECOVERY_REPLAY), when_plan(run_macos_replay)
            ),
            JobGateExpectation(
                ci_job_wire(CiJobId.FULL_COVERAGE), when_always_plan(run_full_e2e)
            ),
            JobGateExpectation(
                ci_job_wire(CiJobId.QUEUE_CACHE_JANITOR),
                when_always_plan(run_queue_janitor),
            ),
        ),
        with_inputs=(
            WithInputExpectation(
                ci_job_wire(CiJobId.BUILD_LINUX_X64),
                "dylint_test_targets",
                run_full_e2e.as_gha(),
            ),
            WithInputExpectation(
                ci_job_wire(CiJobId.BUILD_LINUX_X64),
                "skip_attested_lint",
                skip_attested_lint.as_gha(),
            ),
            WithInputExpectation(
                ci_job_wire(CiJobId.BUILD_LINUX_X64),
                "headless",
                headless_ci_test.as_gha(),
            ),
            WithInputExpectation(
                ci_job_wire(CiJobId.BUILD_LINUX_X64),
                "cache_invalidation_expected",
                f"${{{{ {cache_invalidation_expected.raw} || false }}}}",
            ),
            WithInputExpectation(
                ci_job_wire(CiJobId.BUILD_LINUX_X64_MQ),
                "dylint_test_targets",
                run_full_e2e.as_gha(),
            ),
            WithInputExpectation(
                ci_job_wire(CiJobId.BUILD_LINUX_X64_MQ),
                "skip_attested_lint",
                skip_attested_lint.as_gha(),
            ),
            WithInputExpectation(
                ci_job_wire(CiJobId.BUILD_LINUX_X64_MQ),
                "headless",
                headless_ci_test.as_gha(),
            ),
            WithInputExpectation(
                ci_job_wire(CiJobId.BUILD_LINUX_X64_MQ),
                "cache_invalidation_expected",
                f"${{{{ {cache_invalidation_expected.raw} || false }}}}",
            ),
            WithInputExpectation(
                ci_job_wire(CiJobId.E2E_MACOS_ARM64), "run_reld_live_fetch", "true"
            ),
        ),
        lint_full_steps_expr=run_lint_full_steps.as_gha(),
        lint_full_steps_always_expr=f"${{{{ always() && {run_lint_full_steps.raw} }}}}",
        lint_signed_main_expr=(
            "${{ fromJSON(needs.ci-mode.outputs.plan || '{}')."
            f"{signed_main_lint.field_path[0]} }}}}"
        ),
        lint_diff_base_expr=(
            "${{ fromJSON(needs.ci-mode.outputs.plan || '{}')."
            f"{diff_base_sha.field_path[0]} }}}}"
        ),
        lint_rust_scope_expr=(
            "${{ fromJSON(needs.ci-mode.outputs.plan || '{}')."
            f"{rust_lint_scope.field_path[0]} }}}}"
        ),
        python_tests_skip_expr=skip_python_tests.as_gha(),
        python_tests_run_expr=not_expr(skip_python_tests).as_gha(),
        cancel_is_pr_expr=(
            "${{ fromJSON(needs.ci-mode.outputs.plan || '{}')."
            f"{is_pull_request.field_path[0]} }}}}"
        ),
        expected_head_sha_expr=(
            "${{ fromJSON(needs.ci-mode.outputs.plan || '{}')."
            f"{expected_head_sha.field_path[0]} }}}}"
        ),
        trusted_script_ref_expr=(
            "fromJSON(needs.ci-mode.outputs.plan || '{}')."
            f"{trusted_script_ref.field_path[0]}"
        ),
    )


def _check_lint_and_python_step_expressions(
    issues: list[str],
    jobs: dict[str, ParsedJob],
    contract: CiWorkflowContract,
) -> None:
    lint_job = jobs.get(ci_job_wire(CiJobId.LINT))
    if lint_job is not None:
        required_lint = (
            ("steps", contract.lint_full_steps_expr),
            ("cleanup steps", contract.lint_full_steps_always_expr),
            ("env.SOLDR_SIGNED_MAIN_LINT", contract.lint_signed_main_expr),
            ("env.BASE_SHA", contract.lint_diff_base_expr),
            ("env.RUST_LINT_SCOPE", contract.lint_rust_scope_expr),
        )
        for label, expected in required_lint:
            if expected not in lint_job.raw_body:
                issues.append(f"jobs.lint {label}: missing {expected!r}")
    py_job = jobs.get(ci_job_wire(CiJobId.PYTHON_TESTS))
    if py_job is not None:
        for expected in (
            contract.python_tests_skip_expr,
            contract.python_tests_run_expr,
        ):
            if expected not in py_job.raw_body:
                issues.append(f"jobs.python-tests steps: missing {expected!r}")


def _check_step_expressions(
    issues: list[str],
    jobs: dict[str, ParsedJob],
    contract: CiWorkflowContract,
) -> None:
    _check_lint_and_python_step_expressions(issues, jobs, contract)
    for job_id in (
        ci_job_wire(CiJobId.FULL_COVERAGE),
        ci_job_wire(CiJobId.CI_SUMMARY),
    ):
        job = jobs.get(job_id)
        if job is None:
            continue
        for expected in (
            contract.expected_head_sha_expr,
            contract.trusted_script_ref_expr,
        ):
            if expected not in job.raw_body:
                issues.append(f"jobs.{job_id}: missing {expected!r}")
    for job_id in (
        ci_job_wire(CiJobId.CANCEL_ON_BOOTSTRAP_FAILURE),
        ci_job_wire(CiJobId.CANCEL_ON_E2E_LINUX_X64_FAILURE),
    ):
        job = jobs.get(job_id)
        if job is not None and contract.cancel_is_pr_expr not in job.raw_body:
            issues.append(
                f"jobs.{job_id} steps: missing {contract.cancel_is_pr_expr!r}"
            )


def _check_downstream_raw_event_refs(
    issues: list[str],
    jobs: dict[str, ParsedJob],
) -> None:
    """GEN-043g: ban raw single-event payload refs and raw event/ref predicates in downstream jobs."""
    for job_id, job in jobs.items():
        if job_id in _STAGE1_ROOT_JOBS:
            continue
        for raw_line in job.raw_body.splitlines():
            stripped = raw_line.strip()
            if not stripped or stripped.startswith("#"):
                continue
            if stripped.startswith("runs-on:"):
                continue
            exprs = _GHA_EXPR_BLOCK_RE.findall(stripped)
            if not exprs and stripped.startswith("if:"):
                exprs = [stripped.split(":", 1)[1].strip()]
            for expr in exprs:
                if match := _RAW_SINGLE_EVENT_PAYLOAD_RE.search(expr):
                    issues.append(
                        f"GEN-043g jobs.{job_id}: raw single-event payload ref "
                        f"{match.group(0)!r} in {stripped!r} (consume CiPlan field instead)"
                    )
                if match := _RAW_EVENT_OR_REF_PREDICATE_RE.search(expr):
                    issues.append(
                        f"GEN-043g jobs.{job_id}: raw event/ref predicate "
                        f"{match.group(0)!r} in {stripped!r} (consume CiPlan field instead)"
                    )


def check_workflow_drift(
    workflow_path: Path = DEFAULT_WORKFLOW,
    *,
    workflows_dir: Path | None = None,
) -> DriftReport:
    """Verify `workflow_path` matches the typed `CiPlan`/`WindowsE2ePlan` DSL contract."""
    contract = build_contract()
    if not workflow_path.is_file():
        return DriftReport(
            False, str(workflow_path), (f"workflow not found: {workflow_path}",)
        )

    text = workflow_path.read_text(encoding="utf-8")
    jobs = extract_jobs(text)
    issues: list[str] = []
    check_planners(issues, jobs, contract.planners)
    check_job_gates(issues, jobs, contract.job_gates)
    check_with_inputs(issues, jobs, contract.with_inputs)
    _check_step_expressions(issues, jobs, contract)
    _check_downstream_raw_event_refs(issues, jobs)
    check_job_id_enum_parity(
        issues,
        "ci.yml",
        jobs,
        ci_workflow_job_ids(),
        enum_label="ci_summary_diagnostics.CiJobId",
    )
    check_flat_bool_gates(issues, text)

    for match in _LEGACY_MODE_FULL_RE.finditer(text):
        issues.append(
            f"legacy stringly full-mode check still present: {match.group(0)!r} "
            "(use fromJSON(needs.ci-mode.outputs.plan).run_full_e2e)"
        )

    resolved_wf_dir = workflows_dir or (
        workflow_path.parent
        if (workflow_path.parent / "_ci-cross-build-linux.yml").is_file()
        else DEFAULT_WORKFLOW.parent
    )
    artifact_report = check_workflow_artifacts_and_calls(
        workflow_path, workflows_dir=resolved_wf_dir
    )
    issues.extend(artifact_report.issues)

    return DriftReport(
        in_sync=not issues, path=str(workflow_path), issues=tuple(issues)
    )


def main(argv: list[str] | None = None) -> int:
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument(
        "--check",
        action="store_true",
        default=True,
        help="verify ci.yml matches the typed PlanRef[CiPlan]/PlanRef[WindowsE2ePlan] contract",
    )
    parser.add_argument(
        "--workflow",
        type=Path,
        default=DEFAULT_WORKFLOW,
        help="path to ci.yml (defaults to .github/workflows/ci.yml)",
    )
    args = parser.parse_args(argv)
    report = check_workflow_drift(args.workflow)
    if not report.in_sync:
        print(f"error: {report.path} drifted from CiPlan typed workflow spec:")
        for issue in report.issues:
            print(f"  - {issue}")
        return 1
    print(f"ci_workflow_spec: {report.path} is in sync (0 drift issues).")
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
