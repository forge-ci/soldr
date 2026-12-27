#!/usr/bin/env python3
"""Typed Workflow Gate Spec & `--check` drift verifier for `cache-budget.yml` (soldr#5607).

Defines the Stage-2 workflow orchestration contract for `.github/workflows/cache-budget.yml`
using `# pyright: strict` `PlanRef[CacheBudgetPlan]` / `Expr[T]` primitives that match
`ci_lint.workflow_dsl` byte-for-byte while staying stdlib-only so `basedpyright --strict`
and `--check` execute offline with zero third-party packages.

Usage:
    uv run --no-project --python 3.13 python .github/scripts/cache_budget_workflow_spec.py --check
"""

# pyright: strict, reportUnnecessaryComparison=error, reportUnnecessaryContains=error, reportMatchNotExhaustive=error

from __future__ import annotations

import argparse
import dataclasses
import re
import sys
import typing
from collections.abc import Callable
from dataclasses import dataclass
from enum import Enum
from pathlib import Path
from typing import Generic, TypeVar, cast

_SCRIPT_DIR = Path(__file__).resolve().parent
if str(_SCRIPT_DIR) not in sys.path:
    sys.path.insert(0, str(_SCRIPT_DIR))

from cache_budget_plan import (  # noqa: E402
    CacheBudgetPlan,
    EventKind,
    parse_event_kind,
)

REPO_ROOT = _SCRIPT_DIR.parents[1]
DEFAULT_WORKFLOW = REPO_ROOT / ".github" / "workflows" / "cache-budget.yml"
PLAN_SCRIPT_REL = ".github/scripts/cache_budget_plan.py"
CI_PRE_USES = "./.github/workflows/ci-pre.yml"
CLOSED_PR_IF = "${{ github.event_name == 'pull_request' }}"
QUICK_FALLBACK_OUTPUT = "${{ steps.route.outputs.quick-runs-on || '\"ubuntu-24.04\"' }}"
DIAGNOSTIC_PLAN_FIELDS: frozenset[str] = frozenset({"reason", "summary"})

T = TypeVar("T")
TSchema = TypeVar("TSchema")
TVal = TypeVar("TVal")

_IDENT_RE = re.compile(r"^[A-Za-z_][A-Za-z0-9_-]*$")
_FLAT_PLAN_BOOL_RE = re.compile(
    r"\bneeds\.plan\.outputs\.[A-Za-z0-9_-]+\s*(?:==\s*'true'|!=\s*'false')",
    re.IGNORECASE,
)


def _validate_identifier(value: str, *, label: str) -> None:
    if not _IDENT_RE.match(value):
        raise ValueError(f"invalid {label}: {value!r}")


def _is_frozen_dataclass_type(cls: type[object]) -> bool:
    if not dataclasses.is_dataclass(cls):
        return False
    params = getattr(cls, "__dataclass_params__", None)
    return bool(getattr(params, "frozen", False))


def _gha_literal(value: object) -> str:
    if isinstance(value, Enum):
        return _gha_literal(value.value)
    if isinstance(value, bool):
        return "true" if value else "false"
    if isinstance(value, int):
        return str(value)
    if isinstance(value, str):
        return f"'{value.replace(chr(39), chr(39) * 2)}'"
    raise TypeError(f"unsupported GHA literal of type {type(value).__name__!r}")


def _merge_unique(groups: tuple[tuple[str, ...], ...]) -> tuple[str, ...]:
    seen: set[str] = set()
    ordered: list[str] = []
    for group in groups:
        for item in group:
            if item not in seen:
                seen.add(item)
                ordered.append(item)
    return tuple(ordered)


@dataclass(frozen=True)
class Expr(Generic[T]):
    """Statically typed GitHub Actions expression AST node (`ci_lint.workflow_dsl` parity)."""

    raw: str
    needs_jobs: tuple[str, ...] = ()

    def as_gha(self) -> str:
        return f"${{{{ {self.raw} }}}}"

    def eq(self, value: T) -> Expr[bool]:
        return Expr(f"{self.raw} == {_gha_literal(value)}", self.needs_jobs)

    def ne(self, value: T) -> Expr[bool]:
        return Expr(f"{self.raw} != {_gha_literal(value)}", self.needs_jobs)


