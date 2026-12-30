#!/usr/bin/env python3
"""Typed GitHub Actions YAML + `${{ ... }}` Expression AST & Walker (`GEN-043g` / `EXPR-009`).

Self-contained, reusable static analysis module (stdlib + PyYAML `yaml.compose`,
zero repository-specific coupling) designed to migrate cleanly into `forge-ci/ci.yml`:

- Layer 1 — Line-preserving YAML Workflow AST (`yaml.compose` -> frozen `@dataclass`
  nodes carrying 1-indexed `line`/`col` source spans and `# ci-plan:` bindings).
- Layer 2 — String-literal-aware `${{ ... }}` extractor and recursive-descent
  GitHub Actions expression parser (`IdentNode`, `LiteralNode`, `PropAccessNode`,
  `IndexAccessNode`, `CallNode`, `UnaryOpNode`, `BinaryOpNode`).
- Layer 3 — Typed AST walker (`walk_workflow_exprs` / `walk_expr`) enforcing
  `GEN-043g` (`EXPR-009`) with zero baseline and zero legacy allowlist across
  every `# ci-plan:` workflow's downstream jobs:
  1. Ban raw single-event payloads (`github.event.{pull_request,merge_group,push,inputs,workflow_run}`).
  2. Ban raw event/ref decision predicates (`github.event_name`, `github.ref`,
     `github.ref_name` compared with `==` / `!=`).
  3. Verify every `fromJSON(needs.<planner>.outputs.<plan_key> ...).<field>`
     access against the Python `*Plan` `@dataclass` AST and require an inline
     `|| '{}'` empty-string guard in `outputs:` and bridged
     `always()`/`failure()`/`!cancelled()` contexts.

Usage:
    uv run --no-project --python 3.13 --with pyyaml python .github/scripts/gha_workflow_ast.py --check-all
"""

# pyright: strict, reportUnnecessaryComparison=error, reportUnnecessaryContains=error, reportMatchNotExhaustive=error

from __future__ import annotations

import argparse
import ast
import re
from collections.abc import Iterator, Mapping
from dataclasses import dataclass
from enum import Enum
from pathlib import Path
from typing import NamedTuple, NewType, TypeAlias

import yaml

REPO_ROOT = Path(__file__).resolve().parents[2]
DEFAULT_WORKFLOWS_DIR = REPO_ROOT / ".github" / "workflows"

_CI_PLAN_RE = re.compile(
    r"#\s*ci-plan:\s*(?P<script>[^\s#:]+)::(?P<cls>[A-Za-z_][A-Za-z0-9_]*)"
)
_OUTPUT_KEY_LINE_RE = re.compile(r"^\s*(?P<key>[A-Za-z0-9_-]+)\s*:")
_NUM_RE = re.compile(r"-?(?:0[xX][0-9a-fA-F]+|\d+(?:\.\d+)?(?:[eE][+-]?\d+)?)")
_IDENT_RE = re.compile(r"[A-Za-z_][A-Za-z0-9_-]*")


# --- Enums & source-location records ------------------------------------------


class ConsumerSlot(Enum):
    """Typed workflow slot walked inside a downstream consumer job."""

    JOB_IF = "job.if"
    JOB_OUTPUTS = "job.outputs"
    JOB_ENV = "job.env"
    JOB_WITH = "job.with"
    STEP_IF = "step.if"
    STEP_ENV = "step.env"
    STEP_WITH = "step.with"
    STEP_RUN = "step.run"


class ViolationCode(Enum):
    """Machine-readable `GEN-043g` (`EXPR-009`) diagnostic codes."""

    RAW_EVENT_PAYLOAD = "GEN-043g/raw-event-payload"
    RAW_EVENT_PREDICATE = "GEN-043g/raw-event-predicate"
    UNKNOWN_PLAN_FIELD = "GEN-043g/unknown-plan-field"
    UNGUARDED_FROMJSON_PLAN = "GEN-043g/unguarded-fromjson-plan"
    INVALID_PLAN_SCHEMA = "GEN-043g/invalid-plan-schema"
    EXPR_PARSE_ERROR = "GEN-043g/expr-parse-error"


class UnaryOp(Enum):
    """Unary operators supported in GitHub Actions expressions."""

    NOT = "!"


class BinaryOp(Enum):
    """Binary operators supported in GitHub Actions expressions."""

    OR = "||"
    AND = "&&"
    EQ = "=="
    NE = "!="
    LT = "<"
    LE = "<="
    GT = ">"
    GE = ">="


class _RootKey(Enum):
    NAME = "name"
    RUN_NAME = "run-name"
    ENV = "env"
    JOBS = "jobs"
    OTHER = "other"


class _JobKey(Enum):
    NEEDS = "needs"
    IF = "if"
    RUNS_ON = "runs-on"
    USES = "uses"
    OUTPUTS = "outputs"
    ENV = "env"
    WITH = "with"
    STEPS = "steps"
    OTHER = "other"


class _StepKey(Enum):
    ID = "id"
    NAME = "name"
    IF = "if"
    USES = "uses"
    RUN = "run"
    ENV = "env"
    WITH = "with"
    OTHER = "other"


class _TokKind(Enum):
    IDENT = "ident"
    STRING = "string"
    NUMBER = "number"
    BOOL = "bool"
    NULL = "null"
    STAR = "star"
    DOT = "dot"
    LPAREN = "lparen"
    RPAREN = "rparen"
    LBRACKET = "lbracket"
    RBRACKET = "rbracket"
    COMMA = "comma"
    NOT = "not"
    AND = "and"
    OR = "or"
    EQ = "eq"
    NE = "ne"
    LT = "lt"
    LE = "le"
    GT = "gt"
    GE = "ge"
    EOF = "eof"


class _BannedEventPayload(Enum):
    PULL_REQUEST = "pull_request"
    MERGE_GROUP = "merge_group"
    PUSH = "push"
    INPUTS = "inputs"
    WORKFLOW_RUN = "workflow_run"


class _BannedDecisionAttr(Enum):
    EVENT_NAME = "event_name"
    REF = "ref"
    REF_NAME = "ref_name"


class _StatusOverrideFn(Enum):
    ALWAYS = "always"
    FAILURE = "failure"
    CANCELLED = "cancelled"


# --- Edge parsers & wire adapters (stringly boundary) -------------------------


# stringly: edge
def _parse_root_key(raw: str) -> _RootKey:
    for member in _RootKey:
        if member is not _RootKey.OTHER and member.value == raw:
            return member
    return _RootKey.OTHER


# stringly: edge
def _parse_job_key(raw: str) -> _JobKey:
    for member in _JobKey:
        if member is not _JobKey.OTHER and member.value == raw:
            return member
    return _JobKey.OTHER


# stringly: edge
def _parse_step_key(raw: str) -> _StepKey:
    for member in _StepKey:
        if member is not _StepKey.OTHER and member.value == raw:
            return member
    return _StepKey.OTHER


# stringly: edge
def _parse_banned_payload(segment: str) -> _BannedEventPayload | None:
    low = segment.lower()
    for member in _BannedEventPayload:
        if member.value == low:
            return member
    return None


# stringly: edge
def _parse_banned_decision_attr(segment: str) -> _BannedDecisionAttr | None:
    low = segment.lower()
    for member in _BannedDecisionAttr:
        if member.value == low:
            return member
    return None


# stringly: edge
def _parse_status_override_fn(name: str) -> _StatusOverrideFn | None:
    low = name.lower()
    for member in _StatusOverrideFn:
        if member.value == low:
            return member
    return None


# stringly: edge
def _is_github_ident(name: str) -> bool:
    return name.lower() == "github"


# stringly: edge
def _is_event_ident(name: str) -> bool:
    return name.lower() == "event"


# stringly: edge
def _is_needs_ident(name: str) -> bool:
    return name.lower() == "needs"


# stringly: edge
def _is_outputs_ident(name: str) -> bool:
    return name.lower() == "outputs"


# stringly: edge
def _is_result_ident(name: str) -> bool:
    return name.lower() == "result"


# stringly: edge
def _is_success_literal(value: str) -> bool:
    return value.lower() == "success"


# stringly: edge
def _is_fromjson_ident(name: str) -> bool:
    return name.lower() == "fromjson"


