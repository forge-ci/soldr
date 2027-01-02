#!/usr/bin/env python3
"""Shared stdlib-only typed workflow spec DSL & static verifier (soldr#5607, #5753).

Consolidates the `# pyright: strict` `PlanRef[T]` / `Expr[T]` / `PlanBinding` /
`GateExpr` primitives shared by `ci_workflow_spec.py`,
`auto_release_workflow_spec.py`, and `cache_budget_workflow_spec.py`, plus:

- Stdlib YAML job/step/workflow_call extractor (zero third-party dependencies,
  compatible with `python -I` isolated mode).
- Job-ID enum parity verifier (`check_job_id_enum_parity`).
- Artifact upload/download pair verifier (`upload-artifact` <-> `download-artifact`)
  and reusable workflow (`uses: ./.github/workflows/...`) input contract verifier
  across `.github/workflows/*.yml`.

Usage:
    uv run --no-project --python 3.13 python .github/scripts/_workflow_spec_dsl.py --check-all
"""

# pyright: strict, reportUnnecessaryComparison=error, reportUnnecessaryContains=error, reportMatchNotExhaustive=error

from __future__ import annotations

import argparse
import dataclasses
import re
import typing
from collections.abc import Callable, Mapping
from dataclasses import dataclass
from enum import Enum
from pathlib import Path
from typing import Generic, NamedTuple, Protocol, TypeVar, cast

REPO_ROOT = Path(__file__).resolve().parents[2]
DEFAULT_WORKFLOWS_DIR = REPO_ROOT / ".github" / "workflows"

T = TypeVar("T")
TSchema = TypeVar("TSchema")
TVal = TypeVar("TVal")

_IDENT_RE = re.compile(r"^[A-Za-z_][A-Za-z0-9_-]*$")
FLAT_PLAN_BOOL_RE = re.compile(
    r"\bneeds\.[A-Za-z0-9_-]+\.outputs\.[A-Za-z0-9_-]+\s*(?:==\s*'true'|!=\s*'false')",
    re.IGNORECASE,
)
_GHA_EXPR_RE = re.compile(r"\$\{\{\s*(.*?)\s*\}\}")
_INPUT_REF_RE = re.compile(r"\$\{\{\s*inputs\.([A-Za-z_][A-Za-z0-9_-]*)\s*\}\}")
_INPUT_NONEMPTY_GUARD_RE = re.compile(r"\binputs\.([A-Za-z_][A-Za-z0-9_-]*)\s*!=\s*''")
_INPUT_BOOL_GUARD_RE = re.compile(
    r"(?:^|&&|\s)inputs\.([A-Za-z_][A-Za-z0-9_-]*)(?:\s*&&|\s*$)"
)
_LOCAL_REUSABLE_PREFIX = "./.github/workflows/"
_UPLOAD_ARTIFACT_PREFIX = "actions/upload-artifact@"
_DOWNLOAD_ARTIFACT_PREFIX = "actions/download-artifact@"
_TARGET_EXEC_STRINGLY_RE = re.compile(
    r"\binputs\.target_execution\s*(?:==|!=)\s*'[^']+'"
)
_FROMJSON_CALL_RE = re.compile(r"\bfromJSON\(([^()]*)\)")
_STEPS_OUT_RE = re.compile(
    r"\bsteps\.(?P<target>[A-Za-z0-9_-]+)\.outputs\.[A-Za-z0-9_-]+"
)
_NEEDS_OUT_RE = re.compile(
    r"\bneeds\.(?P<target>[A-Za-z0-9_-]+)\.outputs\.[A-Za-z0-9_-]+"
)
_ALWAYS_LIKE_RE = re.compile(r"\b(?:always|failure|cancelled)\s*\(\s*\)")
_EXPR_PROBE_TOKEN = "__GHA_EXPR__"


def _validate_identifier(value: str, *, label: str) -> None:
    if not _IDENT_RE.match(value):
        raise ValueError(f"invalid {label}: {value!r}")


class _FrozenFlag(Protocol):
    frozen: bool


class _HasDataclassParams(Protocol):
    # The stdlib sets this on every dataclass; the type checker does not model it.
    __dataclass_params__: _FrozenFlag


def _is_frozen_dataclass_type(cls: type[object]) -> bool:
    if not dataclasses.is_dataclass(cls):
        return False
    try:
        params = cast(_HasDataclassParams, cls).__dataclass_params__
    except AttributeError:
        return False
    return bool(params.frozen)


# stringly: edge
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


# --- Typed Workflow Expression & Plan DSL (`ci_lint.workflow_dsl` parity) -----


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
    """Statically typed handle to a Stage-1 planner/gate job's JSON `plan` output."""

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
    """Create a statically typed `PlanRef[TSchema]` for a Stage-1 planner/gate job."""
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
    """Bridged (`GEN-043e`/`GEN-043f`-safe) Stage-2 consumer gate."""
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


