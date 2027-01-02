#!/usr/bin/env python3
"""Guard `base.sha` / `default_branch` workflow checkouts against CLI flag skew.

Workflow YAML executes from PR HEAD, while several security-sensitive jobs
(`ci-mode`, `path-selection`, `full-coverage`, `ci-summary`, `cache-janitor`,
`cache-budget`, `closed-pr-cleanup`) check out scripts from
`github.event.pull_request.base.sha` or `github.event.repository.default_branch`.

If a PR updates a workflow to pass a new `--flag` (or subcommand, or new
script) to one of those `base.sha` checkouts without landing the script change
first or guarding it with a `--help` feature probe, CI fails with
`unrecognized arguments` when the PR runs against `base.sha`.

This stdlib-only guard verifies:
1. Every repo Python script invoked from a `base.sha`/`default_branch` checkout
   exists in HEAD, is listed in `sparse-checkout:` when present, and declares
   every `--flag` (and subcommand) passed by the workflow in its `argparse`
   definitions.
2. When a git base ref is available (`--base-ref`, default `origin/main`) and
   the invocation is not guarded by a `--help` feature probe, the base commit's
   copy of the script also exists and declares every passed `--flag` /
   subcommand.

Usage:
    check_base_sha_script_compat.py [--repo-root DIR] [--base-ref REF] [--no-base]
"""

# pyright: strict, reportUnnecessaryComparison=error, reportUnnecessaryContains=error, reportMatchNotExhaustive=error

from __future__ import annotations

import argparse
import ast
import asyncio
import re
import shlex
import sys
from collections.abc import Sequence
from dataclasses import dataclass, field
from enum import Enum
from pathlib import Path
from typing import NamedTuple

_REPO_ROOT = Path(__file__).resolve().parents[2]
for _p in (_REPO_ROOT / "src", _REPO_ROOT / "ci"):
    if str(_p) not in sys.path:
        sys.path.insert(0, str(_p))
from _tools import (  # noqa: E402  # pylint: disable=wrong-import-position
    AsyncGitClient,
    AsyncGitError,
    RepoRelPath,
    Revision,
)

REPO_SCRIPT_PREFIXES = (".github/scripts/", "ci/", "scripts/", "tools/")
_CHECKOUT_USES_RE = re.compile(r"^actions/checkout@")
_ARRAY_ASSIGN_RE = re.compile(
    r"^\s*([A-Za-z_][A-Za-z0-9_]*)\s*(\+?=)\s*\(([^)]*)\)\s*$"
)
_ARRAY_EXPAND_RE = re.compile(r'"?\$\{([A-Za-z_][A-Za-z0-9_]*)\[@\]\}"?')
_PYTHON_BIN_RE = re.compile(r"^python(?:3(?:\.\d+)?)?$")
_BLOCK_SCALAR_RE = re.compile(r"^([|>])([-+])?\d*\s*(?:#.*)?$")
# Single quotes: an expression literal. Double quotes: a value in a JSON table.
_SELECTOR_SCRIPT_RE = re.compile(
    r"""['"](\.ci-selector/\.github/scripts/[\w.-]+\.py)['"]"""
)
_ENV_ASSIGN_RE = re.compile(r"^[A-Za-z_][A-Za-z0-9_]*=")
_SHELL_SEPS = frozenset({";", "&&", "||", "|", "&"})


class CheckoutRefKind(Enum):
    """Classification of a workflow `actions/checkout` ref expression."""

    BASE_SHA = "base.sha"
    DEFAULT_BRANCH = "default_branch"
    OTHER = "other"


class ViolationKind(Enum):
    """Categories of `base.sha` / `default_branch` CLI compatibility errors."""

    MISSING_SCRIPT = "missing_script"
    MISSING_SPARSE = "missing_sparse"
    UNKNOWN_SUBCOMMAND = "unknown_subcommand"
    UNKNOWN_FLAG = "unknown_flag"
    BASE_MISSING_SCRIPT = "base_missing_script"
    BASE_SKEW_SUBCOMMAND = "base_skew_subcommand"
    BASE_SKEW_FLAG = "base_skew_flag"


# stringly: edge
def _ref_kind_wire(kind: CheckoutRefKind) -> str:
    return kind.value


@dataclass(frozen=True)
class BaseCheckout:
    """One `actions/checkout` targeting `base.sha` or `default_branch`."""

    path_prefix: str
    ref_kind: CheckoutRefKind
    sparse_paths: frozenset[str] | None
    line: int


