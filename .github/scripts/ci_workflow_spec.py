#!/usr/bin/env python3
"""Typed Workflow Gate Spec & `--check` drift verifier for `ci.yml` (soldr#5607).

Defines the Stage-2 workflow orchestration contract for `.github/workflows/ci.yml`
using `# pyright: strict` `PlanRef[CiPlan]` / `PlanRef[WindowsE2ePlan]` / `Expr[T]`
primitives that match `ci_lint.workflow_dsl` byte-for-byte while staying stdlib-only
so `basedpyright --strict` and `--check` execute offline with zero third-party packages.

Usage:
    uv run --no-project --python 3.13 python .github/scripts/ci_workflow_spec.py --check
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

from ci_plan import CiPlan  # noqa: E402
from windows_e2e_policy import WindowsE2ePlan  # noqa: E402

REPO_ROOT = _SCRIPT_DIR.parents[1]
DEFAULT_WORKFLOW = REPO_ROOT / ".github" / "workflows" / "ci.yml"
CI_PLAN_SCRIPT_REL = ".github/scripts/ci_plan.py"
WIN_E2E_SCRIPT_REL = ".github/scripts/windows_e2e_policy.py"

T = TypeVar("T")
TSchema = TypeVar("TSchema")
TVal = TypeVar("TVal")

_IDENT_RE = re.compile(r"^[A-Za-z_][A-Za-z0-9_-]*$")
_FLAT_PLAN_BOOL_RE = re.compile(
    r"\bneeds\.[A-Za-z0-9_-]+\.outputs\.[A-Za-z0-9_-]+\s*(?:==\s*'true'|!=\s*'false')",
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


def not_expr(expr: Expr[bool]) -> Expr[bool]:
    """Logical negation of a typed boolean expression."""
    inner = (
        f"({expr.raw})"
        if (" " in expr.raw and not expr.raw.startswith("!"))
        else expr.raw
    )
    return Expr(f"!{inner}", expr.needs_jobs)


def and_expr(*exprs: Expr[bool]) -> Expr[bool]:
    """Logical conjunction of one or more typed boolean expressions."""
    if not exprs:
        raise ValueError("and_expr requires at least one Expr[bool]")
    joined = " && ".join(e.raw for e in exprs)
    return Expr(joined, _merge_unique(tuple(e.needs_jobs for e in exprs)))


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


# --- Typed `ci.yml` orchestration contract ------------------------------------


CI_PLAN: PlanRef[CiPlan] = plan_ref(
    "ci-mode",
    CiPlan,
    script_path=CI_PLAN_SCRIPT_REL,
)

WIN_E2E_PLAN: PlanRef[WindowsE2ePlan] = plan_ref(
    "windows-e2e-policy",
    WindowsE2ePlan,
    script_path=WIN_E2E_SCRIPT_REL,
)

MODE_IS_FULL: Expr[bool] = Expr("needs.ci-mode.outputs.mode == 'full'", ("ci-mode",))
GATE_SKIP_LINT: Expr[bool] = Expr(
    "fromJSON(needs.ci-mode.outputs.skip_lint)", ("ci-mode",)
)


@dataclass(frozen=True)
class JobGateExpectation:
    job_id: str
    gate: GateExpr


@dataclass(frozen=True)
class PlannerBindingExpectation:
    job_id: str
    binding: PlanBinding
    plan_output_expr: str


@dataclass(frozen=True)
class WithInputExpectation:
    job_id: str
    input_key: str
    expression: str


@dataclass(frozen=True)
class CiWorkflowContract:
    """Typed orchestration contract for `.github/workflows/ci.yml`."""

    planners: tuple[PlannerBindingExpectation, ...]
    job_gates: tuple[JobGateExpectation, ...]
    with_inputs: tuple[WithInputExpectation, ...]
    lint_full_steps_expr: str
    lint_full_steps_always_expr: str
    python_tests_skip_expr: str
    python_tests_run_expr: str


def build_contract() -> CiWorkflowContract:
    """Construct the `# pyright: strict` typed contract for `ci.yml`."""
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
    run_test_tier = CI_PLAN.field(lambda p: p.run_test_tier)
    run_macos_replay = CI_PLAN.field(lambda p: p.run_macos_recovery_replay)
    run_platform_e2e = WIN_E2E_PLAN.field(lambda p: p.run_platform_e2e)
    run_windows_e2e = WIN_E2E_PLAN.field(lambda p: p.run_windows_e2e)

    platform_gate = when_plan(and_expr(MODE_IS_FULL, run_platform_e2e))
    windows_gate = when_plan(and_expr(MODE_IS_FULL, run_windows_e2e))
    test_tier_gate = when_plan(run_test_tier)

    return CiWorkflowContract(
        planners=(
            PlannerBindingExpectation(
                "ci-mode", CI_PLAN.binding(), "${{ steps.plan.outputs.plan }}"
            ),
            PlannerBindingExpectation(
                "windows-e2e-policy",
                WIN_E2E_PLAN.binding(),
                "${{ steps.policy.outputs.plan }}",
            ),
        ),
        job_gates=(
            JobGateExpectation("lint-docs", when_plan(run_lint_docs)),
            JobGateExpectation("lint-pool", when_plan(run_lint)),
            JobGateExpectation(
                "lint", when_plan(and_expr(run_lint, not_expr(GATE_SKIP_LINT)))
            ),
            JobGateExpectation("signed-lint", when_plan(run_signed_lint)),
            JobGateExpectation("pr-attest", when_plan(run_pr_attest)),
            JobGateExpectation("build-linux-x64", when_plan(run_build_serial)),
            JobGateExpectation("build-linux-x64-mq", when_plan(run_build_mq)),
            JobGateExpectation("e2e-linux-x64", test_tier_gate),
            JobGateExpectation("e2e-cross-bootstrap-soldr", test_tier_gate),
            JobGateExpectation("e2e-linux-arm64-build", platform_gate),
            JobGateExpectation("e2e-linux-arm64", platform_gate),
            JobGateExpectation("e2e-linux-x64-musl-build", platform_gate),
            JobGateExpectation("e2e-linux-x64-musl", platform_gate),
            JobGateExpectation("e2e-linux-arm64-musl-build", platform_gate),
            JobGateExpectation("e2e-linux-arm64-musl", platform_gate),
            JobGateExpectation("e2e-macos-x64-build", platform_gate),
            JobGateExpectation("e2e-macos-arm64-build", test_tier_gate),
            JobGateExpectation("e2e-windows-x64-build", windows_gate),
            JobGateExpectation("e2e-windows-x64-gnu-build", windows_gate),
            JobGateExpectation("e2e-windows-arm64-build", windows_gate),
            JobGateExpectation("reld-dogfood-proof-linux", test_tier_gate),
            JobGateExpectation("macos-recovery-replay", when_plan(run_macos_replay)),
        ),
        with_inputs=(
            WithInputExpectation(
                "build-linux-x64", "skip_attested_lint", skip_attested_lint.as_gha()
            ),
            WithInputExpectation(
                "build-linux-x64", "headless", headless_ci_test.as_gha()
            ),
            WithInputExpectation(
                "build-linux-x64-mq", "skip_attested_lint", skip_attested_lint.as_gha()
            ),
            WithInputExpectation(
                "build-linux-x64-mq", "headless", headless_ci_test.as_gha()
            ),
            WithInputExpectation("e2e-macos-arm64", "run_reld_live_fetch", "true"),
        ),
        lint_full_steps_expr=run_lint_full_steps.as_gha(),
        lint_full_steps_always_expr=f"${{{{ always() && {run_lint_full_steps.raw} }}}}",
        python_tests_skip_expr=skip_python_tests.as_gha(),
        python_tests_run_expr=not_expr(skip_python_tests).as_gha(),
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
    needs: tuple[str, ...]
    outputs: tuple[_KeyVal, ...]
    with_inputs: tuple[_KeyVal, ...]
    raw_body: str

    def scalar(self, key: str) -> str | None:
        for entry in self.scalars:
            if entry.key == key:
                return entry.value
        return None

    def output(self, key: str) -> str | None:
        for entry in self.outputs:
            if entry.key == key:
                return entry.value
        return None

    def with_input(self, key: str) -> str | None:
        for entry in self.with_inputs:
            if entry.key == key:
                return entry.value
        return None


@dataclass(frozen=True)
class DriftReport:
    """Result of verifying `.github/workflows/ci.yml` against `build_contract()`."""

    in_sync: bool
    path: str
    issues: tuple[str, ...]


class _YamlBlockKey(Enum):
    OUTPUTS = "outputs"
    WITH = "with"
    NEEDS = "needs"


# stringly: edge
def _parse_block_key(raw: str) -> _YamlBlockKey | None:
    for member in _YamlBlockKey:
        if raw == member.value:
            return member
    return None


# stringly: edge
def _is_jobs_root(line: str) -> bool:
    return line.rstrip() == "jobs:"


# stringly: edge
def _split_kv(line: str) -> _KeyVal | None:
    if ":" not in line:
        return None
    key, value = line.split(":", 1)
    return _KeyVal(key.strip(), value.strip())


def _parse_needs_scalar(raw: str) -> tuple[str, ...]:
    cleaned = raw.strip()
    if not cleaned:
        return ()
    if cleaned.startswith("[") and cleaned.endswith("]"):
        parts = [p.strip().strip("'\"") for p in cleaned[1:-1].split(",")]
        return tuple(p for p in parts if p)
    return (cleaned.strip("'\""),)


def _consume_nested_line(
    active_block: _YamlBlockKey,
    stripped: str,
    needs: list[str],
    outputs: list[_KeyVal],
    with_inputs: list[_KeyVal],
) -> None:
    if active_block is _YamlBlockKey.NEEDS:
        if stripped.startswith("- "):
            needs.append(stripped[2:].strip().strip("'\""))
        return
    kv = _split_kv(stripped)
    if kv is None:
        return
    if active_block is _YamlBlockKey.OUTPUTS:
        outputs.append(kv)
    elif active_block is _YamlBlockKey.WITH:
        with_inputs.append(kv)


def _consume_top_job_line(
    stripped: str,
    scalars: list[_KeyVal],
    needs: list[str],
) -> _YamlBlockKey | None:
    kv = _split_kv(stripped)
    if kv is None:
        return None
    block_key = _parse_block_key(kv.key)
    if block_key is _YamlBlockKey.NEEDS:
        if kv.value:
            needs.extend(_parse_needs_scalar(kv.value))
            return None
        return _YamlBlockKey.NEEDS
    if block_key in (_YamlBlockKey.OUTPUTS, _YamlBlockKey.WITH):
        return block_key
    if kv.value:
        scalars.append(kv)
    return None


def _parse_job_body(
    job_id: str, comments: tuple[str, ...], body_lines: list[str]
) -> _ParsedJob:
    scalars: list[_KeyVal] = []
    needs: list[str] = []
    outputs: list[_KeyVal] = []
    with_inputs: list[_KeyVal] = []
    active_block: _YamlBlockKey | None = None

    for raw in body_lines:
        stripped = raw.strip()
        if not stripped or stripped.startswith("#"):
            continue
        indent = len(raw) - len(raw.lstrip())
        if indent == 4:
            active_block = _consume_top_job_line(stripped, scalars, needs)
        elif indent == 6 and active_block is not None:
            _consume_nested_line(active_block, stripped, needs, outputs, with_inputs)

    return _ParsedJob(
        job_id=job_id,
        header_comments=comments,
        scalars=tuple(scalars),
        needs=tuple(needs),
        outputs=tuple(outputs),
        with_inputs=tuple(with_inputs),
        raw_body="\n".join(body_lines),
    )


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


def _check_planners(
    issues: list[str],
    jobs: dict[str, _ParsedJob],
    planners: tuple[PlannerBindingExpectation, ...],
) -> None:
    for planner in planners:
        job = jobs.get(planner.job_id)
        if job is None:
            issues.append(f"jobs.{planner.job_id}: missing planner job")
            continue
        comment = planner.binding.comment()
        if comment not in job.header_comments:
            issues.append(
                f"jobs.{planner.job_id} header comment: missing {comment!r} "
                f"(found {job.header_comments!r})"
            )
        _check_equal(
            issues,
            f"jobs.{planner.job_id}.outputs.plan",
            job.output("plan"),
            planner.plan_output_expr,
        )


def _check_gates_and_inputs(
    issues: list[str],
    jobs: dict[str, _ParsedJob],
    contract: CiWorkflowContract,
) -> None:
    for expected_gate in contract.job_gates:
        job = jobs.get(expected_gate.job_id)
        if job is None:
            issues.append(f"jobs.{expected_gate.job_id}: missing consumer job")
            continue
        missing_needs = [n for n in expected_gate.gate.needs if n not in job.needs]
        if missing_needs:
            issues.append(
                f"jobs.{expected_gate.job_id}.needs: missing {missing_needs!r} "
                f"(has {job.needs!r})"
            )
        _check_equal(
            issues,
            f"jobs.{expected_gate.job_id}.if",
            job.scalar("if"),
            expected_gate.gate.expression,
        )
    for expected_with in contract.with_inputs:
        job = jobs.get(expected_with.job_id)
        if job is not None:
            _check_equal(
                issues,
                f"jobs.{expected_with.job_id}.with.{expected_with.input_key}",
                job.with_input(expected_with.input_key),
                expected_with.expression,
            )


def _check_step_expressions(
    issues: list[str],
    jobs: dict[str, _ParsedJob],
    contract: CiWorkflowContract,
) -> None:
    lint_job = jobs.get("lint")
    if lint_job is not None:
        if contract.lint_full_steps_expr not in lint_job.raw_body:
            issues.append(f"jobs.lint steps: missing {contract.lint_full_steps_expr!r}")
        if contract.lint_full_steps_always_expr not in lint_job.raw_body:
            issues.append(
                f"jobs.lint cleanup steps: missing {contract.lint_full_steps_always_expr!r}"
            )
    py_job = jobs.get("python-tests")
    if py_job is not None:
        if contract.python_tests_skip_expr not in py_job.raw_body:
            issues.append(
                f"jobs.python-tests steps: missing {contract.python_tests_skip_expr!r}"
            )
        if contract.python_tests_run_expr not in py_job.raw_body:
            issues.append(
                f"jobs.python-tests steps: missing {contract.python_tests_run_expr!r}"
            )


def check_workflow_drift(workflow_path: Path = DEFAULT_WORKFLOW) -> DriftReport:
    """Verify `workflow_path` matches the typed `CiPlan`/`WindowsE2ePlan` DSL contract."""
    contract = build_contract()
    if not workflow_path.is_file():
        return DriftReport(
            False, str(workflow_path), (f"workflow not found: {workflow_path}",)
        )

    text = workflow_path.read_text(encoding="utf-8")
    jobs = _extract_jobs(text)
    issues: list[str] = []
    _check_planners(issues, jobs, contract.planners)
    _check_gates_and_inputs(issues, jobs, contract)
    _check_step_expressions(issues, jobs, contract)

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
