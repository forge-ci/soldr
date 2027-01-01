"""Provider decision rule for the Soldr workflow AST walker.

Inspect executable expressions in every YAML scalar, including metadata, reusable
jobs and composite actions. Passing event data to a typed adapter is allowed.
Shell syntax around an interpolation is outside the Actions expression AST.
"""

# pyright: strict

from __future__ import annotations

import asyncio
import os
import re
import sys
from collections.abc import Iterator
from dataclasses import dataclass
from enum import Enum
from pathlib import Path

import yaml

_SCRIPTS_DIR = Path(__file__).resolve().parent
_REPO_ROOT = _SCRIPTS_DIR.parents[1]
for _p in (_REPO_ROOT / "src", _REPO_ROOT / "ci", _SCRIPTS_DIR):
    if str(_p) not in sys.path:
        sys.path.insert(0, str(_p))  # pyright: ignore[reportSysPathMutation]

import gha_workflow_ast as gha  # noqa: E402
from _tools import (  # noqa: E402
    AsyncGitClient,
    AsyncGitError,
    LsFilesScope,
    RepoRelPath,
)

# A closed registry of provider inputs, including GitLab merge request forms.
_SOURCES = frozenset(
    {
        "github.event_name",
        "github.event.action",
        "github.event.pull_request.state",
        "github.event.issue.state",
        "github.event.review.state",
        "github.event.deployment_status.state",
        "github.event.check_run.status",
        "github.event.check_run.conclusion",
        "github.event.check_suite.status",
        "github.event.check_suite.conclusion",
        "github.event.workflow_run.status",
        "github.event.workflow_run.conclusion",
        "github.event.workflow_job.status",
        "github.event.workflow_job.conclusion",
        "ci_job_status",
        "ci_merge_request_action",
        "ci_merge_request_state",
        "github.event.workflow_run.event",
        "github.event.workflow_job.event",
        "github.actions",
        "github.server_url",
        "github_server_url",
        "github_event_name",
        "github_actions",
        "gitlab_ci",
        "ci_pipeline_source",
        "ci_merge_request_event_type",
        "ci_provider",
        "ci_server_name",
    }
)
_EVENT = re.compile(
    r"\b(?:github\.event_name|github\.event\.workflow_run\.event|github_event_name|"
    r"ci_pipeline_source|ci_merge_request_event_type|github_actions|gitlab_ci|"
    r"ci_provider|ci_server_name|event_name)\b",
    re.IGNORECASE,
)
_TEST = re.compile(
    r"==|!=|=~|\s=\s|\b(?:case|switch|if|elif|test|unless|match)\b|\[\[?|"
    r"-(?:eq|ne|match|like)\b",
    re.IGNORECASE,
)
_VALUE = re.compile(
    r"""['"](?:pull_request(?:_target)?|merge_group|workflow_dispatch|workflow_run|"""
    r"""schedule|push|merge_request_event|external_pull_request_event|github|gitlab)['"]""",
    re.IGNORECASE,
)


class _FieldKind(Enum):
    CONDITION = "if"
    COMMAND = "run"
    SCRIPT = "script"
    BEFORE = "before_script"
    AFTER = "after_script"
    DATA = ""


def _field_kind(field: gha.ScalarField) -> _FieldKind:
    try:
        return _FieldKind(field.key.casefold())
    except ValueError:
        return _FieldKind.DATA


@dataclass(frozen=True)
class EventFinding:
    path: Path
    line: int
    text: str

    def format_line(self) -> str:
        return (
            f"EXPR-010 {self.path}:{self.line}: raw CI provider/event decision. "
            f"Read a typed plan instead: {self.text.strip()}"
        )


def _scalars(
    node: yaml.Node, key: str = "", ancestors: frozenset[int] = frozenset()
) -> Iterator[gha.ScalarField]:
    if id(node) in ancestors:
        raise ValueError("recursive YAML alias")
    visited = ancestors | {id(node)}
    if isinstance(node, yaml.MappingNode):
        for name, child in node.value:
            yield from _scalars(child, str(name.value), visited)
    elif isinstance(node, yaml.SequenceNode):
        for child in node.value:
            yield from _scalars(child, key, visited)
    elif isinstance(node, yaml.ScalarNode):
        pos = gha.SourceSpan(node.start_mark.line + 1, node.start_mark.column + 1)
        yield gha.ScalarField(key, str(node.value), pos, pos, node.style)


def _source(node: gha.ExprNode, aliases: set[str]) -> bool:
    path = gha.extract_prop_chain(node)
    if not path:
        return False
    name = ".".join(path).casefold()
    return name in _SOURCES or name.removeprefix("env.") in aliases


def _script_decision(text: str, aliases: set[str]) -> bool:
    line = text.strip()
    if not line or line.startswith("#"):
        return False
    if line.startswith(("echo ", "printf ", "Write-Host ")) and not re.search(
        r"&&|[;|]|\$\(", line
    ):
        return False
    if not _TEST.search(line):
        return False
    return bool(
        _EVENT.search(line)
        or _VALUE.search(line)
        or any(token.casefold() in aliases for token in re.findall(r"\w+", line))
    )