@dataclass(frozen=True)
class ScriptInvocation:
    """One repo Python script invocation under a `base.sha`/`default_branch` job."""

    workflow: str
    job: str
    line: int
    script_rel: str
    subcommand: str | None
    flags: tuple[str, ...]
    feature_probed: bool
    ref_kind: CheckoutRefKind
    checkout_sparse: frozenset[str] | None


@dataclass(frozen=True)
class SubcommandFlags:
    """One `argparse` subparser name and its declared CLI flags."""

    name: str
    flags: frozenset[str]


@dataclass(frozen=True)
class ScriptCliSpec:
    """Extracted top-level flags and subparsers from a Python script's AST."""

    top_flags: frozenset[str]
    subcommands: tuple[SubcommandFlags, ...]

    def subcommand_names(self) -> frozenset[str]:
        return frozenset(sub.name for sub in self.subcommands)

    def flags_for(self, subcommand: str | None) -> frozenset[str]:
        if subcommand is None:
            return self.top_flags
        for sub in self.subcommands:
            if sub.name == subcommand:
                return self.top_flags | sub.flags
        return self.top_flags


@dataclass(frozen=True)
class Violation:
    """A single workflow/script compatibility violation."""

    workflow: str
    job: str
    line: int
    script_rel: str
    violation: ViolationKind
    detail: str

    def format_line(self) -> str:
        return (
            f"{self.workflow}:{self.line} ({self.job} -> {self.script_rel}): "
            f"{self.detail}"
        )


@dataclass(frozen=True)
class _RawStep:
    start_line: int
    uses: str | None
    with_ref: str | None
    with_path: str | None
    with_sparse: frozenset[str] | None
    run_text: str | None
    run_line: int


def _indent_of(line: str) -> int:
    return len(line) - len(line.lstrip(" "))


def _strip_quotes(raw: str) -> str:
    text = raw.strip()
    if len(text) >= 2 and text[0] == text[-1] and text[0] in ("'", '"'):
        return text[1:-1]
    return text


@dataclass(frozen=True)
class _BlockScalar:
    text: str
    next_idx: int


@dataclass(frozen=True)
class _WithMapping:
    ref: str | None
    path: str | None
    sparse: frozenset[str] | None
    next_idx: int


@dataclass(frozen=True)
class _ParsedStep:
    step: _RawStep
    next_idx: int


@dataclass(frozen=True)
class _ParsedSteps:
    steps: tuple[_RawStep, ...]
    next_idx: int


@dataclass(frozen=True)
class _JobSteps:
    job_id: str
    steps: tuple[_RawStep, ...]


@dataclass(frozen=True)
class _BashArrayEntry:
    name: str
    items: tuple[str, ...]


@dataclass(frozen=True)
class _BashArrays:
    entries: tuple[_BashArrayEntry, ...]

    def lookup(self, name: str) -> tuple[str, ...] | None:
        for entry in self.entries:
            if entry.name == name:
                return entry.items
        return None


@dataclass(frozen=True)
class _PythonScriptCall:
    script: str
    args: tuple[str, ...]


@dataclass(frozen=True)
class _MatchedCheckout:
    script_rel: str
    checkout: BaseCheckout


@dataclass(frozen=True)
class _ParsedCallArgs:
    subcommand: str | None
    flags: tuple[str, ...]


@dataclass(frozen=True)
class _VarSubBinding:
    var_name: str
    subcommands: tuple[str, ...]


@dataclass(frozen=True)
class _SubparserBindings:
    var_bindings: tuple[_VarSubBinding, ...]
    subcommand_names: tuple[str, ...]


def _read_block_scalar(
    lines: Sequence[str], start_idx: int, parent_indent: int, style: str
) -> _BlockScalar:
    """Consume an indented YAML block scalar (`|` or `>`)."""
    collected: list[str] = []
    block_indent: int | None = None
    idx = start_idx
    while idx < len(lines):
        raw = lines[idx]
        if not raw.strip():
            collected.append("")
            idx += 1
            continue
        cur_indent = _indent_of(raw)
        if cur_indent <= parent_indent:
            break
        if block_indent is None:
            block_indent = cur_indent
        collected.append(raw[min(block_indent, len(raw)) :])
        idx += 1
    while collected and collected[-1] == "":
        collected.pop()
    if style == ">":
        return _BlockScalar(
            text=" ".join(part.strip() for part in collected if part.strip()),
            next_idx=idx,
        )
    return _BlockScalar(text="\n".join(collected), next_idx=idx)