# stringly: edge
def _is_empty_object_json(value: str) -> bool:
    return value.strip() == "{}"


# stringly: edge
def _is_dataclass_decorator_name(name: str) -> bool:
    return name == "dataclass"


# stringly: edge
def _is_frozen_kwarg(name: str | None) -> bool:
    return name == "frozen"


# stringly: edge
def _is_optional_name(name: str) -> bool:
    return name == "Optional"


# stringly: edge
def _is_block_scalar_style(style: str | None) -> bool:
    return style in ("|", ">")


# stringly: edge
def _is_literal_block_style(style: str | None) -> bool:
    return style == "|"


# stringly: edge
def _classify_keyword_token(ident: str) -> _TokKind:
    low = ident.lower()
    if low in ("true", "false"):
        return _TokKind.BOOL
    if low == "null":
        return _TokKind.NULL
    return _TokKind.IDENT


# stringly: edge
def _is_true_keyword(ident: str) -> bool:
    return ident.lower() == "true"


# stringly: edge
def violation_code_wire(code: ViolationCode) -> str:
    return code.value


# stringly: edge
def consumer_slot_wire(slot: ConsumerSlot) -> str:
    return slot.value


# stringly: edge
def binary_op_wire(op: BinaryOp) -> str:
    return op.value


# stringly: edge
def _tok_kind_label(kind: _TokKind) -> str:
    return kind.name


# --- Layer 1: Line-preserving YAML Workflow AST -------------------------------


@dataclass(frozen=True)
class SourceSpan:
    """1-indexed source position from PyYAML `Node.start_mark`."""

    line: int
    col: int


@dataclass(frozen=True)
class ScalarField:
    """One YAML mapping scalar field with exact key and value source positions."""

    key: str
    value: str
    span: SourceSpan
    value_span: SourceSpan
    style: str | None = None

    def line_at_offset(self, offset: int) -> int:
        """Compute 1-indexed file line for a character offset inside `self.value`."""
        if _is_literal_block_style(self.style):
            return self.value_span.line + 1 + self.value.count("\n", 0, offset)
        if _is_block_scalar_style(self.style):
            return self.value_span.line + 1
        return self.value_span.line + self.value.count("\n", 0, offset)


@dataclass(frozen=True)
class CommentEntry:
    """One pure comment line captured alongside the YAML AST."""

    line: int
    indent: int
    text: str


@dataclass(frozen=True)
class CiPlanBinding:
    """Parsed `# ci-plan: <script.py>::<DataclassName>` directive bound to a job."""

    script_path: str
    dataclass_name: str
    output_key: str
    line: int


@dataclass(frozen=True)
class StepAst:
    """Typed AST node for one step inside a GitHub Actions job."""

    index: int
    step_id: str
    name: str
    span: SourceSpan
    if_field: ScalarField | None
    uses: ScalarField | None
    run: ScalarField | None
    env: tuple[ScalarField, ...]
    with_inputs: tuple[ScalarField, ...]

    @property
    def label(self) -> str:
        return self.name or self.step_id or f"steps[{self.index}]"


@dataclass(frozen=True)
class JobAst:
    """Typed AST node for one top-level job block in a workflow YAML."""

    job_id: str
    span: SourceSpan
    needs: tuple[str, ...]
    ci_plan_binding: CiPlanBinding | None
    if_field: ScalarField | None
    runs_on: ScalarField | None
    uses: ScalarField | None
    outputs: tuple[ScalarField, ...]
    env: tuple[ScalarField, ...]
    with_inputs: tuple[ScalarField, ...]
    steps: tuple[StepAst, ...]


@dataclass(frozen=True)
class WorkflowAst:
    """Line-preserving typed AST for one GitHub Actions workflow YAML file."""

    path: str
    name: ScalarField | None
    run_name: ScalarField | None
    top_env: tuple[ScalarField, ...]
    jobs: tuple[JobAst, ...]
    comments: tuple[CommentEntry, ...]

    def job_by_id(self, job_id: str) -> JobAst | None:
        for job in self.jobs:
            if job.job_id == job_id:
                return job
        return None

    def planner_jobs(self) -> tuple[JobAst, ...]:
        return tuple(job for job in self.jobs if job.ci_plan_binding is not None)

    def transitive_needs(self, job_id: str) -> frozenset[str]:
        by_id = {job.job_id: job for job in self.jobs}
        visited: set[str] = set()
        stack: list[str] = list(by_id[job_id].needs) if job_id in by_id else []
        while stack:
            current = stack.pop()
            if current in visited:
                continue
            visited.add(current)
            target = by_id.get(current)
            if target is not None:
                stack.extend(target.needs)
        return frozenset(visited)

    def downstream_jobs(self) -> tuple[JobAst, ...]:
        """Return every non-planner job that transitively `needs:` a `# ci-plan:` job."""
        planner_ids = frozenset(job.job_id for job in self.planner_jobs())
        if not planner_ids:
            return ()
        return tuple(
            job
            for job in self.jobs
            if job.job_id not in planner_ids
            and bool(self.transitive_needs(job.job_id) & planner_ids)
        )


@dataclass(frozen=True)
class _MapEntry:
    key: yaml.ScalarNode
    val: yaml.Node


def _node_span(node: yaml.Node) -> SourceSpan:
    return SourceSpan(line=node.start_mark.line + 1, col=node.start_mark.column + 1)


def _mapping_entries(node: yaml.Node) -> tuple[_MapEntry, ...]:
    if not isinstance(node, yaml.MappingNode):
        return ()
    out: list[_MapEntry] = []
    for raw_key, raw_val in node.value:
        if isinstance(raw_key, yaml.ScalarNode):
            out.append(_MapEntry(raw_key, raw_val))
    return tuple(out)


def _scalar_field(key_node: yaml.ScalarNode, val_node: yaml.Node) -> ScalarField | None:
    if not isinstance(val_node, yaml.ScalarNode):
        return None
    return ScalarField(
        key=str(key_node.value),
        value=str(val_node.value),
        span=_node_span(key_node),
        value_span=_node_span(val_node),
        style=val_node.style,
    )


def _extract_scalar_map(node: yaml.Node) -> tuple[ScalarField, ...]:
    fields: list[ScalarField] = []
    for entry in _mapping_entries(node):
        field = _scalar_field(entry.key, entry.val)
        if field is not None:
            fields.append(field)
    return tuple(fields)


def _extract_needs(node: yaml.Node) -> tuple[str, ...]:
    if isinstance(node, yaml.ScalarNode):
        val = str(node.value).strip()
        return (val,) if val else ()
    if isinstance(node, yaml.SequenceNode):
        out: list[str] = []
        for item in node.value:
            if isinstance(item, yaml.ScalarNode):
                val = str(item.value).strip()
                if val:
                    out.append(val)
        return tuple(out)
    return ()


def _extract_comments(lines: list[str]) -> tuple[CommentEntry, ...]:
    out: list[CommentEntry] = []
    for idx, raw in enumerate(lines):
        stripped = raw.lstrip()
        if stripped.startswith("#"):
            out.append(CommentEntry(idx + 1, len(raw) - len(stripped), stripped))
    return tuple(out)


def _extract_plan_binding(
    lines: list[str],
    header_line: int,
    end_line: int,
    job_indent: int,
) -> CiPlanBinding | None:
    """Locate `# ci-plan: <script>::<Dataclass>` on, above, or inside a job block."""
    header_idx = header_line - 1
    if 0 <= header_idx < len(lines):
        same_line = _CI_PLAN_RE.search(lines[header_idx])
        if same_line is not None:
            return CiPlanBinding(
                same_line.group("script"),
                same_line.group("cls"),
                "plan",
                header_line,
            )

    idx = header_idx - 1
    while idx >= 0 and lines[idx].lstrip().startswith("#"):
        found = _CI_PLAN_RE.search(lines[idx])
        if found is not None:
            return CiPlanBinding(
                found.group("script"),
                found.group("cls"),
                "plan",
                idx + 1,
            )
        idx -= 1

    upper = min(end_line, len(lines))
    for scan_idx in range(header_idx + 1, upper):
        raw = lines[scan_idx]
        stripped = raw.lstrip()
        indent = len(raw) - len(stripped)
        if not stripped or indent <= job_indent:
            continue
        found = _CI_PLAN_RE.search(raw)
        if found is not None:
            key_match = _OUTPUT_KEY_LINE_RE.match(raw)
            out_key = key_match.group("key") if key_match else "plan"
            return CiPlanBinding(
                found.group("script"),
                found.group("cls"),
                out_key,
                scan_idx + 1,
            )
    return None