def when_always_plan(expr: Expr[bool], *, planner_job: str | None = None) -> GateExpr:
    """Terminal `always()` gate guarded by `needs.<planner>.result == 'success'`."""
    if planner_job is not None:
        _validate_identifier(planner_job, label="planner_job")
        planner = planner_job
    elif len(expr.needs_jobs) == 1:
        planner = expr.needs_jobs[0]
    else:
        raise ValueError(
            "when_always_plan requires an expression referencing one job, or explicit planner_job="
        )
    needs = _merge_unique(((planner,), expr.needs_jobs))
    rendered = (
        f"${{{{ always() && needs.{planner}.result == 'success' && {expr.raw} }}}}"
    )
    return GateExpr(expression=rendered, needs=needs, is_bridged=True)


def forge_quick_runs_on(*, fallback: str = "ubuntu-24.04") -> str:
    """Canonical `RUN-004`/`RUN-006`-compliant `forge-quick` `runs-on:` expression."""
    return (
        "${{ vars.FORGE_QUICK_LABELS != '' && "
        "((!github.base_ref && !github.event.pull_request) || github.event.pull_request.head.repo.full_name == github.repository) "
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


# --- Contract expectation dataclasses -----------------------------------------


@dataclass(frozen=True)
class OutputMapping:
    key: str
    value: str


@dataclass(frozen=True)
class PlannerBindingExpectation:
    job_id: str
    binding: PlanBinding
    plan_output_expr: str


@dataclass(frozen=True)
class JobGateExpectation:
    job_id: str
    gate: GateExpr


@dataclass(frozen=True)
class WithInputExpectation:
    job_id: str
    input_key: str
    expression: str


@dataclass(frozen=True)
class DriftReport:
    """Result of verifying a workflow file or directory against its typed contract."""

    in_sync: bool
    path: str
    issues: tuple[str, ...]


# --- Stdlib YAML workflow extractor -------------------------------------------


@dataclass(frozen=True)
class KeyVal:
    key: str
    value: str


@dataclass(frozen=True)
class JobHeader:
    start_idx: int
    job_id: str
    comments: tuple[str, ...]


@dataclass(frozen=True)
class StepRecord:
    """Lightweight parsed representation of one job step."""

    name: str
    uses: str
    cond: str
    with_inputs: tuple[KeyVal, ...]

    def with_input(self, key: str) -> str | None:
        for entry in self.with_inputs:
            if entry.key == key:
                return entry.value
        return None


@dataclass(frozen=True)
class ParsedJob:
    """Parsed top-level job block from a GitHub Actions workflow YAML file."""

    job_id: str
    header_comments: tuple[str, ...]
    scalars: tuple[KeyVal, ...]
    needs: tuple[str, ...]
    outputs: tuple[KeyVal, ...]
    with_inputs: tuple[KeyVal, ...]
    steps: tuple[StepRecord, ...]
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

    def output_entries(self) -> tuple[OutputMapping, ...]:
        return tuple(OutputMapping(entry.key, entry.value) for entry in self.outputs)


@dataclass(frozen=True)
class WorkflowCallInput:
    """Declared input under `on.workflow_call.inputs`."""

    name: str
    required: bool
    has_default: bool
    default_value: str


class _YamlBlockKey(Enum):
    OUTPUTS = "outputs"
    WITH = "with"
    NEEDS = "needs"
    STEPS = "steps"


class _StepFieldKey(Enum):
    NAME = "name"
    USES = "uses"
    IF = "if"
    WITH = "with"
    OTHER = "other"


class _CallInputFieldKey(Enum):
    REQUIRED = "required"
    DEFAULT = "default"
    OTHER = "other"


_BLOCK_SCALAR_MARKERS: frozenset[str] = frozenset({"|", ">", "|-", ">-", "|+", ">+"})


# stringly: edge
def _parse_block_key(raw: str) -> _YamlBlockKey | None:
    for member in _YamlBlockKey:
        if raw == member.value:
            return member
    return None


# stringly: edge
def _parse_step_field_key(raw: str) -> _StepFieldKey:
    for member in _StepFieldKey:
        if member is not _StepFieldKey.OTHER and raw == member.value:
            return member
    return _StepFieldKey.OTHER


# stringly: edge
def _parse_call_input_field_key(raw: str) -> _CallInputFieldKey:
    for member in _CallInputFieldKey:
        if member is not _CallInputFieldKey.OTHER and raw == member.value:
            return member
    return _CallInputFieldKey.OTHER


# stringly: edge
def is_on_root(line: str) -> bool:
    return line.rstrip() == "on:"


# stringly: edge
def is_jobs_root(line: str) -> bool:
    return line.rstrip() == "jobs:"


# stringly: edge
def _is_workflow_call_key(stripped: str) -> bool:
    return stripped == "workflow_call:"


# stringly: edge
def _is_inputs_key(stripped: str) -> bool:
    return stripped == "inputs:"


# stringly: edge
def _is_yaml_true(raw: str) -> bool:
    return unquote_yaml(raw).lower() == "true"


# stringly: edge
def _is_yaml_false(raw: str) -> bool:
    return unquote_yaml(raw).lower() == "false"


# stringly: edge
def _strip_inline_comment(value: str) -> str:
    in_single = False
    in_double = False
    for idx, ch in enumerate(value):
        if ch == "'" and not in_double:
            in_single = not in_single
        elif ch == '"' and not in_single:
            in_double = not in_double
        elif ch == "#" and not in_single and not in_double:
            if idx == 0 or value[idx - 1].isspace():
                return value[:idx].rstrip()
    return value.strip()


def unquote_yaml(raw: str) -> str:
    """Strip inline YAML comments and matching outer single/double quotes."""
    cleaned = _strip_inline_comment(raw).strip()
    if len(cleaned) >= 2 and cleaned[0] == cleaned[-1] and cleaned[0] in ("'", '"'):
        return cleaned[1:-1]
    return cleaned


# stringly: edge
def split_kv(line: str) -> KeyVal | None:
    if ":" not in line:
        return None
    key, value = line.split(":", 1)
    return KeyVal(key.strip(), value.strip())


def parse_needs_scalar(raw: str) -> tuple[str, ...]:
    cleaned = raw.strip()
    if not cleaned:
        return ()
    if cleaned.startswith("[") and cleaned.endswith("]"):
        parts = [p.strip().strip("'\"") for p in cleaned[1:-1].split(",")]
        return tuple(p for p in parts if p)
    return (cleaned.strip("'\""),)


def _is_block_scalar_value(value: str) -> bool:
    return _strip_inline_comment(value) in _BLOCK_SCALAR_MARKERS


@dataclass
class _MutableStep:
    name: str = ""
    uses: str = ""
    cond: str = ""
    with_inputs: list[KeyVal] = dataclasses.field(default_factory=list)
    in_with: bool = False
    with_indent: int = 0

    def freeze(self) -> StepRecord:
        return StepRecord(
            name=self.name,
            uses=self.uses,
            cond=self.cond,
            with_inputs=tuple(self.with_inputs),
        )


def _apply_step_kv(step: _MutableStep, kv: KeyVal, *, field_indent: int) -> bool:
    """Apply a step-level key/value; return True if it starts a YAML block scalar."""
    step.in_with = False
    field_key = _parse_step_field_key(kv.key)
    if field_key is _StepFieldKey.WITH:
        step.in_with = True
        step.with_indent = field_indent + 2
        return False
    if _is_block_scalar_value(kv.value):
        return True
    cleaned = _strip_inline_comment(kv.value)
    if field_key is _StepFieldKey.NAME:
        step.name = unquote_yaml(cleaned)
    elif field_key is _StepFieldKey.USES:
        step.uses = unquote_yaml(cleaned)
    elif field_key is _StepFieldKey.IF:
        step.cond = cleaned
    return False


def _consume_step_line(
    current: _MutableStep,
    stripped: str,
    indent: int,
    step_indent: int,
) -> int | None:
    if current.in_with and indent >= current.with_indent:
        kv = split_kv(stripped)
        if kv is None:
            return None
        if _is_block_scalar_value(kv.value):
            return indent
        current.with_inputs.append(KeyVal(kv.key, _strip_inline_comment(kv.value)))
        return None
    if indent == step_indent + 2:
        kv = split_kv(stripped)
        if kv is not None and _apply_step_kv(current, kv, field_indent=indent):
            return indent
    return None


def _parse_steps_block(step_lines: list[str]) -> tuple[StepRecord, ...]:
    records: list[StepRecord] = []
    current: _MutableStep | None = None
    step_indent: int | None = None
    skip_block_indent: int | None = None

    for raw in step_lines:
        stripped = raw.strip()
        if not stripped or stripped.startswith("#"):
            continue
        indent = len(raw) - len(raw.lstrip())
        if skip_block_indent is not None:
            if indent > skip_block_indent:
                continue
            skip_block_indent = None

        if stripped.startswith("- ") and (step_indent is None or indent == step_indent):
            if current is not None:
                records.append(current.freeze())
            step_indent = indent
            current = _MutableStep()
            kv = split_kv(stripped[2:].strip())
            if kv is not None and _apply_step_kv(current, kv, field_indent=indent + 2):
                skip_block_indent = indent + 2
        elif current is not None and step_indent is not None:
            skip_block_indent = _consume_step_line(
                current, stripped, indent, step_indent
            )

    if current is not None:
        records.append(current.freeze())
    return tuple(records)


def _consume_nested_line(
    active_block: _YamlBlockKey,
    stripped: str,
    needs: list[str],
    outputs: list[KeyVal],
    with_inputs: list[KeyVal],
) -> None:
    if active_block is _YamlBlockKey.NEEDS:
        if stripped.startswith("- "):
            needs.append(stripped[2:].strip().strip("'\""))
        return
    kv = split_kv(stripped)
    if kv is None:
        return
    if active_block is _YamlBlockKey.OUTPUTS:
        outputs.append(kv)
    elif active_block is _YamlBlockKey.WITH:
        with_inputs.append(kv)


def _consume_top_job_line(
    stripped: str,
    scalars: list[KeyVal],
    needs: list[str],
) -> _YamlBlockKey | None:
    kv = split_kv(stripped)
    if kv is None:
        return None
    block_key = _parse_block_key(kv.key)
    if block_key is _YamlBlockKey.NEEDS:
        if kv.value:
            needs.extend(parse_needs_scalar(kv.value))
            return None
        return _YamlBlockKey.NEEDS
    if block_key in (_YamlBlockKey.OUTPUTS, _YamlBlockKey.WITH, _YamlBlockKey.STEPS):
        return block_key
    if kv.value:
        scalars.append(kv)
    return None


def _is_scalar_block_header(stripped: str) -> bool:
    kv = split_kv(stripped)
    return kv is not None and _is_block_scalar_value(kv.value)


@dataclass(frozen=True)
class _IndentedLine:
    indent: int
    raw: str
    stripped: str


def _iter_non_scalar_lines(
    lines: list[str], *, start_idx: int = 0
) -> list[_IndentedLine]:
    """Return non-blank, non-comment lines with their leading indentation."""
    result: list[_IndentedLine] = []
    for idx in range(start_idx, len(lines)):
        raw = lines[idx]
        stripped = raw.strip()
        if not stripped or stripped.startswith("#"):
            continue
        result.append(_IndentedLine(len(raw) - len(raw.lstrip()), raw, stripped))
    return result


def _parse_job_body(
    job_id: str, comments: tuple[str, ...], body_lines: list[str]
) -> ParsedJob:
    scalars: list[KeyVal] = []
    needs: list[str] = []
    outputs: list[KeyVal] = []
    with_inputs: list[KeyVal] = []
    step_lines: list[str] = []
    active_block: _YamlBlockKey | None = None
    skip_block_indent: int | None = None

    for line in _iter_non_scalar_lines(body_lines):
        if skip_block_indent is not None:
            if line.indent > skip_block_indent:
                continue
            skip_block_indent = None
        if line.indent == 4:
            active_block = _consume_top_job_line(line.stripped, scalars, needs)
            if active_block is None and _is_scalar_block_header(line.stripped):
                skip_block_indent = line.indent
        elif active_block is _YamlBlockKey.STEPS and line.indent >= 6:
            step_lines.append(line.raw)
        elif line.indent == 6 and active_block is not None:
            if _is_scalar_block_header(line.stripped):
                skip_block_indent = line.indent
            else:
                _consume_nested_line(
                    active_block, line.stripped, needs, outputs, with_inputs
                )

    return ParsedJob(
        job_id=job_id,
        header_comments=comments,
        scalars=tuple(scalars),
        needs=tuple(needs),
        outputs=tuple(outputs),
        with_inputs=tuple(with_inputs),
        steps=_parse_steps_block(step_lines),
        raw_body="\n".join(body_lines),
    )


def extract_jobs(text: str) -> dict[str, ParsedJob]:
    """Extract all top-level job blocks from a GitHub Actions workflow YAML string."""
    lines = text.splitlines()
    jobs_start: int | None = None
    for idx, line in enumerate(lines):
        if is_jobs_root(line):
            jobs_start = idx + 1
            break
    if jobs_start is None:
        return {}

    headers: list[JobHeader] = []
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
                JobHeader(idx, stripped[:-1].strip(), tuple(pending_comments))
            )
            pending_comments.clear()

    parsed: dict[str, ParsedJob] = {}
    for pos, header in enumerate(headers):
        end_idx = headers[pos + 1].start_idx if pos + 1 < len(headers) else len(lines)
        parsed[header.job_id] = _parse_job_body(
            header.job_id, header.comments, lines[header.start_idx + 1 : end_idx]
        )
    return parsed