# stringly: edge
def _parse_with_mapping(
    lines: Sequence[str], start_idx: int, with_indent: int
) -> _WithMapping:
    with_ref: str | None = None
    with_path: str | None = None
    with_sparse: frozenset[str] | None = None
    idx = start_idx
    while idx < len(lines):
        raw = lines[idx]
        stripped = raw.strip()
        if not stripped or stripped.startswith("#"):
            idx += 1
            continue
        indent = _indent_of(raw)
        if indent <= with_indent:
            break
        key, sep, rest = stripped.partition(":")
        if not sep:
            idx += 1
            continue
        val = rest.strip()
        block = _BLOCK_SCALAR_RE.match(val)
        if block is not None:
            scalar = _read_block_scalar(lines, idx + 1, indent, block.group(1))
            text, idx = scalar.text, scalar.next_idx
        else:
            text = _strip_quotes(val)
            idx += 1
        if key == "ref":
            with_ref = text
        elif key == "path":
            with_path = text.strip().strip("/")
        elif key == "sparse-checkout":
            entries = {
                entry.strip().removeprefix("./")
                for entry in text.splitlines()
                if entry.strip() and not entry.strip().startswith("#")
            }
            with_sparse = frozenset(entries)
    return _WithMapping(ref=with_ref, path=with_path, sparse=with_sparse, next_idx=idx)


@dataclass(frozen=True)
class _ScriptBinding:
    name: str
    path: str


@dataclass
class _StepAccumulator:
    start_line: int
    uses: str | None = None
    with_ref: str | None = None
    with_path: str | None = None
    with_sparse: frozenset[str] | None = None
    run_text: str | None = None
    run_line: int = 1
    script_env: list[_ScriptBinding] = field(default_factory=list)


def _script_env(
    lines: Sequence[str], idx: int, indent: int, acc: _StepAccumulator
) -> int:
    """Resolve the reviewed alternatives of typed script paths, never arbitrary shell."""
    while idx < len(lines):
        line = lines[idx]
        if line.strip() and _indent_of(line) <= indent:
            break
        idx += 1
        key, sep, value = line.strip().partition(":")
        if not sep or not key.isidentifier():
            continue
        expr = _strip_quotes(value.strip())
        if re.fullmatch(
            r"\$\{\{\s*fromJSON\(steps\.[\w-]+\.outputs\.event\)\.script_dir\s*\}\}",
            expr,
        ):
            # ci_event.plan chooses this directory on a reviewed PR or dispatch.
            acc.script_env.append(_ScriptBinding(key, ".ci-selector/.github/scripts"))
        elif path := _SELECTOR_SCRIPT_RE.search(expr):
            acc.script_env.append(_ScriptBinding(key, path.group(1)))
    return idx


def _reviewed_run(acc: _StepAccumulator) -> str | None:
    script = acc.run_text
    if script is None:
        return None
    for binding in acc.script_env:
        key, path = binding.name, binding.path
        script = re.sub(rf"\$(?:\{{{key}\}}|{key}\b)", path, script)
    return script


# stringly: edge
def _consume_step_field(
    lines: Sequence[str],
    idx: int,
    key_indent: int,
    content: str,
    acc: _StepAccumulator,
) -> int:
    key, sep, rest = content.partition(":")
    if not sep:
        return idx + 1
    val = rest.strip()
    if key == "uses":
        acc.uses = _strip_quotes(val.split("#", 1)[0].strip())
        return idx + 1
    if key == "env" and not val:
        return _script_env(lines, idx + 1, key_indent, acc)
    if key == "with" and not val:
        mapping = _parse_with_mapping(lines, idx + 1, key_indent)
        acc.with_ref = mapping.ref
        acc.with_path = mapping.path
        acc.with_sparse = mapping.sparse
        return mapping.next_idx
    if key == "run":
        acc.run_line = idx + 1
        block = _BLOCK_SCALAR_RE.match(val)
        if block is not None:
            scalar = _read_block_scalar(lines, idx + 1, key_indent, block.group(1))
            acc.run_text = scalar.text
            return scalar.next_idx
        acc.run_text = _strip_quotes(val)
        return idx + 1
    return idx + 1


def _parse_step_block(
    lines: Sequence[str], start_idx: int, step_indent: int
) -> _ParsedStep:
    acc = _StepAccumulator(start_line=start_idx + 1, run_line=start_idx + 1)
    idx = start_idx
    first = True
    while idx < len(lines):
        raw = lines[idx]
        stripped = raw.strip()
        if not stripped or stripped.startswith("#"):
            idx += 1
            continue
        indent = _indent_of(raw)
        if not first and (
            indent < step_indent or (indent == step_indent and stripped.startswith("-"))
        ):
            break
        if first and stripped.startswith("-"):
            content, key_indent = stripped[1:].lstrip(" "), indent + 2
        else:
            content, key_indent = stripped, indent
        first = False
        idx = _consume_step_field(lines, idx, key_indent, content, acc)
    return _ParsedStep(
        step=_RawStep(
            start_line=acc.start_line,
            uses=acc.uses,
            with_ref=acc.with_ref,
            with_path=acc.with_path,
            with_sparse=acc.with_sparse,
            run_text=_reviewed_run(acc),
            run_line=acc.run_line,
        ),
        next_idx=idx,
    )