@dataclass
class _StepBuilder:
    step_id: str = ""
    name: str = ""
    if_field: ScalarField | None = None
    uses: ScalarField | None = None
    run: ScalarField | None = None
    env: tuple[ScalarField, ...] = ()
    with_inputs: tuple[ScalarField, ...] = ()


def _apply_step_entry(builder: _StepBuilder, entry: _MapEntry) -> None:
    skey = _parse_step_key(str(entry.key.value))
    if skey is _StepKey.ENV:
        builder.env = _extract_scalar_map(entry.val)
    elif skey is _StepKey.WITH:
        builder.with_inputs = _extract_scalar_map(entry.val)
    elif skey is _StepKey.IF:
        builder.if_field = _scalar_field(entry.key, entry.val)
    elif skey is _StepKey.USES:
        builder.uses = _scalar_field(entry.key, entry.val)
    elif skey is _StepKey.RUN:
        builder.run = _scalar_field(entry.key, entry.val)
    elif skey is _StepKey.ID and isinstance(entry.val, yaml.ScalarNode):
        builder.step_id = str(entry.val.value)
    elif skey is _StepKey.NAME and isinstance(entry.val, yaml.ScalarNode):
        builder.name = str(entry.val.value)


def _parse_step_node(index: int, node: yaml.Node) -> StepAst | None:
    if not isinstance(node, yaml.MappingNode):
        return None
    builder = _StepBuilder()
    for entry in _mapping_entries(node):
        _apply_step_entry(builder, entry)
    return StepAst(
        index,
        builder.step_id,
        builder.name,
        _node_span(node),
        builder.if_field,
        builder.uses,
        builder.run,
        builder.env,
        builder.with_inputs,
    )


def _extract_steps(node: yaml.Node) -> tuple[StepAst, ...]:
    if not isinstance(node, yaml.SequenceNode):
        return ()
    steps: list[StepAst] = []
    for idx, item in enumerate(node.value):
        parsed = _parse_step_node(idx, item)
        if parsed is not None:
            steps.append(parsed)
    return tuple(steps)


@dataclass
class _JobBuilder:
    needs: tuple[str, ...] = ()
    if_field: ScalarField | None = None
    runs_on: ScalarField | None = None
    uses: ScalarField | None = None
    outputs: tuple[ScalarField, ...] = ()
    env: tuple[ScalarField, ...] = ()
    with_inputs: tuple[ScalarField, ...] = ()
    steps: tuple[StepAst, ...] = ()


def _apply_job_entry(builder: _JobBuilder, entry: _MapEntry) -> None:
    jkey = _parse_job_key(str(entry.key.value))
    if jkey is _JobKey.NEEDS:
        builder.needs = _extract_needs(entry.val)
    elif jkey is _JobKey.IF:
        builder.if_field = _scalar_field(entry.key, entry.val)
    elif jkey is _JobKey.RUNS_ON:
        builder.runs_on = _scalar_field(entry.key, entry.val)
    elif jkey is _JobKey.USES:
        builder.uses = _scalar_field(entry.key, entry.val)
    elif jkey is _JobKey.OUTPUTS:
        builder.outputs = _extract_scalar_map(entry.val)
    elif jkey is _JobKey.ENV:
        builder.env = _extract_scalar_map(entry.val)
    elif jkey is _JobKey.WITH:
        builder.with_inputs = _extract_scalar_map(entry.val)
    elif jkey is _JobKey.STEPS:
        builder.steps = _extract_steps(entry.val)


def _parse_job_node(
    entry: _MapEntry,
    lines: list[str],
    next_job_line: int,
) -> JobAst | None:
    if not isinstance(entry.val, yaml.MappingNode):
        return None
    builder = _JobBuilder()
    for field_entry in _mapping_entries(entry.val):
        _apply_job_entry(builder, field_entry)
    span = _node_span(entry.key)
    end_line = min(entry.val.end_mark.line + 1, next_job_line - 1)
    binding = _extract_plan_binding(lines, span.line, end_line, span.col - 1)
    return JobAst(
        str(entry.key.value),
        span,
        builder.needs,
        binding,
        builder.if_field,
        builder.runs_on,
        builder.uses,
        builder.outputs,
        builder.env,
        builder.with_inputs,
        builder.steps,
    )


def _parse_jobs_mapping(node: yaml.Node, lines: list[str]) -> tuple[JobAst, ...]:
    entries = _mapping_entries(node)
    jobs: list[JobAst] = []
    for idx, entry in enumerate(entries):
        next_line = (
            entries[idx + 1].key.start_mark.line + 1
            if idx + 1 < len(entries)
            else len(lines) + 1
        )
        parsed = _parse_job_node(entry, lines, next_line)
        if parsed is not None:
            jobs.append(parsed)
    return tuple(jobs)


def _compose_yaml(text: str) -> yaml.Node | None:
    loader = yaml.SafeLoader(text)
    try:
        return loader.get_single_node()
    finally:
        loader.dispose()


def parse_workflow_ast(text: str, *, path: str = "<memory>") -> WorkflowAst:
    """Compose a GitHub Actions workflow YAML string into a line-preserving `WorkflowAst`."""
    lines = text.splitlines()
    comments = _extract_comments(lines)
    root = _compose_yaml(text)
    if root is None or not isinstance(root, yaml.MappingNode):
        return WorkflowAst(path, None, None, (), (), comments)

    wf_name: ScalarField | None = None
    run_name: ScalarField | None = None
    top_env: tuple[ScalarField, ...] = ()
    jobs: tuple[JobAst, ...] = ()

    for entry in _mapping_entries(root):
        rkey = _parse_root_key(str(entry.key.value))
        if rkey is _RootKey.NAME:
            wf_name = _scalar_field(entry.key, entry.val)
        elif rkey is _RootKey.RUN_NAME:
            run_name = _scalar_field(entry.key, entry.val)
        elif rkey is _RootKey.ENV:
            top_env = _extract_scalar_map(entry.val)
        elif rkey is _RootKey.JOBS:
            jobs = _parse_jobs_mapping(entry.val, lines)

    return WorkflowAst(
        path=path,
        name=wf_name,
        run_name=run_name,
        top_env=top_env,
        jobs=jobs,
        comments=comments,
    )


def parse_workflow_file(path: Path) -> WorkflowAst:
    """Read and parse a workflow YAML file into a `WorkflowAst`."""
    return parse_workflow_ast(path.read_text(encoding="utf-8"), path=path.name)


# --- Layer 2: `${{ ... }}` Extractor & Recursive-Descent Expression AST -------


ExpressionText = NewType("ExpressionText", str)


@dataclass(frozen=True)
class ExprSpan:
    """One extracted GitHub Actions expression substring with 1-indexed file position."""

    source: ExpressionText
    line: int
    col: int


class ExprParseError(ValueError):
    """Raised when a GitHub Actions expression cannot be parsed."""


@dataclass(frozen=True)
class IdentNode:
    """Bare identifier expression node (e.g. `github`, `needs`)."""

    name: str


@dataclass(frozen=True)
class LiteralNode:
    """Scalar literal expression node (`str`, `int`, `float`, `bool`, `None`)."""

    value: str | int | float | bool | None


@dataclass(frozen=True)
class PropAccessNode:
    """Property dereference node (`base.attr` or wildcard `base.*`)."""

    base: ExprNode
    attr: str


@dataclass(frozen=True)
class IndexAccessNode:
    """Bracket index dereference node (`base[index]`)."""

    base: ExprNode
    index: ExprNode


@dataclass(frozen=True)
class CallNode:
    """Function call expression node (`fromJSON(...)`, `always()`, etc.)."""

    name: str
    args: tuple[ExprNode, ...]