@dataclass(frozen=True)
class _InputsBlockRange:
    start_idx: int
    inputs_indent: int


@dataclass
class _MutableCallInput:
    name: str
    required: bool = False
    has_default: bool = False
    default_value: str = ""

    def freeze(self) -> WorkflowCallInput:
        return WorkflowCallInput(
            name=self.name,
            required=self.required,
            has_default=self.has_default,
            default_value=self.default_value,
        )


def _find_workflow_call_inputs_block(lines: list[str]) -> _InputsBlockRange | None:
    on_start = next(
        (idx + 1 for idx, line in enumerate(lines) if is_on_root(line)), None
    )
    if on_start is None:
        return None
    call_indent: int | None = None
    for idx in range(on_start, len(lines)):
        raw = lines[idx]
        stripped = raw.strip()
        if not stripped or stripped.startswith("#"):
            continue
        indent = len(raw) - len(raw.lstrip())
        if indent == 0:
            return None
        if call_indent is None:
            if _is_workflow_call_key(stripped):
                call_indent = indent
            continue
        if indent <= call_indent:
            return None
        if _is_inputs_key(stripped):
            return _InputsBlockRange(start_idx=idx + 1, inputs_indent=indent)
    return None


def _apply_call_input_field(item: _MutableCallInput, stripped: str) -> bool:
    kv = split_kv(stripped)
    if kv is None:
        return False
    if _is_block_scalar_value(kv.value):
        return True
    fkey = _parse_call_input_field_key(kv.key)
    if fkey is _CallInputFieldKey.REQUIRED:
        item.required = _is_yaml_true(kv.value)
    elif fkey is _CallInputFieldKey.DEFAULT:
        item.has_default = True
        item.default_value = unquote_yaml(kv.value)
    return False