@dataclass(frozen=True)
class PlanField(Expr[T]):
    """Typed reference to a field of a Stage-1 frozen dataclass JSON `plan` output."""

    job_id: str = ""
    output_key: str = "plan"
    field_path: tuple[str, ...] = ()


@dataclass(frozen=True)
class PlanBinding:
    """Static `# ci-plan: <script.py>::<DataclassName>` binding above a planner job."""

    script_path: str
    dataclass_name: str
    output_key: str = "plan"

    def comment(self) -> str:
        return f"# ci-plan: {self.script_path}::{self.dataclass_name}"


def _resolve_field_type(schema: type[object], field_name: str) -> type[object] | None:
    try:
        hints = typing.get_type_hints(schema)
    except Exception:
        return None
    hint = hints.get(field_name)
    return hint if isinstance(hint, type) else None


class _FieldRecorder:
    """Runtime attribute path recorder backing `PlanRef.field(lambda p: p.flag)`."""

    def __init__(self, schema: type[object], path: tuple[str, ...] = ()) -> None:
        self._schema = schema
        self._path = path

    @property
    def path(self) -> tuple[str, ...]:
        return self._path

    def __getattr__(self, name: str) -> _FieldRecorder:
        if not dataclasses.is_dataclass(self._schema):
            raise AttributeError(
                f"{self._schema.__name__} is not a dataclass (accessing {name!r})"
            )
        known = {field.name for field in dataclasses.fields(self._schema)}
        if name not in known:
            raise AttributeError(f"{self._schema.__name__} has no field {name!r}")
        nested = _resolve_field_type(self._schema, name)
        next_schema = (
            nested
            if (nested is not None and _is_frozen_dataclass_type(nested))
            else object
        )
        return _FieldRecorder(next_schema, (*self._path, name))


@dataclass(frozen=True)
class PlanRef(Generic[TSchema]):
    """Statically typed handle to a Stage-1 planner job's JSON `plan` output."""

    job_id: str
    schema: type[TSchema]
    output_key: str = "plan"
    script_path: str | None = None

    def __post_init__(self) -> None:
        if not _is_frozen_dataclass_type(self.schema):
            raise TypeError(f"{self.schema!r} must be a @dataclass(frozen=True) class")
        _validate_identifier(self.job_id, label="job_id")
        _validate_identifier(self.output_key, label="output_key")

    def field(self, getter: Callable[[TSchema], TVal]) -> PlanField[TVal]:
        """Extract a statically typed `PlanField[TVal]` via attribute access on `TSchema`."""
        recorder = _FieldRecorder(self.schema)
        result = getter(cast(TSchema, recorder))
        if not isinstance(result, _FieldRecorder) or not result.path:
            raise TypeError(
                "PlanRef.field getter must return a field attribute of the schema parameter"
            )
        field_expr = ".".join(result.path)
        raw = f"fromJSON(needs.{self.job_id}.outputs.{self.output_key}).{field_expr}"
        return PlanField(
            raw=raw,
            needs_jobs=(self.job_id,),
            job_id=self.job_id,
            output_key=self.output_key,
            field_path=result.path,
        )

    def binding(self, script_path: str | None = None) -> PlanBinding:
        resolved = script_path or self.script_path
        if not resolved:
            raise ValueError(
                "PlanRef.binding requires script_path on PlanRef or as an argument"
            )
        return PlanBinding(
            script_path=resolved,
            dataclass_name=self.schema.__name__,
            output_key=self.output_key,
        )


def plan_ref(
    job_id: str,
    schema: type[TSchema],
    *,
    output_key: str = "plan",
    script_path: str | None = None,
) -> PlanRef[TSchema]:
    """Create a statically typed `PlanRef[TSchema]` for a Stage-1 planner job."""
    return PlanRef(
        job_id=job_id, schema=schema, output_key=output_key, script_path=script_path
    )


@dataclass(frozen=True)
class GateExpr:
    """Rendered Stage-2 job `if:` gate plus its automatically inferred `needs:`."""

    expression: str
    needs: tuple[str, ...]
    is_bridged: bool = False


