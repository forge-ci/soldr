#!/usr/bin/env python3
"""Typed Workflow Gate Spec & `--check` drift verifier for `auto-release.yml` (soldr#5607, #5753).

Defines the Stage-2 workflow orchestration contract for `.github/workflows/auto-release.yml`
using shared `# pyright: strict` `PlanRef[T]` / `Expr[T]` primitives (`when_plan` +
`when_gated`) from `_workflow_spec_dsl.py`, plus `ReleaseJob` enum parity and
artifact/reusable-call verification.

Usage:
    uv run --no-project --python 3.13 python .github/scripts/auto_release_workflow_spec.py --check
"""

# pyright: strict, reportUnnecessaryComparison=error, reportUnnecessaryContains=error, reportMatchNotExhaustive=error

from __future__ import annotations

import argparse
import re
import sys
from collections.abc import Mapping
from dataclasses import dataclass
from pathlib import Path
from typing import NamedTuple, TypeVar

_T = TypeVar("_T")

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
    check_equal,
    check_flat_bool_gates,
    check_job_gates,
    check_job_id_enum_parity,
    check_planners,
    check_workflow_artifacts_and_calls,
    extract_jobs,
    forge_quick_runs_on,
    plan_ref,
    when_gated,
    when_plan,
)
from dev_build_gate import DevGatePlan  # noqa: E402
from release_plan import (  # noqa: E402
    PostGithubGatePlan,
    PostPublishGatePlan,
    PostPypiGatePlan,
    PostVerifyGatePlan,
    PrePublishGatePlan,
    PreSmokeGatePlan,
    ReleaseJob,
    ReleasePlan,
    release_job_wire,
    workflow_release_job_ids,
)

__all__ = [
    "DEFAULT_WORKFLOW",
    "DEV_GATE_PLAN",
    "POST_GITHUB_GATE",
    "POST_PUBLISH_GATE",
    "POST_PYPI_GATE",
    "POST_VERIFY_GATE",
    "PREPARE_PLAN",
    "PRE_PUBLISH_GATE",
    "PRE_SMOKE_GATE",
    "AutoReleaseWorkflowContract",
    "DriftReport",
    "Expr",
    "GateExpr",
    "JobGateExpectation",
    "PlanBinding",
    "PlanField",
    "PlanRef",
    "PlannerBindingExpectation",
    "build_contract",
    "check_workflow_drift",
    "main",
    "plan_ref",
    "when_gated",
    "when_plan",
]

REPO_ROOT = _SCRIPT_DIR.parents[1]
DEFAULT_WORKFLOW = REPO_ROOT / ".github" / "workflows" / "auto-release.yml"
RELEASE_PLAN_SCRIPT_REL = ".github/scripts/release_plan.py"
DEV_GATE_SCRIPT_REL = ".github/scripts/dev_build_gate.py"

_RAW_SINGLE_EVENT_PAYLOAD_RE = re.compile(
    r"\bgithub\.event\.[A-Za-z_][A-Za-z0-9_]*\.[A-Za-z_][A-Za-z0-9_.-]*"
)
_RAW_EVENT_OR_REF_PREDICATE_RE = re.compile(
    r"\bgithub\.(?:event_name|ref_name|ref)\s*(?:==|!=)"
)
_CANONICAL_FORGE_QUICK_RUNS_ON = forge_quick_runs_on()


# --- Typed `auto-release.yml` orchestration contract --------------------------


PREPARE_PLAN: PlanRef[ReleasePlan] = plan_ref(
    release_job_wire(ReleaseJob.PREPARE),
    ReleasePlan,
    script_path=RELEASE_PLAN_SCRIPT_REL,
)
PRE_SMOKE_GATE: PlanRef[PreSmokeGatePlan] = plan_ref(
    release_job_wire(ReleaseJob.PRE_SMOKE_GATE),
    PreSmokeGatePlan,
    script_path=RELEASE_PLAN_SCRIPT_REL,
)
PRE_PUBLISH_GATE: PlanRef[PrePublishGatePlan] = plan_ref(
    release_job_wire(ReleaseJob.PRE_PUBLISH_GATE),
    PrePublishGatePlan,
    script_path=RELEASE_PLAN_SCRIPT_REL,
)
POST_GITHUB_GATE: PlanRef[PostGithubGatePlan] = plan_ref(
    release_job_wire(ReleaseJob.POST_GITHUB_GATE),
    PostGithubGatePlan,
    script_path=RELEASE_PLAN_SCRIPT_REL,
)
POST_VERIFY_GATE: PlanRef[PostVerifyGatePlan] = plan_ref(
    release_job_wire(ReleaseJob.POST_VERIFY_GATE),
    PostVerifyGatePlan,
    script_path=RELEASE_PLAN_SCRIPT_REL,
)
POST_PYPI_GATE: PlanRef[PostPypiGatePlan] = plan_ref(
    release_job_wire(ReleaseJob.POST_PYPI_GATE),
    PostPypiGatePlan,
    script_path=RELEASE_PLAN_SCRIPT_REL,
)
POST_PUBLISH_GATE: PlanRef[PostPublishGatePlan] = plan_ref(
    release_job_wire(ReleaseJob.POST_PUBLISH_GATE),
    PostPublishGatePlan,
    script_path=RELEASE_PLAN_SCRIPT_REL,
)
DEV_GATE_PLAN: PlanRef[DevGatePlan] = plan_ref(
    release_job_wire(ReleaseJob.DEV_GATE),
    DevGatePlan,
    script_path=DEV_GATE_SCRIPT_REL,
)


