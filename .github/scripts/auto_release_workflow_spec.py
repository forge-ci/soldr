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


def build_contract() -> AutoReleaseWorkflowContract:
    """Construct the `# pyright: strict` typed contract for `auto-release.yml`."""
    allow_smoke = when_gated(PRE_SMOKE_GATE.field(lambda p: p.allow_smoke))
    run_advisory = when_plan(PREPARE_PLAN.field(lambda p: p.run_advisory_macos_replay))
    run_dev = when_plan(DEV_GATE_PLAN.field(lambda p: p.run_dev))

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
            "${{ fromJSON(needs.prepare.outputs.plan || '{}').macos_arm64_runner || 'macos-15' }}"
        ),
        windows_smoke_flags_expr=(
            "${{ fromJSON(needs.prepare.outputs.plan || '{}').windows_smoke_flags }}"
        ),
    )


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

    win_smoke = jobs.get(release_job_wire(ReleaseJob.SMOKE_WINDOWS))
    if win_smoke is not None:
        if contract.windows_smoke_flags_expr not in win_smoke.raw_body:
            issues.append(
                f"jobs.smoke_windows steps: missing {contract.windows_smoke_flags_expr!r}"
            )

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
    args = parser.parse_args(argv)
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