def _extract_input_section_lines(
    lines: list[str], block: _InputsBlockRange
) -> list[_IndentedLine]:
    section: list[_IndentedLine] = []
    skip_block_indent: int | None = None
    for line in _iter_non_scalar_lines(lines, start_idx=block.start_idx):
        if skip_block_indent is not None:
            if line.indent > skip_block_indent:
                continue
            skip_block_indent = None
        if line.indent <= block.inputs_indent:
            break
        if _is_scalar_block_header(line.stripped):
            skip_block_indent = line.indent
            continue
        section.append(line)
    return section


def extract_workflow_call_inputs(text: str) -> tuple[WorkflowCallInput, ...]:
    """Extract `on.workflow_call.inputs` declarations from a reusable workflow YAML."""
    lines = text.splitlines()
    block = _find_workflow_call_inputs_block(lines)
    if block is None:
        return ()

    item_indent = block.inputs_indent + 2
    field_indent = block.inputs_indent + 4
    items: list[WorkflowCallInput] = []
    current: _MutableCallInput | None = None

    for line in _extract_input_section_lines(lines, block):
        if line.indent == item_indent and line.stripped.endswith(":"):
            if current is not None:
                items.append(current.freeze())
            current = _MutableCallInput(name=line.stripped[:-1].strip())
        elif line.indent == field_indent and current is not None:
            _apply_call_input_field(current, line.stripped)

    if current is not None:
        items.append(current.freeze())
    return tuple(items)