@dataclass(frozen=True)
class UnaryOpNode:
    """Unary operator node (`!expr`)."""

    op: UnaryOp
    operand: ExprNode


@dataclass(frozen=True)
class BinaryOpNode:
    """Binary operator node (`left op right`)."""

    op: BinaryOp
    left: ExprNode
    right: ExprNode


ExprNode: TypeAlias = (
    IdentNode
    | LiteralNode
    | PropAccessNode
    | IndexAccessNode
    | CallNode
    | UnaryOpNode
    | BinaryOpNode
)


def _scan_expr_close(text: str, start: int) -> int:
    """Return index of matching `}}` outside single-quoted GHA literals, or -1."""
    idx = start
    length = len(text)
    in_single = False
    while idx < length:
        ch = text[idx]
        if in_single:
            if ch == "'":
                if idx + 1 < length and text[idx + 1] == "'":
                    idx += 2
                    continue
                in_single = False
            idx += 1
            continue
        if ch == "'":
            in_single = True
            idx += 1
            continue
        if ch == "}" and idx + 1 < length and text[idx + 1] == "}":
            return idx
        idx += 1
    return -1


def extract_expr_spans(
    scalar: ScalarField,
    *,
    bare_if: bool = False,
) -> tuple[ExprSpan, ...]:
    """Extract every `${{ ... }}` expression (or bare `if:` expression) from a scalar."""
    text = scalar.value
    spans: list[ExprSpan] = []
    pos = 0
    while True:
        open_idx = text.find("${{", pos)
        if open_idx == -1:
            break
        close_idx = _scan_expr_close(text, open_idx + 3)
        if close_idx == -1:
            break
        body = text[open_idx + 3 : close_idx].strip()
        if body:
            spans.append(
                ExprSpan(
                    source=ExpressionText(body),
                    line=scalar.line_at_offset(open_idx),
                    col=scalar.value_span.col,
                )
            )
        pos = close_idx + 2
    if spans:
        return tuple(spans)
    if bare_if:
        stripped = text.strip()
        if stripped:
            return (
                ExprSpan(
                    source=ExpressionText(stripped),
                    line=scalar.value_span.line,
                    col=scalar.value_span.col,
                ),
            )
    return ()


@dataclass(frozen=True)
class _ExprToken:
    tok_kind: _TokKind
    text: str
    pos: int


_TWO_CHAR_OPS: Mapping[str, _TokKind] = {
    "&&": _TokKind.AND,
    "||": _TokKind.OR,
    "==": _TokKind.EQ,
    "!=": _TokKind.NE,
    "<=": _TokKind.LE,
    ">=": _TokKind.GE,
}
_ONE_CHAR_OPS: Mapping[str, _TokKind] = {
    "*": _TokKind.STAR,
    ".": _TokKind.DOT,
    "(": _TokKind.LPAREN,
    ")": _TokKind.RPAREN,
    "[": _TokKind.LBRACKET,
    "]": _TokKind.RBRACKET,
    ",": _TokKind.COMMA,
    "!": _TokKind.NOT,
    "<": _TokKind.LT,
    ">": _TokKind.GT,
}


@dataclass(frozen=True)
class _LexStep:
    token: _ExprToken
    next_pos: int


def _lex_string(source: str, pos: int) -> _LexStep:
    idx = pos + 1
    length = len(source)
    chars: list[str] = []
    while idx < length:
        ch = source[idx]
        if ch == "'":
            if idx + 1 < length and source[idx + 1] == "'":
                chars.append("'")
                idx += 2
                continue
            return _LexStep(_ExprToken(_TokKind.STRING, "".join(chars), pos), idx + 1)
        chars.append(ch)
        idx += 1
    raise ExprParseError(f"unterminated string literal at col {pos + 1} in {source!r}")


def _lex_next(source: str, pos: int) -> _LexStep:
    ch = source[pos]
    if ch == "'":
        return _lex_string(source, pos)
    two = source[pos : pos + 2]
    if two in _TWO_CHAR_OPS:
        return _LexStep(_ExprToken(_TWO_CHAR_OPS[two], two, pos), pos + 2)
    if ch in _ONE_CHAR_OPS:
        return _LexStep(_ExprToken(_ONE_CHAR_OPS[ch], ch, pos), pos + 1)
    num_match = _NUM_RE.match(source, pos)
    if num_match is not None:
        return _LexStep(
            _ExprToken(_TokKind.NUMBER, num_match.group(0), pos),
            num_match.end(),
        )
    ident_match = _IDENT_RE.match(source, pos)
    if ident_match is not None:
        ident = ident_match.group(0)
        return _LexStep(
            _ExprToken(_classify_keyword_token(ident), ident, pos),
            ident_match.end(),
        )
    raise ExprParseError(f"unexpected character {ch!r} at col {pos + 1} in {source!r}")


def _tokenize_expr(source: str) -> tuple[_ExprToken, ...]:
    tokens: list[_ExprToken] = []
    pos = 0
    length = len(source)
    while pos < length:
        if source[pos].isspace():
            pos += 1
            continue
        step = _lex_next(source, pos)
        tokens.append(step.token)
        pos = step.next_pos
    tokens.append(_ExprToken(_TokKind.EOF, "", length))
    return tuple(tokens)


# stringly: edge
def _parse_number_literal(raw: str) -> int | float:
    low = raw.lower()
    if low.startswith("0x") or low.startswith("-0x"):
        return int(raw, 16)
    if "." in raw or "e" in low:
        return float(raw)
    return int(raw)


class _ExprParser:
    """Recursive-descent parser for GitHub Actions expressions."""

    def __init__(self, source: str, tokens: tuple[_ExprToken, ...]) -> None:
        self._source = source
        self._tokens = tokens
        self._pos = 0

    def _peek(self) -> _ExprToken:
        return self._tokens[self._pos]

    def _advance(self) -> _ExprToken:
        tok = self._tokens[self._pos]
        self._pos += 1
        return tok

    def _expect(self, expected: _TokKind) -> _ExprToken:
        tok = self._peek()
        if tok.tok_kind is not expected:
            raise ExprParseError(
                f"expected {_tok_kind_label(expected)} at col {tok.pos + 1}, got {tok.text!r} "
                f"in {self._source!r}"
            )
        return self._advance()

    def parse(self) -> ExprNode:
        node = self._parse_or()
        trailing = self._peek()
        if trailing.tok_kind is not _TokKind.EOF:
            raise ExprParseError(
                f"unexpected trailing token {trailing.text!r} at col "
                f"{trailing.pos + 1} in {self._source!r}"
            )
        return node

    def _parse_or(self) -> ExprNode:
        left = self._parse_and()
        while self._peek().tok_kind is _TokKind.OR:
            self._advance()
            left = BinaryOpNode(BinaryOp.OR, left, self._parse_and())
        return left

    def _parse_and(self) -> ExprNode:
        left = self._parse_equality()
        while self._peek().tok_kind is _TokKind.AND:
            self._advance()
            left = BinaryOpNode(BinaryOp.AND, left, self._parse_equality())
        return left

    def _parse_equality(self) -> ExprNode:
        left = self._parse_comparison()
        while self._peek().tok_kind in (_TokKind.EQ, _TokKind.NE):
            tok = self._advance()
            op = BinaryOp.EQ if tok.tok_kind is _TokKind.EQ else BinaryOp.NE
            left = BinaryOpNode(op, left, self._parse_comparison())
        return left

    def _parse_comparison(self) -> ExprNode:
        left = self._parse_unary()
        cmp_map: Mapping[_TokKind, BinaryOp] = {
            _TokKind.LT: BinaryOp.LT,
            _TokKind.LE: BinaryOp.LE,
            _TokKind.GT: BinaryOp.GT,
            _TokKind.GE: BinaryOp.GE,
        }
        while self._peek().tok_kind in cmp_map:
            tok = self._advance()
            left = BinaryOpNode(cmp_map[tok.tok_kind], left, self._parse_unary())
        return left

    def _parse_unary(self) -> ExprNode:
        if self._peek().tok_kind is _TokKind.NOT:
            self._advance()
            return UnaryOpNode(UnaryOp.NOT, self._parse_unary())
        return self._parse_postfix()

    def _parse_postfix(self) -> ExprNode:
        node = self._parse_primary()
        while True:
            kind = self._peek().tok_kind
            if kind is _TokKind.DOT:
                self._advance()
                attr_tok = self._advance()
                if attr_tok.tok_kind not in (
                    _TokKind.IDENT,
                    _TokKind.BOOL,
                    _TokKind.NULL,
                    _TokKind.STAR,
                ):
                    raise ExprParseError(
                        f"expected property name after '.' at col {attr_tok.pos + 1} "
                        f"in {self._source!r}"
                    )
                node = PropAccessNode(node, attr_tok.text)
            elif kind is _TokKind.LBRACKET:
                self._advance()
                index_expr = self._parse_or()
                self._expect(_TokKind.RBRACKET)
                node = IndexAccessNode(node, index_expr)
            else:
                return node

    def _parse_call_args(self) -> tuple[ExprNode, ...]:
        self._expect(_TokKind.LPAREN)
        args: list[ExprNode] = []
        if self._peek().tok_kind is _TokKind.RPAREN:
            self._advance()
            return ()
        while True:
            args.append(self._parse_or())
            if self._peek().tok_kind is _TokKind.COMMA:
                self._advance()
                continue
            self._expect(_TokKind.RPAREN)
            return tuple(args)

    def _parse_primary(self) -> ExprNode:
        tok = self._peek()
        if tok.tok_kind is _TokKind.STRING:
            self._advance()
            return LiteralNode(tok.text)
        if tok.tok_kind is _TokKind.NUMBER:
            self._advance()
            return LiteralNode(_parse_number_literal(tok.text))
        if tok.tok_kind is _TokKind.BOOL:
            self._advance()
            return LiteralNode(_is_true_keyword(tok.text))
        if tok.tok_kind is _TokKind.NULL:
            self._advance()
            return LiteralNode(None)
        if tok.tok_kind is _TokKind.LPAREN:
            self._advance()
            inner = self._parse_or()
            self._expect(_TokKind.RPAREN)
            return inner
        if tok.tok_kind is _TokKind.IDENT:
            self._advance()
            if self._peek().tok_kind is _TokKind.LPAREN:
                return CallNode(tok.text, self._parse_call_args())
            return IdentNode(tok.text)
        raise ExprParseError(
            f"unexpected token {tok.text!r} at col {tok.pos + 1} in {self._source!r}"
        )