def _consume_steps_section(
    lines: Sequence[str], start_idx: int, steps_indent: int
) -> _ParsedSteps:
    steps: list[_RawStep] = []
    idx = start_idx
    while idx < len(lines):
        s_raw = lines[idx]
        s_strip = s_raw.strip()
        if not s_strip or s_strip.startswith("#"):
            idx += 1
            continue
        s_indent = _indent_of(s_raw)
        if s_indent <= steps_indent:
            break
        if s_strip.startswith("-"):
            parsed = _parse_step_block(lines, idx, s_indent)
            steps.append(parsed.step)
            idx = parsed.next_idx
        else:
            idx += 1
    return _ParsedSteps(steps=tuple(steps), next_idx=idx)


# stringly: edge
def _find_jobs_line(lines: Sequence[str]) -> int | None:
    for i, raw in enumerate(lines):
        if raw.rstrip() == "jobs:":
            return i
    return None


# stringly: edge
def _iter_job_steps(lines: Sequence[str]) -> list[_JobSteps]:
    """Extract jobs and their steps from a GitHub Actions workflow file."""
    jobs_idx = _find_jobs_line(lines)
    if jobs_idx is None:
        return []

    results: list[_JobSteps] = []
    idx = jobs_idx + 1
    current_job: str | None = None
    current_steps: list[_RawStep] = []
    job_indent: int | None = None

    while idx < len(lines):
        raw = lines[idx]
        stripped = raw.strip()
        if not stripped or stripped.startswith("#"):
            idx += 1
            continue
        indent = _indent_of(raw)
        if indent == 0:
            break
        if job_indent is None:
            job_indent = indent
        if (
            indent == job_indent
            and stripped.endswith(":")
            and not stripped.startswith("-")
        ):
            if current_job is not None:
                results.append(
                    _JobSteps(job_id=current_job, steps=tuple(current_steps))
                )
            current_job, current_steps = stripped[:-1].strip(), []
            idx += 1
        elif (
            current_job is not None
            and indent == job_indent + 2
            and stripped == "steps:"
        ):
            parsed_steps = _consume_steps_section(lines, idx + 1, indent)
            current_steps.extend(parsed_steps.steps)
            idx = parsed_steps.next_idx
        else:
            idx += 1

    if current_job is not None:
        results.append(_JobSteps(job_id=current_job, steps=tuple(current_steps)))
    return results


# stringly: edge
def _classify_checkout_ref(ref_expr: str | None) -> CheckoutRefKind:
    if not ref_expr:
        return CheckoutRefKind.OTHER
    if "base.sha" in ref_expr or "trusted_script_ref" in ref_expr:
        return CheckoutRefKind.BASE_SHA
    if "default_branch" in ref_expr:
        return CheckoutRefKind.DEFAULT_BRANCH
    return CheckoutRefKind.OTHER


def _join_shell_continuations(run_text: str) -> list[str]:
    out: list[str] = []
    buf = ""
    for line in run_text.splitlines():
        stripped = line.rstrip()
        if stripped.endswith("\\"):
            buf += stripped[:-1] + " "
            continue
        out.append(buf + line)
        buf = ""
    if buf:
        out.append(buf)
    return out


def _strip_shell_comment(line: str) -> str:
    match = re.search(r"(^|\s)#", line)
    return line[: match.start()] if match else line


def _split_shell_commands(line: str) -> list[list[str]]:
    cleaned = _strip_shell_comment(line)
    if not cleaned.strip():
        return []
    lexer = shlex.shlex(cleaned, posix=True, punctuation_chars=";&|")
    lexer.whitespace_split = True
    groups: list[list[str]] = [[]]
    try:
        for tok in lexer:
            if tok in _SHELL_SEPS or (tok and set(tok) <= set(";&|")):
                groups.append([])
            else:
                groups[-1].append(tok)
    except ValueError:
        return []
    return [group for group in groups if group]