def when_plan(expr: Expr[bool]) -> GateExpr:
    """Unbridged Stage-2 consumer gate: `${{ fromJSON(needs.<job>.outputs.plan).<field> }}`."""
    return GateExpr(expression=expr.as_gha(), needs=expr.needs_jobs, is_bridged=False)


def when_gated(expr: Expr[bool], *, gate_job: str | None = None) -> GateExpr:
    """Bridged (`GEN-043e`-safe) Stage-2 consumer gate."""
    if gate_job is not None:
        _validate_identifier(gate_job, label="gate_job")
        gate = gate_job
    elif len(expr.needs_jobs) == 1:
        gate = expr.needs_jobs[0]
    else:
        raise ValueError(
            "when_gated requires an expression referencing one job, or explicit gate_job="
        )
    needs = _merge_unique(((gate,), expr.needs_jobs))
    rendered = f"${{{{ always() && !cancelled() && needs.{gate}.result == 'success' && {expr.raw} }}}}"
    return GateExpr(expression=rendered, needs=needs, is_bridged=True)


def forge_quick_runs_on(*, fallback: str = "ubuntu-24.04") -> str:
    """Canonical `RUN-004`/`RUN-006`-compliant `forge-quick` `runs-on:` expression."""
    return (
        "${{ vars.FORGE_QUICK_LABELS != '' && "
        "(github.event_name != 'pull_request' || github.event.pull_request.head.repo.full_name == github.repository) "
        f"&& fromJSON(vars.FORGE_QUICK_LABELS) || '{fallback}' }}}}"
    )


def routed_quick_runs_on(
    router_job: str,
    *,
    output_key: str = "quick-runs-on",
    fallback: str = "ubuntu-24.04",
) -> str:
    """Canonical `RUN-004`/`RUN-006`-compliant indirect `quick-runs-on` expression."""
    _validate_identifier(router_job, label="router_job")
    _validate_identifier(output_key, label="output_key")
    return f"${{{{ fromJSON(needs.{router_job}.outputs.{output_key} || '\"{fallback}\"') }}}}"


# --- Typed `cache-budget.yml` orchestration contract --------------------------


CACHE_BUDGET_PLAN: PlanRef[CacheBudgetPlan] = plan_ref(
    "plan",
    CacheBudgetPlan,
    script_path=PLAN_SCRIPT_REL,
)


@dataclass(frozen=True)
class OutputMapping:
    key: str
    value: str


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
    closed_pr_cleanup_if: str
    closed_pr_cleanup_runs_on: str
    consumed_plan_fields: frozenset[str]


def build_contract() -> CacheBudgetWorkflowContract:
    """Construct the `# pyright: strict` typed contract for `cache-budget.yml`."""
    run_ci_pre = CACHE_BUDGET_PLAN.field(lambda p: p.run_ci_pre)
    run_janitor = CACHE_BUDGET_PLAN.field(lambda p: p.run_janitor)
    run_budget = CACHE_BUDGET_PLAN.field(lambda p: p.run_budget)
    run_queue_sweep = CACHE_BUDGET_PLAN.field(lambda p: p.run_queue_sweep)
    consumed = frozenset(
        field.field_path[0]
        for field in (run_ci_pre, run_janitor, run_budget, run_queue_sweep)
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
        closed_pr_cleanup_if=CLOSED_PR_IF,
        closed_pr_cleanup_runs_on=forge_quick_runs_on(),
        consumed_plan_fields=consumed,
    )


# --- Stdlib YAML block extractor & `--check` drift verifier -------------------


@dataclass(frozen=True)
class _KeyVal:
    key: str
    value: str


@dataclass(frozen=True)
class _JobHeader:
    start_idx: int
    job_id: str
    comments: tuple[str, ...]


@dataclass(frozen=True)
class _ParsedJob:
    job_id: str
    header_comments: tuple[str, ...]
    scalars: tuple[_KeyVal, ...]
    outputs: tuple[_KeyVal, ...]
    with_inputs: tuple[_KeyVal, ...]

    def scalar(self, key: str) -> str | None:
        for entry in self.scalars:
            if entry.key == key:
                return entry.value
        return None

    def with_input(self, key: str) -> str | None:
        for entry in self.with_inputs:
            if entry.key == key:
                return entry.value
        return None

    def output_entries(self) -> tuple[OutputMapping, ...]:
        return tuple(OutputMapping(entry.key, entry.value) for entry in self.outputs)


