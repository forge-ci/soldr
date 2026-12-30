#!/usr/bin/env python3
"""Typed Workflow Gate Spec & `--check` drift verifier for `cache-budget.yml` (soldr#5607, #5753).

Defines the Stage-2 workflow orchestration contract for `.github/workflows/cache-budget.yml`
using shared `# pyright: strict` `PlanRef[CacheBudgetPlan]` / `Expr[T]` primitives from
`_workflow_spec_dsl.py`.

Usage:
    uv run --no-project --python 3.13 python .github/scripts/cache_budget_workflow_spec.py --check
"""

# pyright: strict, reportUnnecessaryComparison=error, reportUnnecessaryContains=error, reportMatchNotExhaustive=error

from __future__ import annotations

import argparse
import dataclasses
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
    OutputMapping,
    ParsedJob,
    PlanBinding,
    PlanField,
    PlanRef,
    check_equal,
    check_flat_bool_gates,
    extract_jobs,
    forge_quick_runs_on,
    is_on_root,
    plan_ref,
    routed_quick_runs_on,
    split_kv,
    when_gated,
    when_plan,
)
from cache_budget_plan import (  # noqa: E402
    CacheBudgetPlan,
    EventKind,
    parse_event_kind,
)

__all__ = [
    "CACHE_BUDGET_PLAN",
    "DEFAULT_WORKFLOW",
    "DIAGNOSTIC_PLAN_FIELDS",
    "CacheBudgetWorkflowContract",
    "DriftReport",
    "Expr",
    "GateExpr",
    "OutputMapping",
    "PlanBinding",
    "PlanField",
    "PlanRef",
    "build_contract",
    "check_workflow_drift",
    "forge_quick_runs_on",
    "main",
    "plan_ref",
    "routed_quick_runs_on",
    "when_gated",
    "when_plan",
]

REPO_ROOT = _SCRIPT_DIR.parents[1]
DEFAULT_WORKFLOW = REPO_ROOT / ".github" / "workflows" / "cache-budget.yml"
PLAN_SCRIPT_REL = ".github/scripts/cache_budget_plan.py"
CI_PRE_USES = "./.github/workflows/ci-pre.yml"
QUICK_FALLBACK_OUTPUT = "${{ steps.route.outputs.quick-runs-on || '\"ubuntu-24.04\"' }}"
DIAGNOSTIC_PLAN_FIELDS: frozenset[str] = frozenset({"reason", "summary"})

_CACHE_BUDGET_FLAT_BOOL_RE = re.compile(
    r"\bneeds\.plan\.outputs\.[A-Za-z0-9_-]+\s*(?:==\s*'true'|!=\s*'false')",
    re.IGNORECASE,
)
_RAW_SINGLE_EVENT_PAYLOAD_RE = re.compile(
    r"\bgithub\.event\.[A-Za-z_][A-Za-z0-9_]*\.[A-Za-z_][A-Za-z0-9_.-]*"
)
_RAW_EVENT_OR_REF_PREDICATE_RE = re.compile(
    r"\bgithub\.(?:event_name|ref_name|ref)\s*(?:==|!=)"
)
_CANONICAL_FORGE_QUICK_RUNS_ON = forge_quick_runs_on()


# --- Typed `cache-budget.yml` orchestration contract --------------------------


CACHE_BUDGET_PLAN: PlanRef[CacheBudgetPlan] = plan_ref(
    "plan",
    CacheBudgetPlan,
    script_path=PLAN_SCRIPT_REL,
)


@dataclass(frozen=True)
class CacheBudgetWorkflowContract:
    """Typed orchestration contract for `.github/workflows/cache-budget.yml`."""

    allowed_triggers: frozenset[EventKind]
    forbidden_triggers: frozenset[EventKind]
    plan_binding: PlanBinding
    plan_runs_on: str
    plan_outputs: tuple[OutputMapping, ...]
    ci_pre_gate: GateExpr
    ci_pre_uses: str
    ci_pre_run_janitor: PlanField[bool]
    ci_pre_run_budget: PlanField[bool]
    queue_sweep_gate: GateExpr
    queue_sweep_runs_on: str
    closed_pr_cleanup_gate: GateExpr
    closed_pr_cleanup_runs_on: str
    closed_pr_checkout_ref_expr: str
    closed_pr_ref_expr: str
    consumed_plan_fields: frozenset[str]


def _guarded_plan_expr(field: PlanField[_T]) -> str:
    path = ".".join(field.field_path)
    return f"${{{{ fromJSON(needs.{field.job_id}.outputs.{field.output_key} || '{{}}').{path} }}}}"