def _collect_bash_arrays(lines: Sequence[str]) -> _BashArrays:
    """Collect literal flags assigned to bash arrays like `args=(--a --b)`."""
    arrays: dict[str, list[str]] = {}
    for line in lines:
        cleaned = _strip_shell_comment(line)
        for match in re.finditer(
            r"\b([A-Za-z_][A-Za-z0-9_]*)\s*(\+?=)\s*\(([^)]*)\)", cleaned
        ):
            name, op, body = match.group(1), match.group(2), match.group(3)
            try:
                items = shlex.split(body)
            except ValueError:
                continue
            if op == "+=":
                arrays.setdefault(name, []).extend(items)
            else:
                arrays[name] = list(items)
    return _BashArrays(
        entries=tuple(
            _BashArrayEntry(name=name, items=tuple(vals))
            for name, vals in arrays.items()
        )
    )


def _expand_array_tokens(tokens: Sequence[str], arrays: _BashArrays) -> list[str]:
    expanded: list[str] = []
    for tok in tokens:
        match = _ARRAY_EXPAND_RE.fullmatch(tok)
        if match is not None:
            found = arrays.lookup(match.group(1))
            if found is not None:
                expanded.extend(found)
                continue
        expanded.append(tok)
    return expanded


# stringly: edge
def _extract_python_script_call(tokens: Sequence[str]) -> _PythonScriptCall | None:
    """Return script path and remaining args if `tokens` runs a Python script."""
    idx = 0
    while idx < len(tokens) and (
        tokens[idx] in ("if", "then", "else", "elif", "!", "exec", "env")
        or _ENV_ASSIGN_RE.match(tokens[idx])
    ):
        idx += 1
    if idx >= len(tokens):
        return None
    # Handle `uv run ... python <script> ...` as well as direct `python3 <script>`.
    head = Path(tokens[idx]).name
    if head == "uv":
        for j in range(idx + 1, len(tokens) - 1):
            if _PYTHON_BIN_RE.match(Path(tokens[j]).name):
                call = _python_script_args(tokens, j)
                if call is not None:
                    return call
        return None
    return _python_script_args(tokens, idx) if _PYTHON_BIN_RE.match(head) else None


def _python_script_args(tokens: Sequence[str], idx: int) -> _PythonScriptCall | None:
    """Read a script argument after the interpreter and optional isolated flag."""
    if idx + 1 < len(tokens) and tokens[idx + 1] == "-I":
        idx += 1
    if idx + 1 >= len(tokens):
        return None
    script = tokens[idx + 1]
    if not script.endswith(".py") or script.startswith("-"):
        return None
    return _PythonScriptCall(script=script, args=tuple(tokens[idx + 2 :]))


def _match_base_checkout(
    script_path: str, checkouts: dict[str, BaseCheckout]
) -> _MatchedCheckout | None:
    norm = script_path.removeprefix("./")
    # Longest path prefix wins (e.g. `.ci-selector/` over repo root `""`).
    for prefix in sorted(checkouts, key=len, reverse=True):
        if prefix:
            expected = prefix + "/"
            if norm.startswith(expected):
                rel = norm[len(expected) :]
                if rel.startswith(REPO_SCRIPT_PREFIXES):
                    return _MatchedCheckout(script_rel=rel, checkout=checkouts[prefix])
        elif norm.startswith(REPO_SCRIPT_PREFIXES):
            return _MatchedCheckout(script_rel=norm, checkout=checkouts[prefix])
    return None


def _parse_call_args(args: Sequence[str]) -> _ParsedCallArgs:
    subcommand: str | None = None
    flags: list[str] = []
    seen_flag = False
    for tok in args:
        if tok == "--":
            break
        if tok in ("-h", "--help"):
            continue
        if tok.startswith("--"):
            seen_flag = True
            flag = tok.split("=", 1)[0]
            if flag not in flags:
                flags.append(flag)
        elif tok.startswith("-"):
            seen_flag = True
        elif not seen_flag and subcommand is None and not tok.startswith("$"):
            if re.fullmatch(r"[a-z][a-z0-9_-]*", tok):
                subcommand = tok
    return _ParsedCallArgs(subcommand=subcommand, flags=tuple(flags))


def _find_feature_probed_scripts(lines: Sequence[str]) -> set[str]:
    """Identify script paths guarded by `if ... <script> ... --help` in a `run:` block."""
    probed: set[str] = set()
    for line in lines:
        for cmd in _split_shell_commands(line):
            if "--help" not in cmd:
                continue
            call = _extract_python_script_call(cmd)
            if call is not None:
                probed.add(call.script.removeprefix("./"))
    return probed