@dataclass(frozen=True)
class AutoReleaseWorkflowContract:
    """Typed orchestration contract for `.github/workflows/auto-release.yml`."""

    planners: tuple[PlannerBindingExpectation, ...]
    job_gates: tuple[JobGateExpectation, ...]
    macos_arm64_runner_expr: str
    windows_smoke_flags_expr: str
    pypi_preflight_if_expr: str
    promotion_gate_if_expr: str
    promotion_run_id_expr: str
    npm_checkout_ref_expr: str
    npm_recovery_verify_if_expr: str
    npm_recovery_validate_if_expr: str
    npm_release_ref_expr: str


def _guarded_plan_expr(field: PlanField[_T]) -> str:
    path = ".".join(field.field_path)
    return f"${{{{ fromJSON(needs.{field.job_id}.outputs.{field.output_key} || '{{}}').{path} }}}}"


def build_contract() -> AutoReleaseWorkflowContract:
    """Construct the `# pyright: strict` typed contract for `auto-release.yml`."""
    allow_smoke = when_gated(PRE_SMOKE_GATE.field(lambda p: p.allow_smoke))
    run_advisory = when_plan(PREPARE_PLAN.field(lambda p: p.run_advisory_macos_replay))
    run_dev = when_plan(DEV_GATE_PLAN.field(lambda p: p.run_dev))
    run_pypi_preflight = PREPARE_PLAN.field(lambda p: p.run_pypi_preflight)
    run_promotion_gate = PREPARE_PLAN.field(lambda p: p.run_promotion_gate)
    promote_run_id = PREPARE_PLAN.field(lambda p: p.promote_run_id)
    npm_checkout_ref = PREPARE_PLAN.field(lambda p: p.npm_checkout_ref)
    is_npm_recovery = PREPARE_PLAN.field(lambda p: p.is_npm_recovery)
    use_explicit_npm_ref = PREPARE_PLAN.field(lambda p: p.use_explicit_npm_release_ref)
    npm_release_ref = PREPARE_PLAN.field(lambda p: p.npm_release_ref)
    windows_smoke_flags = PREPARE_PLAN.field(lambda p: p.windows_smoke_flags)
    macos_arm64_runner = PREPARE_PLAN.field(lambda p: p.macos_arm64_runner)

    return AutoReleaseWorkflowContract(
        planners=(
            PlannerBindingExpectation(
                release_job_wire(ReleaseJob.PREPARE),
                PREPARE_PLAN.binding(),
                "${{ steps.plan.outputs.plan }}",
            ),
            PlannerBindingExpectation(
                release_job_wire(ReleaseJob.PRE_SMOKE_GATE),
                PRE_SMOKE_GATE.binding(),
                "${{ steps.gate.outputs.plan }}",
            ),
            PlannerBindingExpectation(
                release_job_wire(ReleaseJob.PRE_PUBLISH_GATE),
                PRE_PUBLISH_GATE.binding(),
                "${{ steps.gate.outputs.plan }}",
            ),
            PlannerBindingExpectation(
                release_job_wire(ReleaseJob.POST_GITHUB_GATE),
                POST_GITHUB_GATE.binding(),
                "${{ steps.gate.outputs.plan }}",
            ),
            PlannerBindingExpectation(
                release_job_wire(ReleaseJob.POST_VERIFY_GATE),
                POST_VERIFY_GATE.binding(),
                "${{ steps.gate.outputs.plan }}",
            ),
            PlannerBindingExpectation(
                release_job_wire(ReleaseJob.POST_PYPI_GATE),
                POST_PYPI_GATE.binding(),
                "${{ steps.gate.outputs.plan }}",
            ),
            PlannerBindingExpectation(
                release_job_wire(ReleaseJob.POST_PUBLISH_GATE),
                POST_PUBLISH_GATE.binding(),
                "${{ steps.gate.outputs.plan }}",
            ),
            PlannerBindingExpectation(
                release_job_wire(ReleaseJob.DEV_GATE),
                DEV_GATE_PLAN.binding(),
                "${{ steps.gate.outputs.plan }}",
            ),
        ),
        job_gates=(
            JobGateExpectation(
                release_job_wire(ReleaseJob.FULL_CI_GATE),
                when_plan(PREPARE_PLAN.field(lambda p: p.run_full_ci_gate)),
            ),
            JobGateExpectation(
                release_job_wire(ReleaseJob.BUILD),
                when_plan(PREPARE_PLAN.field(lambda p: p.run_build)),
            ),
            JobGateExpectation(
                release_job_wire(ReleaseJob.BUILD_SDIST),
                when_plan(PREPARE_PLAN.field(lambda p: p.run_build_sdist)),
            ),
            JobGateExpectation(
                release_job_wire(ReleaseJob.SMOKE_MACOS_X64), allow_smoke
            ),
            JobGateExpectation(
                release_job_wire(ReleaseJob.SMOKE_MACOS_ARM64), allow_smoke
            ),
            JobGateExpectation(release_job_wire(ReleaseJob.SMOKE_WINDOWS), allow_smoke),
            JobGateExpectation(
                release_job_wire(ReleaseJob.E2E_MACOS_X64_BUILD), run_advisory
            ),
            JobGateExpectation(
                release_job_wire(ReleaseJob.E2E_MACOS_X64_REPLAY), run_advisory
            ),
            JobGateExpectation(
                release_job_wire(ReleaseJob.RELEASE_EXECUTION_CONTRACT),
                when_plan(PREPARE_PLAN.field(lambda p: p.run_execution_contract)),
            ),
            JobGateExpectation(
                release_job_wire(ReleaseJob.PUBLISH),
                when_gated(PRE_PUBLISH_GATE.field(lambda p: p.allow_publish_github)),
            ),
            JobGateExpectation(
                release_job_wire(ReleaseJob.VERIFY_GITHUB_RELEASE),
                when_gated(POST_GITHUB_GATE.field(lambda p: p.allow_verify_github)),
            ),
            JobGateExpectation(
                release_job_wire(ReleaseJob.PUBLISH_PYPI),
                when_gated(POST_VERIFY_GATE.field(lambda p: p.allow_publish_pypi)),
            ),
            JobGateExpectation(
                release_job_wire(ReleaseJob.SMOKE_PUBLISHED_DYLINT),
                when_gated(POST_PYPI_GATE.field(lambda p: p.allow_smoke_dylint)),
            ),
            JobGateExpectation(
                release_job_wire(ReleaseJob.PUBLISH_NPM),
                when_gated(POST_PYPI_GATE.field(lambda p: p.allow_publish_npm)),
            ),
            JobGateExpectation(
                release_job_wire(ReleaseJob.RELEASE_COMPLETENESS),
                when_gated(POST_PUBLISH_GATE.field(lambda p: p.allow_completeness)),
            ),
            JobGateExpectation(release_job_wire(ReleaseJob.DEV_BUILD), run_dev),
            JobGateExpectation(release_job_wire(ReleaseJob.DEV_PUBLISH), run_dev),
        ),
        macos_arm64_runner_expr=(
            f"${{{{ fromJSON(needs.{macos_arm64_runner.job_id}.outputs.plan || '{{}}')."
            f"{macos_arm64_runner.field_path[0]} || 'macos-15' }}}}"
        ),
        windows_smoke_flags_expr=_guarded_plan_expr(windows_smoke_flags),
        pypi_preflight_if_expr=(
            f"${{{{ fromJSON(steps.plan.outputs.plan || '{{}}')."
            f"{run_pypi_preflight.field_path[0]} }}}}"
        ),
        promotion_gate_if_expr=_guarded_plan_expr(run_promotion_gate),
        promotion_run_id_expr=_guarded_plan_expr(promote_run_id),
        npm_checkout_ref_expr=_guarded_plan_expr(npm_checkout_ref),
        npm_recovery_verify_if_expr=_guarded_plan_expr(is_npm_recovery),
        npm_recovery_validate_if_expr=_guarded_plan_expr(use_explicit_npm_ref),
        npm_release_ref_expr=_guarded_plan_expr(npm_release_ref),
    )