def parse_gha_expr(source: str) -> ExprNode:
    """Parse one GitHub Actions expression body into a typed `ExprNode` AST."""
    tokens = _tokenize_expr(source)
    return _ExprParser(source, tokens).parse()


# --- Static Python `*Plan` `@dataclass` AST inspector -------------------------


@dataclass(frozen=True)
class PlanFieldInfo:
    """Static field metadata extracted from a Python `@dataclass` via `ast`."""

    name: str
    nested_dataclass: str | None = None


@dataclass(frozen=True)
class PlanSchemaInfo:
    """Static `@dataclass` schema extracted from `<script.py>::<DataclassName>`."""

    script_path: str
    dataclass_name: str
    is_frozen: bool
    fields: tuple[PlanFieldInfo, ...]
    nested: tuple[PlanSchemaInfo, ...] = ()

    def field_by_name(self, name: str) -> PlanFieldInfo | None:
        for field in self.fields:
            if field.name == name:
                return field
        return None

    def nested_by_name(self, name: str) -> PlanSchemaInfo | None:
        for schema in self.nested:
            if schema.dataclass_name == name:
                return schema
        return None


@dataclass(frozen=True)
class SchemaLoadResult:
    """Outcome of statically inspecting `<script.py>::<DataclassName>`."""

    schema: PlanSchemaInfo | None
    error: str | None = None


@dataclass(frozen=True)
class _DataclassFlags:
    is_dataclass: bool
    is_frozen: bool


def _py_ast_name(node: ast.expr) -> str:
    if isinstance(node, ast.Name):
        return node.id
    if isinstance(node, ast.Attribute):
        return node.attr
    return ""


def _dataclass_flags(cls: ast.ClassDef) -> _DataclassFlags:
    for dec in cls.decorator_list:
        if isinstance(dec, ast.Call) and _is_dataclass_decorator_name(
            _py_ast_name(dec.func)
        ):
            frozen = any(
                _is_frozen_kwarg(kw.arg)
                and isinstance(kw.value, ast.Constant)
                and kw.value.value is True
                for kw in dec.keywords
            )
            return _DataclassFlags(True, frozen)
        if _is_dataclass_decorator_name(_py_ast_name(dec)):
            return _DataclassFlags(True, False)
    return _DataclassFlags(False, False)


def _unwrap_optional_annotation(node: ast.expr) -> ast.expr:
    if isinstance(node, ast.Constant) and isinstance(node.value, str):
        try:
            return _unwrap_optional_annotation(ast.parse(node.value, mode="eval").body)
        except SyntaxError:
            return node
    if isinstance(node, ast.BinOp) and isinstance(node.op, ast.BitOr):
        non_none = [
            side
            for side in (node.left, node.right)
            if not (isinstance(side, ast.Constant) and side.value is None)
        ]
        if len(non_none) == 1:
            return _unwrap_optional_annotation(non_none[0])
    if isinstance(node, ast.Subscript) and _is_optional_name(_py_ast_name(node.value)):
        return _unwrap_optional_annotation(node.slice)
    return node


def _extract_dataclass_fields(
    cls: ast.ClassDef,
    by_name: Mapping[str, ast.ClassDef],
    dc_names: frozenset[str],
    visited: frozenset[str],
) -> tuple[PlanFieldInfo, ...]:
    if cls.name in visited:
        return ()
    next_visited = visited | {cls.name}
    merged: dict[str, PlanFieldInfo] = {}
    for base in cls.bases:
        base_cls = by_name.get(_py_ast_name(base))
        if base_cls is not None:
            for inherited in _extract_dataclass_fields(
                base_cls, by_name, dc_names, next_visited
            ):
                merged[inherited.name] = inherited
    for stmt in cls.body:
        if not (isinstance(stmt, ast.AnnAssign) and isinstance(stmt.target, ast.Name)):
            continue
        if stmt.target.id.startswith("_"):
            continue
        ann_name = _py_ast_name(_unwrap_optional_annotation(stmt.annotation))
        nested = ann_name if ann_name in dc_names else None
        merged[stmt.target.id] = PlanFieldInfo(stmt.target.id, nested)
    return tuple(merged.values())


def load_plan_dataclass_schema(
    repo_root: Path,
    script_path: str,
    dataclass_name: str,
) -> SchemaLoadResult:
    """Statically parse `<script_path>::<dataclass_name>` via Python `ast`."""
    resolved = (repo_root / script_path).resolve()
    root_resolved = repo_root.resolve()
    try:
        resolved.relative_to(root_resolved)
    except ValueError:
        return SchemaLoadResult(
            None, f"`# ci-plan:` path {script_path!r} escapes repository root"
        )
    if not resolved.is_file():
        return SchemaLoadResult(
            None, f"`# ci-plan:` script {script_path!r} does not exist"
        )
    try:
        tree = ast.parse(resolved.read_text(encoding="utf-8"), filename=script_path)
    except (OSError, SyntaxError) as exc:
        return SchemaLoadResult(
            None, f"`# ci-plan:` failed to parse {script_path!r}: {exc}"
        )

    by_name: dict[str, ast.ClassDef] = {}
    frozen_by_name: dict[str, bool] = {}
    for node in tree.body:
        if isinstance(node, ast.ClassDef):
            flags = _dataclass_flags(node)
            if flags.is_dataclass:
                by_name[node.name] = node
                frozen_by_name[node.name] = flags.is_frozen

    target = by_name.get(dataclass_name)
    if target is None:
        return SchemaLoadResult(
            None,
            f"`# ci-plan:` dataclass {dataclass_name!r} not found in {script_path!r}",
        )

    dc_names = frozenset(by_name)
    nested = tuple(
        PlanSchemaInfo(
            script_path=script_path,
            dataclass_name=name,
            is_frozen=frozen_by_name[name],
            fields=_extract_dataclass_fields(cls_node, by_name, dc_names, frozenset()),
        )
        for name, cls_node in sorted(by_name.items())
        if name != dataclass_name
    )
    fields = _extract_dataclass_fields(target, by_name, dc_names, frozenset())
    return SchemaLoadResult(
        PlanSchemaInfo(
            script_path=script_path,
            dataclass_name=dataclass_name,
            is_frozen=frozen_by_name[dataclass_name],
            fields=fields,
            nested=nested,
        ),
        None,
    )