def build_contract() -> CacheBudgetWorkflowContract:
    """Construct the `# pyright: strict` typed contract for `cache-budget.yml`."""
    run_ci_pre = CACHE_BUDGET_PLAN.field(lambda p: p.run_ci_pre)
    run_janitor = CACHE_BUDGET_PLAN.field(lambda p: p.run_janitor)
    run_budget = CACHE_BUDGET_PLAN.field(lambda p: p.run_budget)
    run_queue_sweep = CACHE_BUDGET_PLAN.field(lambda p: p.run_queue_sweep)
    run_closed_pr_cleanup = CACHE_BUDGET_PLAN.field(lambda p: p.run_closed_pr_cleanup)
    closed_pr_ref = CACHE_BUDGET_PLAN.field(lambda p: p.closed_pr_ref)
    default_branch = CACHE_BUDGET_PLAN.field(lambda p: p.default_branch)
    consumed = frozenset(
        field.field_path[0]
        for field in (
            run_ci_pre,
            run_janitor,
            run_budget,
            run_queue_sweep,
            run_closed_pr_cleanup,
            closed_pr_ref,
            default_branch,
        )
    )
    return CacheBudgetWorkflowContract(
        allowed_triggers=frozenset(
            {
                EventKind.PULL_REQUEST,
                EventKind.WORKFLOW_RUN,
                EventKind.SCHEDULE,
                EventKind.WORKFLOW_DISPATCH,
            }
        ),
        forbidden_triggers=frozenset({EventKind.PUSH}),
        plan_binding=CACHE_BUDGET_PLAN.binding(),
        plan_runs_on=forge_quick_runs_on(),
        plan_outputs=(
            OutputMapping("plan", "${{ steps.decide.outputs.plan }}"),
            OutputMapping("quick-runs-on", QUICK_FALLBACK_OUTPUT),
        ),
        ci_pre_gate=when_plan(run_ci_pre),
        ci_pre_uses=CI_PRE_USES,
        ci_pre_run_janitor=run_janitor,
        ci_pre_run_budget=run_budget,
        queue_sweep_gate=when_plan(run_queue_sweep),
        queue_sweep_runs_on=routed_quick_runs_on("plan"),
        closed_pr_cleanup_gate=when_plan(run_closed_pr_cleanup),
        closed_pr_cleanup_runs_on=routed_quick_runs_on("plan"),
        closed_pr_checkout_ref_expr=_guarded_plan_expr(default_branch),
        closed_pr_ref_expr=_guarded_plan_expr(closed_pr_ref),
        consumed_plan_fields=consumed,
    )


def _extract_triggers(text: str) -> tuple[EventKind, ...]:
    lines = text.splitlines()
    on_start: int | None = None
    for idx, line in enumerate(lines):
        if is_on_root(line):
            on_start = idx + 1
            break
    if on_start is None:
        return ()

    events: list[EventKind] = []
    for idx in range(on_start, len(lines)):
        raw = lines[idx]
        stripped = raw.strip()
        if not stripped or stripped.startswith("#"):
            continue
        indent = len(raw) - len(raw.lstrip())
        if indent == 0:
            break
        if indent == 2:
            kv = split_kv(stripped)
            if kv is not None:
                events.append(parse_event_kind(kv.key))
    return tuple(events)


def _check_triggers(
    issues: list[str],
    triggers: tuple[EventKind, ...],
    contract: CacheBudgetWorkflowContract,
) -> None:
    declared = frozenset(triggers)
    forbidden_present = sorted(
        event.value for event in declared & contract.forbidden_triggers
    )
    if forbidden_present:
        issues.append(
            f"on: declares forbidden trigger(s) {forbidden_present!r} "
            "(feature-branch push churn, soldr#5628)"
        )
    if declared != contract.allowed_triggers:
        missing = sorted(event.value for event in contract.allowed_triggers - declared)
        extra = sorted(
            event.value
            for event in declared
            - contract.allowed_triggers
            - contract.forbidden_triggers
        )
        if missing:
            issues.append(f"on: missing required trigger(s): {missing!r}")
        if extra:
            issues.append(f"on: unexpected trigger(s): {extra!r}")


def _check_plan_job(
    issues: list[str],
    jobs: dict[str, ParsedJob],
    contract: CacheBudgetWorkflowContract,
) -> None:
    plan_job = jobs.get("plan")
    if plan_job is None:
        issues.append("jobs.plan: missing job")
        return
    binding = contract.plan_binding.comment()
    if binding not in plan_job.header_comments:
        issues.append(
            f"jobs.plan header comment: missing {binding!r} "
            f"(found {plan_job.header_comments!r})"
        )
    check_equal(
        issues,
        "jobs.plan.runs-on",
        plan_job.scalar("runs-on"),
        contract.plan_runs_on,
    )
    check_equal(
        issues, "jobs.plan.outputs", plan_job.output_entries(), contract.plan_outputs
    )