def _check_downstream_no_raw_event_bypasses(
    issues: list[str],
    jobs: Mapping[str, ParsedJob],
    planner_job_ids: frozenset[str],
) -> None:
    """GEN-043g: forbid raw event payload or event/ref predicates in downstream jobs."""
    for job_id, job in jobs.items():
        if job_id in planner_job_ids:
            continue
        for raw_line in job.raw_body.splitlines():
            stripped = raw_line.strip()
            if not stripped or stripped.startswith("#"):
                continue
            if stripped == f"runs-on: {_CANONICAL_FORGE_QUICK_RUNS_ON}":
                continue
            for match in _RAW_SINGLE_EVENT_PAYLOAD_RE.finditer(stripped):
                issues.append(
                    f"GEN-043g jobs.{job_id}: raw single-event payload reference "
                    f"{match.group(0)!r} in downstream job"
                )
            for match in _RAW_EVENT_OR_REF_PREDICATE_RE.finditer(stripped):
                issues.append(
                    f"GEN-043g jobs.{job_id}: raw event/ref decision predicate "
                    f"{match.group(0)!r} in downstream job"
                )


def _check_step_expr(
    issues: list[str],
    jobs: Mapping[str, ParsedJob],
    job_id: str,
    expr: str,
    label: str,
) -> None:
    job = jobs.get(job_id)
    if job is not None and expr not in job.raw_body:
        issues.append(f"jobs.{job_id} ({label}): missing {expr!r}")