@dataclass(frozen=True)
class DriftReport:
    """Result of verifying `.github/workflows/cache-budget.yml` against `build_contract()`."""

    in_sync: bool
    path: str
    issues: tuple[str, ...]


def _parse_needs_scalar(raw: str) -> tuple[str, ...]:
    cleaned = raw.strip()
    if not cleaned:
        return ()
    if cleaned.startswith("[") and cleaned.endswith("]"):
        parts = [p.strip().strip("'\"") for p in cleaned[1:-1].split(",")]
        return tuple(p for p in parts if p)
    return (cleaned.strip("'\""),)


class _YamlBlockKey(Enum):
    OUTPUTS = "outputs"
    WITH = "with"


# stringly: edge
def _parse_block_key(raw: str) -> _YamlBlockKey | None:
    for member in _YamlBlockKey:
        if raw == member.value:
            return member
    return None


# stringly: edge
def _is_on_root(line: str) -> bool:
    return line.rstrip() == "on:"


# stringly: edge
def _is_jobs_root(line: str) -> bool:
    return line.rstrip() == "jobs:"


# stringly: edge
def _split_kv(line: str) -> _KeyVal | None:
    if ":" not in line:
        return None
    key, value = line.split(":", 1)
    return _KeyVal(key.strip(), value.strip())


def _parse_job_body(
    job_id: str, comments: tuple[str, ...], body_lines: list[str]
) -> _ParsedJob:
    scalars: list[_KeyVal] = []
    outputs: list[_KeyVal] = []
    with_inputs: list[_KeyVal] = []
    active_list: list[_KeyVal] | None = None
    for raw in body_lines:
        stripped = raw.strip()
        if not stripped or stripped.startswith("#"):
            continue
        indent = len(raw) - len(raw.lstrip())
        if indent == 4:
            active_list = None
            kv = _split_kv(stripped)
            if kv is None:
                continue
            block_key = _parse_block_key(kv.key)
            if block_key is _YamlBlockKey.OUTPUTS:
                active_list = outputs
            elif block_key is _YamlBlockKey.WITH:
                active_list = with_inputs
            elif kv.value:
                scalars.append(kv)
        elif indent == 6 and active_list is not None:
            kv = _split_kv(stripped)
            if kv is not None:
                active_list.append(kv)
    return _ParsedJob(
        job_id=job_id,
        header_comments=comments,
        scalars=tuple(scalars),
        outputs=tuple(outputs),
        with_inputs=tuple(with_inputs),
    )


def _extract_triggers(text: str) -> tuple[EventKind, ...]:
    lines = text.splitlines()
    on_start: int | None = None
    for idx, line in enumerate(lines):
        if _is_on_root(line):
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
            kv = _split_kv(stripped)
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


def _extract_jobs(text: str) -> dict[str, _ParsedJob]:
    lines = text.splitlines()
    jobs_start: int | None = None
    for idx, line in enumerate(lines):
        if _is_jobs_root(line):
            jobs_start = idx + 1
            break
    if jobs_start is None:
        return {}

    headers: list[_JobHeader] = []
    pending_comments: list[str] = []
    for idx in range(jobs_start, len(lines)):
        raw = lines[idx]
        stripped = raw.strip()
        if not stripped:
            pending_comments.clear()
            continue
        indent = len(raw) - len(raw.lstrip())
        if indent == 0:
            break
        if indent == 2 and stripped.startswith("#"):
            pending_comments.append(stripped)
            continue
        if indent == 2 and stripped.endswith(":"):
            headers.append(
                _JobHeader(idx, stripped[:-1].strip(), tuple(pending_comments))
            )
            pending_comments.clear()

    parsed: dict[str, _ParsedJob] = {}
    for pos, header in enumerate(headers):
        end_idx = headers[pos + 1].start_idx if pos + 1 < len(headers) else len(lines)
        parsed[header.job_id] = _parse_job_body(
            header.job_id, header.comments, lines[header.start_idx + 1 : end_idx]
        )
    return parsed