def _invocations_from_run_step(
    workflow_rel: str,
    job_id: str,
    step: _RawStep,
    active_checkouts: dict[str, BaseCheckout],
) -> list[ScriptInvocation]:
    if step.run_text is None or not active_checkouts:
        return []
    found: list[ScriptInvocation] = []
    shell_lines = _join_shell_continuations(step.run_text)
    # Also inspect command substitutions such as head_sha="$(python3 ...)".
    shell_lines += [
        match.group(1)
        for line in shell_lines
        for match in re.finditer(
            r"\$\((python[\d.]*\s+[^()]+)\)", _strip_shell_comment(line)
        )
    ]
    arrays = _collect_bash_arrays(shell_lines)
    probed = _find_feature_probed_scripts(shell_lines)
    for s_line in shell_lines:
        for cmd in _split_shell_commands(s_line):
            if "--help" in cmd:
                continue
            call = _extract_python_script_call(cmd)
            if call is None:
                continue
            matched = _match_base_checkout(call.script, active_checkouts)
            if matched is None:
                continue
            expanded_args = _expand_array_tokens(call.args, arrays)
            parsed_args = _parse_call_args(expanded_args)
            found.append(
                ScriptInvocation(
                    workflow=workflow_rel,
                    job=job_id,
                    line=step.run_line,
                    script_rel=matched.script_rel,
                    subcommand=parsed_args.subcommand,
                    flags=parsed_args.flags,
                    feature_probed=call.script.removeprefix("./") in probed,
                    ref_kind=matched.checkout.ref_kind,
                    checkout_sparse=matched.checkout.sparse_paths,
                )
            )
    return found


def scan_workflow_invocations(workflow_rel: str, text: str) -> list[ScriptInvocation]:
    """Find every repo Python script invoked from a `base.sha`/`default_branch` checkout."""
    invocations: list[ScriptInvocation] = []
    for job in _iter_job_steps(text.splitlines()):
        active_checkouts: dict[str, BaseCheckout] = {}
        for step in job.steps:
            if step.uses is not None and _CHECKOUT_USES_RE.match(step.uses):
                prefix = step.with_path or ""
                ref_kind = _classify_checkout_ref(step.with_ref)
                if ref_kind is CheckoutRefKind.OTHER:
                    active_checkouts.pop(prefix, None)
                else:
                    active_checkouts[prefix] = BaseCheckout(
                        path_prefix=prefix,
                        ref_kind=ref_kind,
                        sparse_paths=step.with_sparse,
                        line=step.start_line,
                    )
                continue
            invocations.extend(
                _invocations_from_run_step(
                    workflow_rel, job.job_id, step, active_checkouts
                )
            )
    return invocations


# stringly: edge
def _is_boolean_optional_action(call: ast.Call) -> bool:
    for kw in call.keywords:
        if kw.arg != "action":
            continue
        val = kw.value
        if isinstance(val, ast.Name) and val.id == "BooleanOptionalAction":
            return True
        if isinstance(val, ast.Attribute) and val.attr == "BooleanOptionalAction":
            return True
    return False


def _flag_strings_from_call(call: ast.Call) -> set[str]:
    flags: set[str] = set()
    bool_opt = _is_boolean_optional_action(call)
    for arg in call.args:
        if isinstance(arg, ast.Constant) and isinstance(arg.value, str):
            if arg.value.startswith("--"):
                flags.add(arg.value)
                if bool_opt and not arg.value.startswith("--no-"):
                    flags.add("--no-" + arg.value[2:])
            elif arg.value.startswith("-"):
                flags.add(arg.value)
    return flags


# stringly: edge
def _extract_subparser_aliases(call: ast.Call) -> list[str]:
    names: list[str] = []
    if (
        call.args
        and isinstance(call.args[0], ast.Constant)
        and isinstance(call.args[0].value, str)
    ):
        names.append(call.args[0].value)
    for kw in call.keywords:
        if kw.arg == "aliases" and isinstance(kw.value, (ast.List, ast.Tuple)):
            for elt in kw.value.elts:
                if isinstance(elt, ast.Constant) and isinstance(elt.value, str):
                    names.append(elt.value)
    return names


# stringly: edge
def _bind_subparser_assign(
    node: ast.Assign,
    var_to_sub: dict[str, tuple[str, ...]],
    sub_flags: dict[str, set[str]],
) -> None:
    if not isinstance(node.value, ast.Call) or not isinstance(
        node.value.func, ast.Attribute
    ):
        return
    targets = [t.id for t in node.targets if isinstance(t, ast.Name)]
    if not targets:
        return
    func = node.value.func
    bound: tuple[str, ...] = ()
    if func.attr == "add_parser":
        names = _extract_subparser_aliases(node.value)
        for name in names:
            sub_flags.setdefault(name, set())
        bound = tuple(names)
    elif func.attr in ("add_argument_group", "add_mutually_exclusive_group"):
        if isinstance(func.value, ast.Name):
            bound = var_to_sub.get(func.value.id, ())
    if bound:
        for target in targets:
            var_to_sub[target] = bound