# --- Shared verification helpers ----------------------------------------------


def check_equal(
    issues: list[str], label: str, actual: object, expected: object
) -> None:
    if actual != expected:
        issues.append(f"{label}: expected {expected!r}, got {actual!r}")


def check_planners(
    issues: list[str],
    jobs: Mapping[str, ParsedJob],
    planners: tuple[PlannerBindingExpectation, ...],
) -> None:
    for planner in planners:
        job = jobs.get(planner.job_id)
        if job is None:
            issues.append(f"jobs.{planner.job_id}: missing planner/gate job")
            continue
        comment = planner.binding.comment()
        if comment not in job.header_comments:
            issues.append(
                f"jobs.{planner.job_id} header comment: missing {comment!r} "
                f"(found {job.header_comments!r})"
            )
        check_equal(
            issues,
            f"jobs.{planner.job_id}.outputs.plan",
            job.output("plan"),
            planner.plan_output_expr,
        )


def check_job_gates(
    issues: list[str],
    jobs: Mapping[str, ParsedJob],
    gates: tuple[JobGateExpectation, ...],
) -> None:
    for expected_gate in gates:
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
        check_equal(
            issues,
            f"jobs.{expected_gate.job_id}.if",
            job.scalar("if"),
            expected_gate.gate.expression,
        )


def check_with_inputs(
    issues: list[str],
    jobs: Mapping[str, ParsedJob],
    with_inputs: tuple[WithInputExpectation, ...],
) -> None:
    for expected_with in with_inputs:
        job = jobs.get(expected_with.job_id)
        if job is not None:
            check_equal(
                issues,
                f"jobs.{expected_with.job_id}.with.{expected_with.input_key}",
                job.with_input(expected_with.input_key),
                expected_with.expression,
            )


def check_flat_bool_gates(
    issues: list[str],
    text: str,
    *,
    pattern: re.Pattern[str] = FLAT_PLAN_BOOL_RE,
) -> None:
    for match in pattern.finditer(text):
        issues.append(
            f"legacy flat string-boolean gate still present: {match.group(0)!r}"
        )


def check_job_id_enum_parity(
    issues: list[str],
    workflow_label: str,
    jobs: Mapping[str, ParsedJob],
    enum_job_ids: frozenset[str],
    *,
    enum_label: str,
) -> None:
    """Verify a Python job-ID enum matches a workflow YAML's `jobs:` keys 1-to-1."""
    yaml_ids = frozenset(jobs.keys())
    missing_from_yaml = sorted(enum_job_ids - yaml_ids)
    missing_from_enum = sorted(yaml_ids - enum_job_ids)
    if missing_from_yaml:
        issues.append(
            f"{enum_label} declares job ID(s) absent from {workflow_label}: "
            f"{missing_from_yaml!r}"
        )
    if missing_from_enum:
        issues.append(
            f"{workflow_label} declares job ID(s) missing from {enum_label}: "
            f"{missing_from_enum!r}"
        )


# --- Artifact-pair & reusable-workflow verifier -------------------------------


@dataclass(frozen=True)
class ArtifactTransfer:
    """One `upload-artifact` or `download-artifact` step (direct or via reusable call)."""

    workflow: str
    job_id: str
    step_label: str
    name: str
    pattern: str
    run_id: str


@dataclass(frozen=True)
class _InputBindings:
    """Resolved caller+default input bindings for one reusable workflow invocation."""

    entries: tuple[KeyVal, ...]

    def get(self, key: str, default: str = "") -> str:
        for entry in self.entries:
            if entry.key == key:
                return entry.value
        return default