def _fields(path: Path) -> list[gha.ScalarField]:
    # Use the typed SafeLoader API and preserve multi-document scanning.
    loader = yaml.SafeLoader(path.read_text(encoding="utf-8"))
    fields: list[gha.ScalarField] = []
    try:
        while loader.check_node():
            doc = loader.get_node()
            if doc is not None:
                fields.extend(_scalars(doc))
    finally:
        loader.dispose()
    return fields


@dataclass(frozen=True)
class _DecisionExpression:
    field: gha.ScalarField
    span: gha.ExprSpan
    expr: gha.ExprNode


def _check_expressions(
    path: Path,
    fields: list[gha.ScalarField],
    findings: dict[int, EventFinding],
) -> set[str]:
    aliases = set(_SOURCES)
    expressions: list[_DecisionExpression] = []
    for field in fields:
        for span in gha.extract_expr_spans(
            field, bare_if=_field_kind(field) is _FieldKind.CONDITION
        ):
            try:
                expr = gha.parse_gha_expr(span.source)
            except gha.ExprParseError:
                if _EVENT.search(span.source):
                    findings[span.line] = EventFinding(path, span.line, span.source)
                continue
            if _source(expr, aliases) and _field_kind(field) is _FieldKind.DATA:
                aliases.add(field.key.casefold())
            expressions.append(_DecisionExpression(field, span, expr))
    for decision in expressions:
        field = decision.field
        span = decision.span
        expr = decision.expr
        if _source(expr, aliases) and _field_kind(field) is not _FieldKind.CONDITION:
            continue
        if any(_source(node, aliases) for node in gha.walk_expr(expr)):
            findings[span.line] = EventFinding(path, span.line, span.source)
    return aliases


def scan_file(path: Path) -> tuple[EventFinding, ...]:
    fields = _fields(path)
    findings: dict[int, EventFinding] = {}
    aliases = _check_expressions(path, fields, findings)
    for field in fields:
        if _field_kind(field) is not _FieldKind.DATA:
            _check_script(path, field, aliases, findings)
    return tuple(findings[i] for i in sorted(findings))


def _mark_interpolations(field: gha.ScalarField, aliases: set[str]) -> str:
    """Recognize raw source operands even when shell syntax owns the test."""
    text = field.value
    for span in gha.extract_expr_spans(field):
        try:
            expr = gha.parse_gha_expr(span.source)
        except gha.ExprParseError:
            continue
        if _source(expr, aliases):
            # Preserve physical line numbers for folded or multiline operands.
            marker = "GITHUB_EVENT_NAME" + "\n" * span.source.count("\n")
            text = text.replace(span.source, marker)
    return text


def _check_script(
    path: Path,
    field: gha.ScalarField,
    sources: set[str],
    findings: dict[int, EventFinding],
) -> None:
    aliases = sources.copy()
    offset = 0
    script = _mark_interpolations(field, aliases)
    for line in script.splitlines(keepends=True):
        assignment = re.match(r"\s*(?:export\s+)?(\w+)=([^;]+)", line)
        if (
            assignment
            and not assignment.group(2).startswith("(")
            and any(
                token.casefold() in aliases
                for token in re.findall(r"\w+", assignment.group(2))
            )
        ):
            aliases.add(assignment.group(1).casefold())
        if _script_decision(line, aliases):
            number = field.line_at_offset(0) + offset
            findings[number] = EventFinding(path, number, line)
        offset += 1


# A repo-local CARGO_HOME keeps downloaded crates here (see .gitignore).
_CARGO_CACHES = (".cargo/registry", ".cargo/git")


def _has_no_tracked_file(root: Path, relative: str) -> bool:
    """Whether git confirms it tracks nothing there; an error means no."""
    try:
        tracked = asyncio.run(
            AsyncGitClient(root).ls_files(
                LsFilesScope.TRACKED, pathspec=RepoRelPath(relative)
            )
        )
    except (AsyncGitError, OSError):
        return False
    return not tracked


def _untracked_cargo_caches(root: Path) -> frozenset[Path]:
    return frozenset(
        root / relative
        for relative in _CARGO_CACHES
        if (root / relative).is_dir() and _has_no_tracked_file(root, relative)
    )


def check_tree(root: Path) -> list[EventFinding]:
    """Include nested actions, reusable workflows and GitLab includes anywhere."""
    findings: list[EventFinding] = []
    cargo_caches = _untracked_cargo_caches(root)
    for current, dirs, files in os.walk(root):
        # Generated outputs and third-party source trees are not owned workflows.
        dirs[:] = sorted(
            set(dirs) - {".git", ".venv", "_vender", "target", "node_modules"}
        )
        if cargo_caches:
            dirs[:] = [
                name for name in dirs if Path(current) / name not in cargo_caches
            ]
        for name in sorted(files):
            path = Path(current) / name
            if path.suffix in (".yml", ".yaml") and not path.is_symlink():
                findings.extend(scan_file(path))
    return findings