def _collect_subparser_bindings(tree: ast.AST) -> _SubparserBindings:
    var_to_sub: dict[str, tuple[str, ...]] = {}
    sub_flags: dict[str, set[str]] = {}
    for node in ast.walk(tree):
        if isinstance(node, ast.Assign):
            _bind_subparser_assign(node, var_to_sub, sub_flags)
    return _SubparserBindings(
        var_bindings=tuple(
            _VarSubBinding(var_name=k, subcommands=v)
            for k, v in sorted(var_to_sub.items())
        ),
        subcommand_names=tuple(sorted(sub_flags)),
    )


# stringly: edge
def _collect_argparse_flags(
    tree: ast.AST,
    var_to_sub: dict[str, tuple[str, ...]],
    sub_flags: dict[str, set[str]],
) -> set[str]:
    top_flags: set[str] = set()
    for node in ast.walk(tree):
        if not isinstance(node, ast.Call):
            continue
        func = node.func
        if not isinstance(func, ast.Attribute) or func.attr != "add_argument":
            continue
        flags = _flag_strings_from_call(node)
        if not flags:
            continue
        if isinstance(func.value, ast.Name) and func.value.id in var_to_sub:
            for sub_name in var_to_sub[func.value.id]:
                sub_flags.setdefault(sub_name, set()).update(flags)
        else:
            top_flags.update(flags)
    return top_flags


def extract_cli_spec(source: str) -> ScriptCliSpec:
    """Extract declared argparse flags and subcommands from Python source via AST."""
    try:
        tree = ast.parse(source)
    except SyntaxError:
        return ScriptCliSpec(top_flags=frozenset(), subcommands=())

    bindings = _collect_subparser_bindings(tree)
    var_to_sub = {b.var_name: b.subcommands for b in bindings.var_bindings}
    sub_flags: dict[str, set[str]] = {name: set() for name in bindings.subcommand_names}
    top_flags = _collect_argparse_flags(tree, var_to_sub, sub_flags)
    sub_tuple = tuple(
        SubcommandFlags(name=name, flags=frozenset(flags))
        for name, flags in sorted(sub_flags.items())
    )
    return ScriptCliSpec(top_flags=frozenset(top_flags), subcommands=sub_tuple)


async def _resolve_merge_base(repo_root: Path, base_ref: str) -> str | None:
    git = AsyncGitClient(repo_root)
    try:
        return (await git.merge_base(Revision(base_ref), Revision("HEAD"))).value
    except (AsyncGitError, ValueError):
        pass
    try:
        return (await git.resolve_commit(Revision(base_ref))).value
    except (AsyncGitError, ValueError):
        return None


async def _git_show(repo_root: Path, rev: str, rel: str) -> str | None:
    try:
        return await AsyncGitClient(repo_root).show_text(
            Revision(rev), RepoRelPath(rel)
        )
    except (AsyncGitError, ValueError):
        return None


def _check_against_spec(
    inv: ScriptInvocation,
    spec: ScriptCliSpec,
    *,
    is_base: bool,
    base_label: str = "",
) -> list[Violation]:
    out: list[Violation] = []
    sub_names = spec.subcommand_names()
    if inv.subcommand is not None and sub_names and inv.subcommand not in sub_names:
        kind = (
            ViolationKind.BASE_SKEW_SUBCOMMAND
            if is_base
            else ViolationKind.UNKNOWN_SUBCOMMAND
        )
        where = f"base commit {base_label}" if is_base else "HEAD"
        out.append(
            Violation(
                workflow=inv.workflow,
                job=inv.job,
                line=inv.line,
                script_rel=inv.script_rel,
                violation=kind,
                detail=(
                    f"passes subcommand `{inv.subcommand}` to {_ref_kind_wire(inv.ref_kind)}-checked-out "
                    f"script, but {where} does not declare it"
                ),
            )
        )
        return out
    allowed = spec.flags_for(inv.subcommand)
    for flag in inv.flags:
        if flag not in allowed:
            kind = (
                ViolationKind.BASE_SKEW_FLAG if is_base else ViolationKind.UNKNOWN_FLAG
            )
            if is_base:
                detail = (
                    f"passes `{flag}` to {_ref_kind_wire(inv.ref_kind)}-checked-out script, "
                    f"but base commit {base_label} does not declare `{flag}` "
                    "(land the script flag first or guard with a `--help` feature probe)"
                )
            else:
                detail = f"passes unknown flag `{flag}` not declared in {inv.script_rel}'s argparse CLI"
            out.append(
                Violation(
                    workflow=inv.workflow,
                    job=inv.job,
                    line=inv.line,
                    script_rel=inv.script_rel,
                    violation=kind,
                    detail=detail,
                )
            )
    return out