def _substitute_inputs(template: str, inputs_map: _InputBindings) -> str:
    def _replace(match: re.Match[str]) -> str:
        return inputs_map.get(match.group(1), "")

    return _INPUT_REF_RE.sub(_replace, template)


def _step_disabled_by_caller_inputs(step_cond: str, inputs_map: _InputBindings) -> bool:
    if not step_cond:
        return False
    for match in _INPUT_NONEMPTY_GUARD_RE.finditer(step_cond):
        if not inputs_map.get(match.group(1), "").strip():
            return True
    for match in _INPUT_BOOL_GUARD_RE.finditer(step_cond):
        val = inputs_map.get(match.group(1), "")
        if _is_yaml_false(val):
            return True
    return False


def _template_to_regex(template: str, *, allow_glob: bool = False) -> re.Pattern[str]:
    parts: list[str] = []
    pos = 0
    for match in _GHA_EXPR_RE.finditer(template):
        literal = template[pos : match.start()]
        parts.append(_literal_to_regex(literal, allow_glob=allow_glob))
        parts.append(".*" if allow_glob else ".+")
        pos = match.end()
    parts.append(_literal_to_regex(template[pos:], allow_glob=allow_glob))
    return re.compile("^" + "".join(parts) + "$")


def _literal_to_regex(literal: str, *, allow_glob: bool) -> str:
    if not allow_glob:
        return re.escape(literal)
    out: list[str] = []
    for ch in literal:
        if ch == "*":
            out.append(".*")
        elif ch == "?":
            out.append(".")
        else:
            out.append(re.escape(ch))
    return "".join(out)


def _artifact_matches_upload(
    upload_name: str, *, download_name: str, download_pattern: str
) -> bool:
    if download_pattern:
        pat_re = _template_to_regex(download_pattern, allow_glob=True)
        upload_probe = _GHA_EXPR_RE.sub(_EXPR_PROBE_TOKEN, upload_name)
        return pat_re.fullmatch(upload_probe) is not None

    if not download_name:
        return False
    if download_name == upload_name:
        return True
    up_re = _template_to_regex(upload_name, allow_glob=False)
    if "${{" not in download_name:
        return up_re.fullmatch(download_name) is not None
    dl_re = _template_to_regex(download_name, allow_glob=False)
    dl_probe = _GHA_EXPR_RE.sub(_EXPR_PROBE_TOKEN, download_name)
    up_probe = _GHA_EXPR_RE.sub(_EXPR_PROBE_TOKEN, upload_name)
    return (
        up_re.fullmatch(dl_probe) is not None and dl_re.fullmatch(up_probe) is not None
    )


def _is_cross_workflow_dynamic_download(transfer: ArtifactTransfer) -> bool:
    if not transfer.run_id or "github.run_id" in transfer.run_id:
        return False
    stripped = transfer.name.strip()
    return (
        stripped.startswith("${{")
        and stripped.endswith("}}")
        and stripped.count("${{") == 1
    )


def _validate_reusable_inputs(
    *,
    workflow_name: str,
    job_id: str,
    callee_name: str,
    declared_inputs: tuple[WorkflowCallInput, ...],
    caller_with: Mapping[str, str],
    issues: list[str],
) -> _InputBindings:
    declared_by_name = {inp.name: inp for inp in declared_inputs}
    for passed_key in sorted(caller_with):
        if passed_key not in declared_by_name:
            issues.append(
                f"{workflow_name}:{job_id}.with.{passed_key}: undeclared input "
                f"for reusable workflow {callee_name!r}"
            )
    for inp in declared_inputs:
        if inp.required and not inp.has_default and inp.name not in caller_with:
            issues.append(
                f"{workflow_name}:{job_id}: missing required input {inp.name!r} "
                f"for reusable workflow {callee_name!r}"
            )
    return _InputBindings(
        entries=tuple(
            KeyVal(inp.name, caller_with.get(inp.name, inp.default_value))
            for inp in declared_inputs
        )
    )


def _record_step_transfer(
    *,
    workflow_name: str,
    job_id: str,
    step: StepRecord,
    label: str,
    uploads: list[ArtifactTransfer],
    downloads: list[ArtifactTransfer],
    inputs_map: _InputBindings | None = None,
    skip_reusable_input_downloads: bool = False,
) -> None:
    def _resolve(raw: str) -> str:
        val = unquote_yaml(raw)
        return (
            _substitute_inputs(val, inputs_map).strip()
            if inputs_map is not None
            else val.strip()
        )

    if step.uses.startswith(_UPLOAD_ARTIFACT_PREFIX):
        resolved = _resolve(step.with_input("name") or "")
        if resolved:
            uploads.append(
                ArtifactTransfer(workflow_name, job_id, label, resolved, "", "")
            )
    elif step.uses.startswith(_DOWNLOAD_ARTIFACT_PREFIX):
        resolved_name = _resolve(step.with_input("name") or "")
        resolved_pat = _resolve(step.with_input("pattern") or "")
        if skip_reusable_input_downloads and (
            "${{ inputs." in resolved_name or "${{ inputs." in resolved_pat
        ):
            return
        if resolved_name or resolved_pat:
            resolved_run_id = _resolve(step.with_input("run-id") or "")
            downloads.append(
                ArtifactTransfer(
                    workflow_name,
                    job_id,
                    label,
                    resolved_name,
                    resolved_pat,
                    resolved_run_id,
                )
            )