# --- Layer 3: AST Walker & `GEN-043g` (`EXPR-009`) Static Rule ----------------


@dataclass(frozen=True)
class WalkedExpr:
    """One parsed expression attached to its workflow job, slot, and source position."""

    workflow_path: str
    job_id: str
    slot: ConsumerSlot
    field_key: str
    step_label: str
    expr_span: ExprSpan
    expr: ExprNode | None
    parse_error: str | None = None

    @property
    def site(self) -> str:
        slot_name = consumer_slot_wire(self.slot)
        if self.step_label:
            suffix = f".{self.field_key}" if self.field_key else ""
            return f"{self.step_label}:{slot_name}{suffix}"
        suffix = f".{self.field_key}" if self.field_key else ""
        return f"{slot_name}{suffix}"


@dataclass(frozen=True)
class Gen043gViolation:
    """One `GEN-043g` (`EXPR-009`) violation with exact line/col and context."""

    workflow: str
    line: int
    col: int
    job_id: str
    slot: ConsumerSlot
    site: str
    code: ViolationCode
    expression: str
    message: str

    def format_line(self) -> str:
        code_str = violation_code_wire(self.code)
        return (
            f"EXPR-009 ({code_str}) {self.workflow}:{self.line} "
            f"[{self.job_id} {self.site}]: {self.message} — expr: {self.expression!r}"
        )


@dataclass(frozen=True)
class Gen043gReport:
    """Aggregated `GEN-043g` (`EXPR-009`) verification result for a workflow or directory."""

    in_sync: bool
    path: str
    violations: tuple[Gen043gViolation, ...]


def walk_expr(node: ExprNode) -> Iterator[ExprNode]:
    """Yield `node` and every descendant `ExprNode` in pre-order."""
    yield node
    if isinstance(node, PropAccessNode):
        yield from walk_expr(node.base)
    elif isinstance(node, IndexAccessNode):
        yield from walk_expr(node.base)
        yield from walk_expr(node.index)
    elif isinstance(node, CallNode):
        for arg in node.args:
            yield from walk_expr(arg)
    elif isinstance(node, UnaryOpNode):
        yield from walk_expr(node.operand)
    elif isinstance(node, BinaryOpNode):
        yield from walk_expr(node.left)
        yield from walk_expr(node.right)


def _emit_scalar_exprs(
    out: list[WalkedExpr],
    wf_path: str,
    job_id: str,
    slot: ConsumerSlot,
    scalar: ScalarField | None,
    *,
    field_key: str = "",
    step_label: str = "",
    bare_if: bool = False,
) -> None:
    if scalar is None:
        return
    for span in extract_expr_spans(scalar, bare_if=bare_if):
        try:
            parsed = parse_gha_expr(span.source)
            out.append(
                WalkedExpr(wf_path, job_id, slot, field_key, step_label, span, parsed)
            )
        except ExprParseError as exc:
            out.append(
                WalkedExpr(
                    wf_path,
                    job_id,
                    slot,
                    field_key,
                    step_label,
                    span,
                    None,
                    str(exc),
                )
            )


def _walk_job_exprs(wf_path: str, job: JobAst) -> tuple[WalkedExpr, ...]:
    """Collect all expressions inside a job's consumer slots (excluding `runs-on`)."""
    out: list[WalkedExpr] = []
    _emit_scalar_exprs(
        out, wf_path, job.job_id, ConsumerSlot.JOB_IF, job.if_field, bare_if=True
    )
    for field in job.outputs:
        _emit_scalar_exprs(
            out,
            wf_path,
            job.job_id,
            ConsumerSlot.JOB_OUTPUTS,
            field,
            field_key=field.key,
        )
    for field in job.env:
        _emit_scalar_exprs(
            out, wf_path, job.job_id, ConsumerSlot.JOB_ENV, field, field_key=field.key
        )
    for field in job.with_inputs:
        _emit_scalar_exprs(
            out, wf_path, job.job_id, ConsumerSlot.JOB_WITH, field, field_key=field.key
        )
    for step in job.steps:
        label = step.label
        _emit_scalar_exprs(
            out,
            wf_path,
            job.job_id,
            ConsumerSlot.STEP_IF,
            step.if_field,
            step_label=label,
            bare_if=True,
        )
        for field in step.env:
            _emit_scalar_exprs(
                out,
                wf_path,
                job.job_id,
                ConsumerSlot.STEP_ENV,
                field,
                field_key=field.key,
                step_label=label,
            )
        for field in step.with_inputs:
            _emit_scalar_exprs(
                out,
                wf_path,
                job.job_id,
                ConsumerSlot.STEP_WITH,
                field,
                field_key=field.key,
                step_label=label,
            )
        _emit_scalar_exprs(
            out, wf_path, job.job_id, ConsumerSlot.STEP_RUN, step.run, step_label=label
        )
    return tuple(out)


def walk_workflow_exprs(
    wf: WorkflowAst,
    *,
    include_planners: bool = False,
) -> tuple[WalkedExpr, ...]:
    """Walk consumer expressions in `wf` (downstream jobs by default, excluding `runs-on`)."""
    target_jobs = wf.jobs if include_planners else wf.downstream_jobs()
    out: list[WalkedExpr] = []
    for job in target_jobs:
        out.extend(_walk_job_exprs(wf.path, job))
    return tuple(out)


def extract_prop_chain(node: ExprNode) -> tuple[str, ...] | None:
    """Flatten `a.b.c` or `a['b'].c` into `('a', 'b', 'c')`, or `None` if not a chain."""
    parts: list[str] = []
    current: ExprNode = node
    while True:
        if isinstance(current, PropAccessNode):
            parts.append(current.attr)
            current = current.base
        elif (
            isinstance(current, IndexAccessNode)
            and isinstance(current.index, LiteralNode)
            and isinstance(current.index.value, str)
        ):
            parts.append(current.index.value)
            current = current.base
        elif isinstance(current, IdentNode):
            parts.append(current.name)
            parts.reverse()
            return tuple(parts)
        else:
            return None


def _is_banned_event_chain(chain: tuple[str, ...]) -> bool:
    return (
        len(chain) >= 3
        and _is_github_ident(chain[0])
        and _is_event_ident(chain[1])
        and _parse_banned_payload(chain[2]) is not None
    )


def _is_banned_decision_chain(chain: tuple[str, ...]) -> bool:
    return (
        len(chain) == 2
        and _is_github_ident(chain[0])
        and _parse_banned_decision_attr(chain[1]) is not None
    )


def _find_banned_event_chains(node: ExprNode) -> tuple[str, ...]:
    """Return outermost banned `github.event.<payload>...` chains without duplicates."""
    found: list[str] = []

    def _visit(cur: ExprNode) -> None:
        if isinstance(cur, (PropAccessNode, IndexAccessNode)):
            chain = extract_prop_chain(cur)
            if chain is not None and _is_banned_event_chain(chain):
                found.append(".".join(chain))
                return
        if isinstance(cur, PropAccessNode):
            _visit(cur.base)
        elif isinstance(cur, IndexAccessNode):
            _visit(cur.base)
            _visit(cur.index)
        elif isinstance(cur, CallNode):
            for arg in cur.args:
                _visit(arg)
        elif isinstance(cur, UnaryOpNode):
            _visit(cur.operand)
        elif isinstance(cur, BinaryOpNode):
            _visit(cur.left)
            _visit(cur.right)

    _visit(node)
    return tuple(found)


def _find_banned_decision_predicates(node: ExprNode) -> tuple[str, ...]:
    """Return every `github.{event_name,ref,ref_name} ==/!= ...` predicate."""
    found: list[str] = []
    for sub in walk_expr(node):
        if not isinstance(sub, BinaryOpNode):
            continue
        if sub.op not in (BinaryOp.EQ, BinaryOp.NE):
            continue
        for side in (sub.left, sub.right):
            chain = extract_prop_chain(side)
            if chain is not None and _is_banned_decision_chain(chain):
                found.append(f"{'.'.join(chain)} {binary_op_wire(sub.op)} ...")
                break
    return tuple(found)