async def check_repo(
    repo_root: Path,
    *,
    base_ref: str | None = "origin/main",
) -> list[Violation]:
    """Validate all workflow `base.sha`/`default_branch` script invocations."""
    workflows_dir = repo_root / ".github" / "workflows"
    if not workflows_dir.is_dir():
        return []

    base_sha = await _resolve_merge_base(repo_root, base_ref) if base_ref else None
    head_specs: dict[str, ScriptCliSpec | None] = {}
    base_specs: dict[str, ScriptCliSpec | None] = {}
    violations: list[Violation] = []

    wf_files = sorted(
        p
        for p in workflows_dir.iterdir()
        if p.is_file() and p.suffix in (".yml", ".yaml")
    )
    for wf_path in wf_files:
        rel_wf = wf_path.relative_to(repo_root).as_posix()
        invocations = scan_workflow_invocations(
            rel_wf, wf_path.read_text(encoding="utf-8")
        )
        for inv in invocations:
            if (
                inv.checkout_sparse is not None
                and inv.script_rel not in inv.checkout_sparse
            ):
                violations.append(
                    Violation(
                        workflow=inv.workflow,
                        job=inv.job,
                        line=inv.line,
                        script_rel=inv.script_rel,
                        violation=ViolationKind.MISSING_SPARSE,
                        detail=(
                            f"invokes `{inv.script_rel}` from a sparse {_ref_kind_wire(inv.ref_kind)} "
                            "checkout that does not list it in `sparse-checkout:`"
                        ),
                    )
                )

            if inv.script_rel not in head_specs:
                script_path = repo_root / inv.script_rel
                head_specs[inv.script_rel] = (
                    extract_cli_spec(script_path.read_text(encoding="utf-8"))
                    if script_path.is_file()
                    else None
                )
            head_spec = head_specs[inv.script_rel]
            if head_spec is None:
                violations.append(
                    Violation(
                        workflow=inv.workflow,
                        job=inv.job,
                        line=inv.line,
                        script_rel=inv.script_rel,
                        violation=ViolationKind.MISSING_SCRIPT,
                        detail=f"script `{inv.script_rel}` does not exist in HEAD",
                    )
                )
                continue
            violations.extend(_check_against_spec(inv, head_spec, is_base=False))

            if base_sha is None or inv.feature_probed:
                continue
            if inv.script_rel not in base_specs:
                base_src = await _git_show(repo_root, base_sha, inv.script_rel)
                base_specs[inv.script_rel] = (
                    extract_cli_spec(base_src) if base_src is not None else None
                )
            base_spec = base_specs[inv.script_rel]
            if base_spec is None:
                violations.append(
                    Violation(
                        workflow=inv.workflow,
                        job=inv.job,
                        line=inv.line,
                        script_rel=inv.script_rel,
                        violation=ViolationKind.BASE_MISSING_SCRIPT,
                        detail=(
                            f"invokes `{inv.script_rel}` from a {_ref_kind_wire(inv.ref_kind)} checkout, "
                            f"but base commit {base_sha[:12]} does not contain it"
                        ),
                    )
                )
                continue
            violations.extend(
                _check_against_spec(
                    inv, base_spec, is_base=True, base_label=base_sha[:12]
                )
            )
    return violations


class _CliArgs(NamedTuple):
    repo_root: Path
    base_ref: str
    no_base: bool


def parse_cli_args(parser: argparse.ArgumentParser, argv: list[str] | None) -> _CliArgs:
    raw = parser.parse_args(argv)
    return _CliArgs(repo_root=raw.repo_root, base_ref=raw.base_ref, no_base=raw.no_base)


def main(argv: list[str] | None = None) -> int:
    parser = argparse.ArgumentParser(
        description=__doc__, formatter_class=argparse.RawDescriptionHelpFormatter
    )
    parser.add_argument("--repo-root", type=Path, default=Path.cwd())
    parser.add_argument("--base-ref", default="origin/main")
    parser.add_argument(
        "--no-base",
        action="store_true",
        help="Skip base-commit skew check (validate HEAD scripts and sparse-checkout only)",
    )
    args = parse_cli_args(parser, argv)
    base_ref = None if args.no_base else args.base_ref
    violations = asyncio.run(check_repo(args.repo_root.resolve(), base_ref=base_ref))
    if violations:
        print("check_base_sha_script_compat: FAIL", file=sys.stderr)
        for item in violations:
            print(f"  - {item.format_line()}", file=sys.stderr)
        return 1
    print("check_base_sha_script_compat: zero violations")
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