def _collect_reusable_call_transfers(
    *,
    workflow_name: str,
    job: ParsedJob,
    uses_ref: str,
    workflows_dir: Path,
    issues: list[str],
    uploads: list[ArtifactTransfer],
    downloads: list[ArtifactTransfer],
) -> None:
    callee_name = uses_ref[len(_LOCAL_REUSABLE_PREFIX) :]
    callee_path = workflows_dir / callee_name
    if not callee_path.is_file():
        issues.append(
            f"{workflow_name}:{job.job_id}.uses: referenced reusable workflow "
            f"{uses_ref!r} does not exist"
        )
        return

    callee_text = callee_path.read_text(encoding="utf-8")
    effective_inputs = _validate_reusable_inputs(
        workflow_name=workflow_name,
        job_id=job.job_id,
        callee_name=callee_name,
        declared_inputs=extract_workflow_call_inputs(callee_text),
        caller_with={kv.key: unquote_yaml(kv.value) for kv in job.with_inputs},
        issues=issues,
    )
    for cjob in extract_jobs(callee_text).values():
        for step in cjob.steps:
            if _step_disabled_by_caller_inputs(step.cond, effective_inputs):
                continue
            _record_step_transfer(
                workflow_name=workflow_name,
                job_id=job.job_id,
                step=step,
                label=f"{callee_name}:{step.name or step.uses}",
                uploads=uploads,
                downloads=downloads,
                inputs_map=effective_inputs,
            )


def _verify_downloads_against_uploads(
    *,
    wf_name: str,
    uploads: list[ArtifactTransfer],
    downloads: list[ArtifactTransfer],
    issues: list[str],
) -> None:
    for dl in downloads:
        if _is_cross_workflow_dynamic_download(dl):
            continue
        matched = any(
            _artifact_matches_upload(
                up.name, download_name=dl.name, download_pattern=dl.pattern
            )
            for up in uploads
        )
        if not matched:
            target = f"pattern={dl.pattern!r}" if dl.pattern else f"name={dl.name!r}"
            available = sorted({up.name for up in uploads})
            issues.append(
                f"{wf_name}:{dl.job_id} ({dl.step_label}): download-artifact "
                f"{target} matches no upload-artifact in {wf_name} "
                f"(producers: {available!r})"
            )


def _check_job_outputs_fromjson(
    issues: list[str], workflow_name: str, job: ParsedJob
) -> None:
    for out in job.outputs:
        for call in _FROMJSON_CALL_RE.finditer(out.value):
            arg = call.group(1)
            has_ref = (
                _STEPS_OUT_RE.search(arg) is not None
                or _NEEDS_OUT_RE.search(arg) is not None
            )
            if has_ref and arg.find("||") == -1:
                issues.append(
                    f"{workflow_name}:{job.job_id}.outputs.{out.key}: "
                    f"unguarded fromJSON({arg.strip()}) lacks empty-string "
                    f"fallback (use `|| '{{}}'`)"
                )


def _check_always_if_fromjson(
    issues: list[str], workflow_name: str, job: ParsedJob
) -> None:
    job_if = job.scalar("if")
    if not job_if or not _ALWAYS_LIKE_RE.search(job_if):
        return
    for call in _FROMJSON_CALL_RE.finditer(job_if):
        arg = call.group(1)
        if arg.find("||") != -1:
            continue
        needs_ref = _NEEDS_OUT_RE.search(arg)
        if needs_ref is None and _STEPS_OUT_RE.search(arg) is None:
            continue
        if needs_ref is not None:
            guard_pat = re.compile(
                rf"\bneeds\.{re.escape(needs_ref.group('target'))}\.result\s*==\s*'success'\s*&&"
            )
            if guard_pat.search(job_if[: call.start()]):
                continue
        issues.append(
            f"{workflow_name}:{job.job_id}.if: unguarded fromJSON({arg.strip()}) "
            f"under always()/failure()/cancelled() lacks `|| '{{}}'` fallback or "
            "preceding `needs.<job>.result == 'success'` guard"
        )


def check_job_output_fromjson_guards(
    issues: list[str],
    workflow_name: str,
    jobs: Mapping[str, ParsedJob],
) -> None:
    """Reject unguarded `fromJSON(steps/needs.*.outputs.*)` in job `outputs:` and
    `always()`/`failure()`/`cancelled()` job `if:` gates (soldr#5798).

    GitHub Actions evaluates `jobs.<id>.outputs` even after a step fails or is
    OOM-killed; an unguarded `fromJSON(steps.plan.outputs.plan)` crashes output
    evaluation on empty `""` (`Error reading JToken from JsonReader`).
    """
    for job in jobs.values():
        _check_job_outputs_fromjson(issues, workflow_name, job)
        _check_always_if_fromjson(issues, workflow_name, job)