def _contains_status_override(node: ExprNode) -> bool:
    for sub in walk_expr(node):
        if (
            isinstance(sub, CallNode)
            and _parse_status_override_fn(sub.name) is not None
        ):
            return True
    return False


def _top_level_and_conjuncts(node: ExprNode) -> tuple[ExprNode, ...]:
    """Flatten left-to-right top-level `&&` conjuncts (a top-level `||` stays 1 node)."""
    if isinstance(node, BinaryOpNode) and node.op is BinaryOp.AND:
        return (
            *_top_level_and_conjuncts(node.left),
            *_top_level_and_conjuncts(node.right),
        )
    return (node,)


def _result_success_target(node: ExprNode) -> str | None:
    """If `node` is `needs.<job>.result == 'success'`, return `<job>`."""
    if not isinstance(node, BinaryOpNode) or node.op is not BinaryOp.EQ:
        return None
    for chain_side, lit_side in ((node.left, node.right), (node.right, node.left)):
        if not (
            isinstance(lit_side, LiteralNode)
            and isinstance(lit_side.value, str)
            and _is_success_literal(lit_side.value)
        ):
            continue
        chain = extract_prop_chain(chain_side)
        if (
            chain is not None
            and len(chain) == 3
            and _is_needs_ident(chain[0])
            and _is_result_ident(chain[2])
        ):
            return chain[1]
    return None


@dataclass(frozen=True)
class _NeedsPlanRef:
    planner_job: str
    output_key: str


@dataclass(frozen=True)
class _FromJsonPlanAccess:
    planner_job: str
    output_key: str
    field_chain: tuple[str, ...]
    has_empty_object_guard: bool


def _extract_needs_output_ref(node: ExprNode) -> _NeedsPlanRef | None:
    chain = extract_prop_chain(node)
    if (
        chain is not None
        and len(chain) == 4
        and _is_needs_ident(chain[0])
        and _is_outputs_ident(chain[2])
    ):
        return _NeedsPlanRef(chain[1], chain[3])
    return None


def _analyze_fromjson_call(call: CallNode) -> _FromJsonPlanAccess | None:
    if not _is_fromjson_ident(call.name) or len(call.args) != 1:
        return None
    arg = call.args[0]
    direct = _extract_needs_output_ref(arg)
    if direct is not None:
        return _FromJsonPlanAccess(direct.planner_job, direct.output_key, (), False)
    if isinstance(arg, BinaryOpNode) and arg.op is BinaryOp.OR:
        left_ref = _extract_needs_output_ref(arg.left)
        if left_ref is not None:
            has_guard = (
                isinstance(arg.right, LiteralNode)
                and isinstance(arg.right.value, str)
                and _is_empty_object_json(arg.right.value)
            )
            return _FromJsonPlanAccess(
                left_ref.planner_job, left_ref.output_key, (), has_guard
            )
    return None


def _extract_fromjson_access_chain(node: ExprNode) -> _FromJsonPlanAccess | None:
    """Extract `fromJSON(needs.<planner>.outputs.<k> [|| '{}']).<a.b>` from outermost access."""
    fields: list[str] = []
    current: ExprNode = node
    while True:
        if isinstance(current, PropAccessNode):
            fields.append(current.attr)
            current = current.base
        elif (
            isinstance(current, IndexAccessNode)
            and isinstance(current.index, LiteralNode)
            and isinstance(current.index.value, str)
        ):
            fields.append(current.index.value)
            current = current.base
        elif isinstance(current, CallNode):
            base = _analyze_fromjson_call(current)
            if base is None:
                return None
            fields.reverse()
            return _FromJsonPlanAccess(
                base.planner_job,
                base.output_key,
                tuple(fields),
                base.has_empty_object_guard,
            )
        else:
            return None


def _find_fromjson_plan_accesses(node: ExprNode) -> tuple[_FromJsonPlanAccess, ...]:
    """Find all outermost `fromJSON(needs.<job>.outputs.<key> ...)[.fields]` nodes."""
    found: list[_FromJsonPlanAccess] = []

    def _visit(cur: ExprNode) -> None:
        if isinstance(cur, (PropAccessNode, IndexAccessNode, CallNode)):
            access = _extract_fromjson_access_chain(cur)
            if access is not None:
                found.append(access)
                return
        if isinstance(cur, PropAccessNode):
            _visit(cur.base)
        elif isinstance(cur, IndexAccessNode):
            _visit(cur.base)
            _visit(cur.index)
        elif isinstance(cur, CallNode):
            for arg in cur.args:
                _visit(arg)
        elif isinstance(cur, UnaryOpNode):
            _visit(cur.operand)
        elif isinstance(cur, BinaryOpNode):
            _visit(cur.left)
            _visit(cur.right)

    _visit(node)
    return tuple(found)


def _validate_field_chain_on_schema(
    schema: PlanSchemaInfo,
    field_chain: tuple[str, ...],
) -> str | None:
    """Return an error string if `field_chain` does not exist on `schema`, else `None`."""
    current_schema = schema
    for idx, field_name in enumerate(field_chain):
        info = current_schema.field_by_name(field_name)
        if info is None:
            known = sorted(f.name for f in current_schema.fields)
            return (
                f"field {field_name!r} does not exist on "
                f"{current_schema.script_path}::{current_schema.dataclass_name} "
                f"(known fields: {known!r})"
            )
        if idx + 1 < len(field_chain):
            if info.nested_dataclass is None:
                return (
                    f"field {field_name!r} on {current_schema.dataclass_name} is not a "
                    f"nested dataclass (cannot access {field_chain[idx + 1]!r})"
                )
            next_schema = schema.nested_by_name(info.nested_dataclass)
            if next_schema is None:
                return (
                    f"nested dataclass {info.nested_dataclass!r} not found in "
                    f"{schema.script_path}"
                )
            current_schema = next_schema
    return None


@dataclass(frozen=True)
class _JobBridgeState:
    """Whether a job's `if:` overrides implicit `success()` and which planners it guards."""

    is_bridged: bool
    guaranteed_success: frozenset[str]


def _compute_job_bridge_state(job: JobAst) -> _JobBridgeState:
    if job.if_field is None:
        return _JobBridgeState(False, frozenset())
    spans = extract_expr_spans(job.if_field, bare_if=True)
    if len(spans) != 1:
        return _JobBridgeState(False, frozenset())
    try:
        node = parse_gha_expr(spans[0].source)
    except ExprParseError:
        return _JobBridgeState(False, frozenset())
    if not _contains_status_override(node):
        return _JobBridgeState(False, frozenset())
    guaranteed: set[str] = set()
    for conjunct in _top_level_and_conjuncts(node):
        target = _result_success_target(conjunct)
        if target is not None:
            guaranteed.add(target)
    return _JobBridgeState(True, frozenset(guaranteed))


@dataclass(frozen=True)
class _PlannerContext:
    bindings: Mapping[str, CiPlanBinding]
    schemas: Mapping[str, SchemaLoadResult]


def _load_workflow_planners(wf: WorkflowAst, repo_root: Path) -> _PlannerContext:
    bindings: dict[str, CiPlanBinding] = {}
    schemas: dict[str, SchemaLoadResult] = {}
    for job in wf.planner_jobs():
        binding = job.ci_plan_binding
        if binding is None:
            continue
        bindings[job.job_id] = binding
        schemas[job.job_id] = load_plan_dataclass_schema(
            repo_root, binding.script_path, binding.dataclass_name
        )
    return _PlannerContext(bindings=bindings, schemas=schemas)


def _record_violation(
    out: list[Gen043gViolation],
    item: WalkedExpr,
    code: ViolationCode,
    message: str,
) -> None:
    out.append(
        Gen043gViolation(
            workflow=item.workflow_path,
            line=item.expr_span.line,
            col=item.expr_span.col,
            job_id=item.job_id,
            slot=item.slot,
            site=item.site,
            code=code,
            expression=item.expr_span.source,
            message=message,
        )
    )