def _check_consumer_jobs(
    issues: list[str],
    jobs: dict[str, ParsedJob],
    contract: CacheBudgetWorkflowContract,
) -> None:
    ci_pre = jobs.get("ci-pre")
    if ci_pre is None:
        issues.append("jobs.ci-pre: missing job")
    else:
        check_equal(
            issues, "jobs.ci-pre.needs", ci_pre.needs, contract.ci_pre_gate.needs
        )
        check_equal(
            issues,
            "jobs.ci-pre.if",
            ci_pre.scalar("if"),
            contract.ci_pre_gate.expression,
        )
        check_equal(
            issues, "jobs.ci-pre.uses", ci_pre.scalar("uses"), contract.ci_pre_uses
        )
        check_equal(
            issues,
            "jobs.ci-pre.with.run-janitor",
            ci_pre.with_input("run-janitor"),
            contract.ci_pre_run_janitor.as_gha(),
        )
        check_equal(
            issues,
            "jobs.ci-pre.with.run-budget",
            ci_pre.with_input("run-budget"),
            contract.ci_pre_run_budget.as_gha(),
        )

    sweep = jobs.get("queue-cache-sweep")
    if sweep is None:
        issues.append("jobs.queue-cache-sweep: missing job")
    else:
        check_equal(
            issues,
            "jobs.queue-cache-sweep.needs",
            sweep.needs,
            contract.queue_sweep_gate.needs,
        )
        check_equal(
            issues,
            "jobs.queue-cache-sweep.if",
            sweep.scalar("if"),
            contract.queue_sweep_gate.expression,
        )
        check_equal(
            issues,
            "jobs.queue-cache-sweep.runs-on",
            sweep.scalar("runs-on"),
            contract.queue_sweep_runs_on,
        )

    cleanup = jobs.get("closed-pr-cleanup")
    if cleanup is None:
        issues.append("jobs.closed-pr-cleanup: missing job")
    else:
        check_equal(
            issues,
            "jobs.closed-pr-cleanup.needs",
            cleanup.needs,
            contract.closed_pr_cleanup_gate.needs,
        )
        check_equal(
            issues,
            "jobs.closed-pr-cleanup.if",
            cleanup.scalar("if"),
            contract.closed_pr_cleanup_gate.expression,
        )
        check_equal(
            issues,
            "jobs.closed-pr-cleanup.runs-on",
            cleanup.scalar("runs-on"),
            contract.closed_pr_cleanup_runs_on,
        )
        if contract.closed_pr_checkout_ref_expr not in cleanup.raw_body:
            issues.append(
                "jobs.closed-pr-cleanup (default_branch): missing "
                f"{contract.closed_pr_checkout_ref_expr!r}"
            )
        if contract.closed_pr_ref_expr not in cleanup.raw_body:
            issues.append(
                "jobs.closed-pr-cleanup (closed_pr_ref): missing "
                f"{contract.closed_pr_ref_expr!r}"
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


def check_workflow_drift(workflow_path: Path = DEFAULT_WORKFLOW) -> DriftReport:
    """Verify `workflow_path` matches the typed `CacheBudgetPlan` DSL contract."""
    contract = build_contract()
    issues: list[str] = []
    if not workflow_path.is_file():
        return DriftReport(
            False, str(workflow_path), (f"workflow not found: {workflow_path}",)
        )

    text = workflow_path.read_text(encoding="utf-8")
    _check_triggers(issues, _extract_triggers(text), contract)
    jobs = extract_jobs(text)
    _check_plan_job(issues, jobs, contract)
    _check_consumer_jobs(issues, jobs, contract)
    _check_downstream_no_raw_event_bypasses(issues, jobs, frozenset({"plan"}))

    declared_non_diag = frozenset(
        field.name
        for field in dataclasses.fields(CacheBudgetPlan)
        if field.name not in DIAGNOSTIC_PLAN_FIELDS
    )
    orphaned = sorted(declared_non_diag - contract.consumed_plan_fields)
    if orphaned:
        issues.append(f"CacheBudgetPlan has unconsumed fields: {orphaned!r}")

    check_flat_bool_gates(issues, text, pattern=_CACHE_BUDGET_FLAT_BOOL_RE)

    return DriftReport(
        in_sync=not issues, path=str(workflow_path), issues=tuple(issues)
    )


class _CliArgs(NamedTuple):
    check: bool
    workflow: Path


def _parse_cli_args(
    parser: argparse.ArgumentParser, argv: list[str] | None
) -> _CliArgs:
    raw = parser.parse_args(argv)
    if not isinstance(raw.check, bool) or not isinstance(raw.workflow, Path):
        raise ValueError("Invalid parsed command-line arguments")
    return _CliArgs(check=raw.check, workflow=raw.workflow)


def main(argv: list[str] | None = None) -> int:
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument(
        "--check",
        action="store_true",
        default=True,
        help="verify cache-budget.yml matches the typed PlanRef[CacheBudgetPlan] contract",
    )
    parser.add_argument(
        "--workflow",
        type=Path,
        default=DEFAULT_WORKFLOW,
        help="path to cache-budget.yml (defaults to .github/workflows/cache-budget.yml)",
    )
    args = _parse_cli_args(parser, argv)
    report = check_workflow_drift(args.workflow)
    if not report.in_sync:
        print(f"error: {report.path} drifted from CacheBudgetPlan typed workflow spec:")
        for issue in report.issues:
            print(f"  - {issue}")
        return 1
    print(f"cache_budget_workflow_spec: {report.path} is in sync (0 drift issues).")
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