def check_workflow_artifacts_and_calls(
    workflow_path: Path,
    *,
    workflows_dir: Path | None = None,
) -> DriftReport:
    """Verify `upload-artifact` <-> `download-artifact` pairs, reusable calls,
    and `fromJSON` empty-string guards."""
    if not workflow_path.is_file():
        return DriftReport(
            False, str(workflow_path), (f"workflow not found: {workflow_path}",)
        )
    wf_dir = workflows_dir or workflow_path.parent
    wf_name = workflow_path.name
    is_reusable = wf_name.startswith("_")
    jobs = extract_jobs(workflow_path.read_text(encoding="utf-8"))

    issues: list[str] = []
    check_job_output_fromjson_guards(issues, wf_name, jobs)
    uploads: list[ArtifactTransfer] = []
    downloads: list[ArtifactTransfer] = []

    for job in jobs.values():
        uses_ref = unquote_yaml(job.scalar("uses") or "")
        if uses_ref.startswith(_LOCAL_REUSABLE_PREFIX):
            _collect_reusable_call_transfers(
                workflow_name=wf_name,
                job=job,
                uses_ref=uses_ref,
                workflows_dir=wf_dir,
                issues=issues,
                uploads=uploads,
                downloads=downloads,
            )
            continue
        for step in job.steps:
            _record_step_transfer(
                workflow_name=wf_name,
                job_id=job.job_id,
                step=step,
                label=step.name or step.uses,
                uploads=uploads,
                downloads=downloads,
                skip_reusable_input_downloads=is_reusable,
            )

    _verify_downloads_against_uploads(
        wf_name=wf_name, uploads=uploads, downloads=downloads, issues=issues
    )
    return DriftReport(
        in_sync=not issues, path=str(workflow_path), issues=tuple(issues)
    )


def check_target_run_typed_execution(workflow_path: Path) -> DriftReport:
    """Verify `_ci-target-run.yml` reads typed `needs.plan.outputs.*` booleans."""
    if not workflow_path.is_file():
        return DriftReport(
            False, str(workflow_path), (f"workflow not found: {workflow_path}",)
        )
    text = workflow_path.read_text(encoding="utf-8")
    jobs = extract_jobs(text)
    issues: list[str] = []
    check_flat_bool_gates(issues, text)
    target_run = jobs.get("target-run")
    if target_run is None:
        issues.append("jobs.target-run: missing job")
    else:
        for step in target_run.steps:
            if not step.cond:
                continue
            match = _TARGET_EXEC_STRINGLY_RE.search(step.cond)
            if match is not None:
                issues.append(
                    f"_ci-target-run.yml:target-run/{step.name or step.uses}: "
                    f"stringly target_execution check still present: {match.group(0)!r}"
                )
    return DriftReport(
        in_sync=not issues, path=str(workflow_path), issues=tuple(issues)
    )


def check_all_workflow_artifacts_and_calls(
    workflows_dir: Path = DEFAULT_WORKFLOWS_DIR,
) -> DriftReport:
    """Verify artifact pairs, reusable workflow calls, and target-run typed flags."""
    if not workflows_dir.is_dir():
        return DriftReport(
            False,
            str(workflows_dir),
            (f"workflows directory not found: {workflows_dir}",),
        )
    issues: list[str] = []
    for wf_path in sorted(workflows_dir.glob("*.yml")):
        report = check_workflow_artifacts_and_calls(
            wf_path, workflows_dir=workflows_dir
        )
        issues.extend(report.issues)
    target_run_path = workflows_dir / "_ci-target-run.yml"
    if target_run_path.is_file():
        tr_report = check_target_run_typed_execution(target_run_path)
        issues.extend(tr_report.issues)
    return DriftReport(
        in_sync=not issues, path=str(workflows_dir), issues=tuple(issues)
    )


class _CliArgs(NamedTuple):
    check_all: bool
    workflows_dir: Path


def _parse_cli_args(
    parser: argparse.ArgumentParser, argv: list[str] | None
) -> _CliArgs:
    raw = parser.parse_args(argv)
    if not isinstance(raw.check_all, bool) or not isinstance(raw.workflows_dir, Path):
        raise ValueError("Invalid parsed command-line arguments")
    return _CliArgs(check_all=raw.check_all, workflows_dir=raw.workflows_dir)


def main(argv: list[str] | None = None) -> int:
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument(
        "--check-all",
        action="store_true",
        default=True,
        help="verify artifact pairs, reusable workflow calls, and target-run typed flags",
    )
    parser.add_argument(
        "--workflows-dir",
        type=Path,
        default=DEFAULT_WORKFLOWS_DIR,
        help="directory containing GitHub Actions workflows",
    )
    args = _parse_cli_args(parser, argv)
    report = check_all_workflow_artifacts_and_calls(args.workflows_dir)
    if not report.in_sync:
        print(f"error: workflow contract verification failed in {report.path}:")
        for issue in report.issues:
            print(f"  - {issue}")
        return 1
    print(f"_workflow_spec_dsl: {report.path} is in sync (0 issues).")
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