def _check_equal(
    issues: list[str], label: str, actual: object, expected: object
) -> None:
    if actual != expected:
        issues.append(f"{label}: expected {expected!r}, got {actual!r}")


def _check_plan_job(
    issues: list[str],
    jobs: dict[str, _ParsedJob],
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
    _check_equal(
        issues,
        "jobs.plan.runs-on",
        plan_job.scalar("runs-on"),
        contract.plan_runs_on,
    )
    _check_equal(
        issues, "jobs.plan.outputs", plan_job.output_entries(), contract.plan_outputs
    )


def _check_consumer_jobs(
    issues: list[str],
    jobs: dict[str, _ParsedJob],
    contract: CacheBudgetWorkflowContract,
) -> None:
    ci_pre = jobs.get("ci-pre")
    if ci_pre is None:
        issues.append("jobs.ci-pre: missing job")
    else:
        _check_equal(
            issues,
            "jobs.ci-pre.needs",
            _parse_needs_scalar(ci_pre.scalar("needs") or ""),
            contract.ci_pre_gate.needs,
        )
        _check_equal(
            issues,
            "jobs.ci-pre.if",
            ci_pre.scalar("if"),
            contract.ci_pre_gate.expression,
        )
        _check_equal(
            issues, "jobs.ci-pre.uses", ci_pre.scalar("uses"), contract.ci_pre_uses
        )
        _check_equal(
            issues,
            "jobs.ci-pre.with.run-janitor",
            ci_pre.with_input("run-janitor"),
            contract.ci_pre_run_janitor.as_gha(),
        )
        _check_equal(
            issues,
            "jobs.ci-pre.with.run-budget",
            ci_pre.with_input("run-budget"),
            contract.ci_pre_run_budget.as_gha(),
        )

    sweep = jobs.get("queue-cache-sweep")
    if sweep is None:
        issues.append("jobs.queue-cache-sweep: missing job")
    else:
        _check_equal(
            issues,
            "jobs.queue-cache-sweep.needs",
            _parse_needs_scalar(sweep.scalar("needs") or ""),
            contract.queue_sweep_gate.needs,
        )
        _check_equal(
            issues,
            "jobs.queue-cache-sweep.if",
            sweep.scalar("if"),
            contract.queue_sweep_gate.expression,
        )
        _check_equal(
            issues,
            "jobs.queue-cache-sweep.runs-on",
            sweep.scalar("runs-on"),
            contract.queue_sweep_runs_on,
        )

    cleanup = jobs.get("closed-pr-cleanup")
    if cleanup is None:
        issues.append("jobs.closed-pr-cleanup: missing job")
    else:
        _check_equal(
            issues,
            "jobs.closed-pr-cleanup.needs",
            _parse_needs_scalar(cleanup.scalar("needs") or ""),
            (),
        )
        _check_equal(
            issues,
            "jobs.closed-pr-cleanup.if",
            cleanup.scalar("if"),
            contract.closed_pr_cleanup_if,
        )
        _check_equal(
            issues,
            "jobs.closed-pr-cleanup.runs-on",
            cleanup.scalar("runs-on"),
            contract.closed_pr_cleanup_runs_on,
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
    jobs = _extract_jobs(text)
    _check_plan_job(issues, jobs, contract)
    _check_consumer_jobs(issues, jobs, contract)

    declared_non_diag = frozenset(
        field.name
        for field in dataclasses.fields(CacheBudgetPlan)
        if field.name not in DIAGNOSTIC_PLAN_FIELDS
    )
    orphaned = sorted(declared_non_diag - contract.consumed_plan_fields)
    if orphaned:
        issues.append(f"CacheBudgetPlan has unconsumed fields: {orphaned!r}")

    for match in _FLAT_PLAN_BOOL_RE.finditer(text):
        issues.append(
            f"legacy flat string-boolean gate still present: {match.group(0)!r}"
        )

    return DriftReport(
        in_sync=not issues, path=str(workflow_path), issues=tuple(issues)
    )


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
    args = parser.parse_args(argv)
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