def _check_access_against_planner(
    out: list[Gen043gViolation],
    item: WalkedExpr,
    access: _FromJsonPlanAccess,
    ctx: _PlannerContext,
    *,
    require_empty_guard: bool,
) -> None:
    binding = ctx.bindings.get(access.planner_job)
    if binding is None or access.output_key != binding.output_key:
        return
    if require_empty_guard and not access.has_empty_object_guard:
        _record_violation(
            out,
            item,
            ViolationCode.UNGUARDED_FROMJSON_PLAN,
            f"unguarded fromJSON(needs.{access.planner_job}.outputs.{access.output_key}) "
            "lacks empty-string `|| '{}'` guard",
        )
    if not access.field_chain:
        return
    loaded = ctx.schemas.get(access.planner_job)
    if loaded is None or loaded.schema is None:
        err = loaded.error if loaded is not None else "missing plan schema"
        _record_violation(
            out,
            item,
            ViolationCode.INVALID_PLAN_SCHEMA,
            err or "missing plan schema",
        )
        return
    field_err = _validate_field_chain_on_schema(loaded.schema, access.field_chain)
    if field_err is not None:
        _record_violation(out, item, ViolationCode.UNKNOWN_PLAN_FIELD, field_err)


def _check_fromjson_in_if(
    out: list[Gen043gViolation],
    item: WalkedExpr,
    node: ExprNode,
    ctx: _PlannerContext,
    bridge: _JobBridgeState,
) -> None:
    is_expr_bridged = (
        _contains_status_override(node)
        if item.slot is ConsumerSlot.JOB_IF
        else bridge.is_bridged
    )
    guaranteed: set[str] = (
        set(bridge.guaranteed_success) if item.slot is ConsumerSlot.STEP_IF else set()
    )
    for conjunct in _top_level_and_conjuncts(node):
        for access in _find_fromjson_plan_accesses(conjunct):
            needs_guard = is_expr_bridged and access.planner_job not in guaranteed
            _check_access_against_planner(
                out, item, access, ctx, require_empty_guard=needs_guard
            )
        target = _result_success_target(conjunct)
        if target is not None:
            guaranteed.add(target)


def _check_fromjson_in_expr(
    out: list[Gen043gViolation],
    item: WalkedExpr,
    node: ExprNode,
    ctx: _PlannerContext,
    bridge: _JobBridgeState,
) -> None:
    if item.slot in (ConsumerSlot.JOB_IF, ConsumerSlot.STEP_IF):
        _check_fromjson_in_if(out, item, node, ctx, bridge)
        return
    for access in _find_fromjson_plan_accesses(node):
        needs_guard = item.slot is ConsumerSlot.JOB_OUTPUTS or (
            bridge.is_bridged and access.planner_job not in bridge.guaranteed_success
        )
        _check_access_against_planner(
            out, item, access, ctx, require_empty_guard=needs_guard
        )


def _check_walked_expr(
    out: list[Gen043gViolation],
    item: WalkedExpr,
    ctx: _PlannerContext,
    bridge: _JobBridgeState,
    *,
    enforce_raw_event_bans: bool,
) -> None:
    if item.expr is None:
        _record_violation(
            out,
            item,
            ViolationCode.EXPR_PARSE_ERROR,
            f"failed to parse GHA expression: {item.parse_error}",
        )
        return
    if enforce_raw_event_bans:
        for chain in _find_banned_event_chains(item.expr):
            _record_violation(
                out,
                item,
                ViolationCode.RAW_EVENT_PAYLOAD,
                f"raw single-event payload reference `{chain}` is forbidden in "
                "downstream jobs of `# ci-plan:` workflows; compute it in the Stage-1 planner",
            )
        for pred in _find_banned_decision_predicates(item.expr):
            _record_violation(
                out,
                item,
                ViolationCode.RAW_EVENT_PREDICATE,
                f"raw event/ref decision predicate `{pred}` is forbidden in "
                "downstream jobs of `# ci-plan:` workflows; compute a typed boolean on `*Plan`",
            )
    _check_fromjson_in_expr(out, item, item.expr, ctx, bridge)


def check_gen043g_workflow(
    wf: WorkflowAst,
    *,
    repo_root: Path = REPO_ROOT,
) -> tuple[Gen043gViolation, ...]:
    """Enforce `GEN-043g` (`EXPR-009`) on one parsed `WorkflowAst` (zero baseline)."""
    if not wf.planner_jobs():
        return ()
    ctx = _load_workflow_planners(wf, repo_root)
    downstream_ids = frozenset(job.job_id for job in wf.downstream_jobs())
    planner_ids = frozenset(job.job_id for job in wf.planner_jobs())
    violations: list[Gen043gViolation] = []

    for job in wf.jobs:
        is_downstream = job.job_id in downstream_ids
        is_planner = job.job_id in planner_ids
        if not is_downstream and not is_planner:
            continue
        bridge = _compute_job_bridge_state(job)
        for item in _walk_job_exprs(wf.path, job):
            _check_walked_expr(
                violations,
                item,
                ctx,
                bridge,
                enforce_raw_event_bans=is_downstream,
            )
    return tuple(violations)


def check_gen043g_workflows_dir(
    workflows_dir: Path = DEFAULT_WORKFLOWS_DIR,
    *,
    repo_root: Path | None = None,
) -> Gen043gReport:
    """Run `GEN-043g` (`EXPR-009`) across every `*.yml`/`*.yaml` file in `workflows_dir`."""
    if not workflows_dir.is_dir():
        return Gen043gReport(False, str(workflows_dir), ())
    resolved_root = repo_root or workflows_dir.parents[1]
    violations: list[Gen043gViolation] = []
    wf_paths = sorted(
        p
        for p in workflows_dir.iterdir()
        if p.is_file() and p.suffix in (".yml", ".yaml")
    )
    for wf_path in wf_paths:
        wf = parse_workflow_file(wf_path)
        violations.extend(check_gen043g_workflow(wf, repo_root=resolved_root))
    return Gen043gReport(
        in_sync=not violations,
        path=str(workflows_dir),
        violations=tuple(violations),
    )


class _CliArgs(NamedTuple):
    check_all: bool
    workflows_dir: Path
    repo_root: Path | None


def _parse_cli_args(
    parser: argparse.ArgumentParser, argv: list[str] | None
) -> _CliArgs:
    raw = parser.parse_args(argv)
    if (
        not isinstance(raw.check_all, bool)
        or not isinstance(raw.workflows_dir, Path)
        or not isinstance(raw.repo_root, Path | None)
    ):
        raise ValueError("Invalid parsed command-line arguments")
    return _CliArgs(
        check_all=raw.check_all,
        workflows_dir=raw.workflows_dir,
        repo_root=raw.repo_root,
    )


def main(argv: list[str] | None = None) -> int:
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument(
        "--check-all",
        action="store_true",
        default=True,
        help="verify GEN-043g (EXPR-009) across all # ci-plan: workflows",
    )
    parser.add_argument(
        "--workflows-dir",
        type=Path,
        default=DEFAULT_WORKFLOWS_DIR,
        help="directory containing GitHub Actions workflow files",
    )
    parser.add_argument(
        "--repo-root",
        type=Path,
        default=None,
        help="repository root used to resolve # ci-plan: script paths",
    )
    args = _parse_cli_args(parser, argv)
    report = check_gen043g_workflows_dir(args.workflows_dir, repo_root=args.repo_root)
    from gha_event_guard import check_tree

    event_errors = check_tree(args.repo_root or args.workflows_dir.parents[1])
    for error in event_errors:
        print(error.format_line())
    if event_errors:
        print(f"error: EXPR-010 failed with {len(event_errors)} decision(s)")
    if not report.in_sync:
        print(
            f"error: GEN-043g (EXPR-009) failed with {len(report.violations)} "
            f"violation(s) in {report.path}:"
        )
        for violation in report.violations:
            print(f"  - {violation.format_line()}")
        return 1
    if event_errors:
        return 1
    print(
        f"gha_workflow_ast: GEN-043g (EXPR-009, EXPR-010) clean in {report.path} (0 violations)."
    )
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