def check_workflow_drift(
    workflow_path: Path = DEFAULT_WORKFLOW,
    *,
    workflows_dir: Path | None = None,
) -> DriftReport:
    """Verify `workflow_path` matches the typed `auto-release.yml` DSL contract."""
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
    check_job_id_enum_parity(
        issues,
        "auto-release.yml",
        jobs,
        workflow_release_job_ids(),
        enum_label="release_plan.ReleaseJob",
    )

    arm_smoke = jobs.get(release_job_wire(ReleaseJob.SMOKE_MACOS_ARM64))
    if arm_smoke is not None:
        check_equal(
            issues,
            "jobs.smoke_macos_arm64.runs-on",
            arm_smoke.scalar("runs-on"),
            contract.macos_arm64_runner_expr,
        )

    _check_step_expr(
        issues,
        jobs,
        release_job_wire(ReleaseJob.SMOKE_WINDOWS),
        contract.windows_smoke_flags_expr,
        "windows_smoke_flags",
    )
    _check_step_expr(
        issues,
        jobs,
        release_job_wire(ReleaseJob.PREPARE),
        contract.pypi_preflight_if_expr,
        "run_pypi_preflight",
    )
    _check_step_expr(
        issues,
        jobs,
        release_job_wire(ReleaseJob.FULL_CI_GATE),
        contract.promotion_gate_if_expr,
        "run_promotion_gate",
    )
    _check_step_expr(
        issues,
        jobs,
        release_job_wire(ReleaseJob.FULL_CI_GATE),
        contract.promotion_run_id_expr,
        "promote_run_id",
    )
    npm_job_id = release_job_wire(ReleaseJob.PUBLISH_NPM)
    _check_step_expr(
        issues, jobs, npm_job_id, contract.npm_checkout_ref_expr, "npm_checkout_ref"
    )
    _check_step_expr(
        issues,
        jobs,
        npm_job_id,
        contract.npm_recovery_verify_if_expr,
        "is_npm_recovery",
    )
    _check_step_expr(
        issues,
        jobs,
        npm_job_id,
        contract.npm_recovery_validate_if_expr,
        "use_explicit_npm_release_ref",
    )
    _check_step_expr(
        issues, jobs, npm_job_id, contract.npm_release_ref_expr, "npm_release_ref"
    )

    planner_job_ids = frozenset(planner.job_id for planner in contract.planners)
    _check_downstream_no_raw_event_bypasses(issues, jobs, planner_job_ids)
    check_flat_bool_gates(issues, text)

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


class _CliArgs(NamedTuple):
    workflow: Path


def parse_cli_args(parser: argparse.ArgumentParser, argv: list[str] | None) -> _CliArgs:
    raw = parser.parse_args(argv)
    return _CliArgs(workflow=raw.workflow)


def main(argv: list[str] | None = None) -> int:
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument(
        "--check",
        action="store_true",
        default=True,
        help="verify auto-release.yml matches the typed ReleasePlan/GatePlan DSL contract",
    )
    parser.add_argument(
        "--workflow",
        type=Path,
        default=DEFAULT_WORKFLOW,
        help="path to auto-release.yml (defaults to .github/workflows/auto-release.yml)",
    )
    args = parse_cli_args(parser, argv)
    report = check_workflow_drift(args.workflow)
    if not report.in_sync:
        print(f"error: {report.path} drifted from auto-release typed workflow spec:")
        for issue in report.issues:
            print(f"  - {issue}")
        return 1
    print(f"auto_release_workflow_spec: {report.path} is in sync (0 drift issues).")
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
