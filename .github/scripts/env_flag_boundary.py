#!/usr/bin/env python3
"""Keep environment-flag parsing inside soldr-core's env_flag (soldr#2740).

"Is this environment variable on?" has one definition:
`crates/soldr-core/src/core/env_flag.rs`. soldr#2740 found five hand-rolled
truthy parsers that disagreed with each other: `SOLDR_USE_SYSTEM_CMAKE=false`
*enabled* a switch, and `ZCCACHE_DISABLE=off` *disabled* the cache.

A hand-written workspace source file violates the boundary when it spells
an adjacent pair of the canonical on or off sets as a `|`-alternation (a
copied `match` arm or `matches!`). Detection is on the pipe because a test
that checks the contract legitimately lists every spelling in an array.

Known limit: a parser that never spells an alternation (soldr#2740's
`!v.is_empty() && v != "0"`) is not caught; that would mean flagging every
comparison against `"0"`.

This scan replaced the `ban_raw_env_flag` Dylint pre-expansion pass
(soldr#4776). It reads every `crates/**/*.rs` file, so integration tests,
examples and benches stay covered now that Dylint checks only `--lib --bins`.
"""

# pyright: strict

from __future__ import annotations

import argparse
import ast
import asyncio
import re
import sys
from collections.abc import Callable, Coroutine
from dataclasses import dataclass
from pathlib import Path
from typing import NamedTuple

_REPO_ROOT = Path(__file__).resolve().parents[2]
for _p in (_REPO_ROOT / "src", _REPO_ROOT / "ci"):
    if str(_p) not in sys.path:
        sys.path.insert(0, str(_p))
from _tools import (  # noqa: E402  # pylint: disable=wrong-import-position
    AsyncGitClient,
    LsFilesScope,
)

REPO_ROOT = Path(__file__).resolve().parents[2]
SOURCE_ROOT = Path("crates")
# The definition site.
DEFINITION_SITE = "crates/soldr-core/src/core/env_flag.rs"
PYTHON_DEFINITION_SITE = "src/soldr/_env.py"
EXEMPT = frozenset({DEFINITION_SITE})
PYTHON_EXEMPT = frozenset(
    {
        PYTHON_DEFINITION_SITE,
        ".github/scripts/env_flag_boundary.py",
    }
)
PYTHON_SCOPE = (
    "src/",
    "ci/",
    ".github/scripts/",
    ".github/actions/",
    "tools/",
    "bench/",
)
PYTHON_ON_SPELLINGS = frozenset({"1", "true", "yes", "on"})
PYTHON_OFF_SPELLINGS = frozenset({"0", "false", "no", "off"})
PYTHON_OK_RE = re.compile(r"#\s*env-flag-ok:\s*(\S.*)$")

# Adjacent pairs from the two canonical sets, whitespace removed. A partial
# copy (the soldr#2740 bug) contains at least one of them.
ON_PAIRS = ('"1"|"true"', '"true"|"yes"', '"yes"|"on"')
OFF_PAIRS = ('""|"0"', '"0"|"false"', '"false"|"no"', '"no"|"off"')


def strip_line_comments(source: str) -> str:
    """Drop `//` comments so prose naming the spellings does not count."""
    return "\n".join(line.split("//", 1)[0] for line in source.splitlines())


def hand_rolled_spelling_sets(source: str) -> list[str]:
    """Alternations that look like a copied flag parser."""
    compact = "".join(strip_line_comments(source).split())
    found: list[str] = []
    for label, pairs in (("on", ON_PAIRS), ("off", OFF_PAIRS)):
        hits = [pair for pair in pairs if pair in compact]
        if hits:
            found.append(
                f"{label}-spelling alternation {', '.join(hits)} written locally"
            )
    return found


def in_scope(path: Path) -> bool:
    """Every `crates/**.rs` file, except the definition site and exemptions."""
    text = path.as_posix()
    return text.endswith(".rs") and text not in EXEMPT


def boundary_sources(source_root: Path | None = None) -> list[Path]:
    """Every hand-written workspace Rust source file, repo-relative.

    `source_root` defaults to `SOURCE_ROOT`, read at call time.
    """
    root = SOURCE_ROOT if source_root is None else source_root
    return sorted(path for path in root.glob("**/*.rs") if path.is_file())


@dataclass(frozen=True)
class BoundaryViolation:
    """Findings for one workspace file that parses an env flag outside env_flag."""

    path: str
    details: tuple[str, ...]


def violations(source_root: Path | None = None) -> list[BoundaryViolation]:
    """One record per workspace file that parses a flag locally."""
    found: list[BoundaryViolation] = []
    for path in boundary_sources(source_root):
        if not in_scope(path):
            continue
        try:
            source = path.read_text(encoding="utf-8")
        except OSError:
            continue
        details = hand_rolled_spelling_sets(source)
        if details:
            found.append(
                BoundaryViolation(path=path.as_posix(), details=tuple(details))
            )
    return found


# stringly: edge
def _is_env_read_expr(node: ast.AST) -> bool:
    """True when ``node`` reads from `_env.get(...)` / `env.get(...)` (optionally stripped/lowered)."""
    cur = node
    while isinstance(cur, ast.Call) and isinstance(cur.func, ast.Attribute):
        if cur.func.attr in ("strip", "lower", "casefold", "upper") and not cur.args:
            cur = cur.func.value
            continue
        if (
            cur.func.attr in ("get", "get_key", "require")
            and isinstance(cur.func.value, ast.Name)
            and cur.func.value.id in ("_env", "env", "environ", "base_env")
        ):
            return True
        return False
    return False


# stringly: edge
def _is_bool_literal_str(node: ast.AST) -> bool:
    return (
        isinstance(node, ast.Constant)
        and isinstance(node.value, str)
        and node.value.strip().lower() in ("true", "false")
    )


@dataclass(frozen=True)
class PythonFlagFinding:
    """One hand-rolled Python environment-flag parser finding."""

    line: int
    detail: str


class PythonFindingsByFile(dict[str, list[PythonFlagFinding]]):
    """Per-file hand-rolled Python env-flag findings."""


def _inspect_python_node(
    node: ast.AST,
) -> list[PythonFlagFinding]:
    if isinstance(node, (ast.Set, ast.Tuple, ast.List)):
        strs = {
            elt.value.strip().lower()
            for elt in node.elts
            if isinstance(elt, ast.Constant) and isinstance(elt.value, str)
        }
        if len(strs & PYTHON_ON_SPELLINGS) >= 2:
            return [PythonFlagFinding(node.lineno, "hand-rolled on-spelling set")]
        if len(strs & PYTHON_OFF_SPELLINGS) >= 2:
            return [PythonFlagFinding(node.lineno, "hand-rolled off-spelling set")]
        return []
    if isinstance(node, ast.Compare):
        hits: list[PythonFlagFinding] = []
        left = node.left
        for op, right in zip(node.ops, node.comparators, strict=True):
            if isinstance(op, (ast.Eq, ast.NotEq)) and (
                (_is_env_read_expr(left) and _is_bool_literal_str(right))
                or (_is_env_read_expr(right) and _is_bool_literal_str(left))
            ):
                hits.append(
                    PythonFlagFinding(
                        node.lineno, "direct env == 'true'/'false' comparison"
                    )
                )
            left = right
        return hits
    return []


def python_hand_rolled_flag_sets(source: str) -> list[PythonFlagFinding]:
    """Find hand-rolled boolean env-flag parsers in Python source."""
    try:
        tree = ast.parse(source)
    except SyntaxError:
        return []
    lines = source.splitlines()
    findings: list[PythonFlagFinding] = []
    seen: set[PythonFlagFinding] = set()
    for node in ast.walk(tree):
        end_lineno = node.end_lineno if isinstance(node, ast.expr | ast.stmt) else None
        for finding in _inspect_python_node(node):
            stop = end_lineno if isinstance(end_lineno, int) else finding.line
            span = lines[max(0, finding.line - 1) : min(len(lines), stop)]
            if any(PYTHON_OK_RE.search(line) for line in span):
                continue
            if finding not in seen:
                seen.add(finding)
                findings.append(finding)
    return sorted(findings, key=lambda item: (item.line, item.detail))


def python_in_scope(rel_path: str) -> bool:
    """Every production Python source under PYTHON_SCOPE, excluding tests and exemptions."""
    if not rel_path.endswith(".py") or rel_path in PYTHON_EXEMPT:
        return False
    if not rel_path.startswith(PYTHON_SCOPE):
        return False
    name = Path(rel_path).name
    return not (name.startswith("test_") or name.endswith("_test.py"))


async def tracked_python_sources(root: Path = REPO_ROOT) -> list[str]:
    """Tracked and untracked-non-ignored Python files under PYTHON_SCOPE."""
    entries = await AsyncGitClient(root).ls_files(
        LsFilesScope.TRACKED_AND_UNTRACKED, nul_terminated=True
    )
    out: list[str] = []
    for rel in sorted(set(entries)):
        if not python_in_scope(rel):
            continue
        full = root / rel
        if full.is_file() and not full.is_symlink():
            out.append(rel)
    return out


async def scan_python(root: Path = REPO_ROOT) -> PythonFindingsByFile:
    """Map repo-relative Python path -> findings for every file with >= 1 hit."""
    found = PythonFindingsByFile()
    for rel in await tracked_python_sources(root):
        try:
            text = (root / rel).read_text(encoding="utf-8")
        except (OSError, UnicodeDecodeError):
            continue
        hits = python_hand_rolled_flag_sets(text)
        if hits:
            found[rel] = hits
    return found


def _report_failures(
    rust_found: list[BoundaryViolation], py_found: PythonFindingsByFile
) -> int:
    print("env-flag boundary failed:")
    for violation in rust_found:
        for detail in violation.details:
            print(
                f"  {violation.path}: hand-rolled environment-flag parsing: {detail}. "
                "Use `soldr_core::core::env_flag` -- `flag` for an owned "
                "switch that defaults off, `!is_off_value(..)` for one that "
                "defaults on, `foreign_flag` for a variable another project "
                "defines (soldr#2740)"
            )
    for path, hits in sorted(py_found.items()):
        for hit in hits:
            print(
                f"  {path}:{hit.line}: hand-rolled Python env-flag parsing: "
                f"{hit.detail}. Use `soldr._env.flag(EnvKey.*)` / "
                "`is_off_value` / `foreign_flag` (soldr#5131, soldr#5419)"
            )
    return 1


class _CliArgs(NamedTuple):
    report_python: bool


def _parse_cli_args(
    parser: argparse.ArgumentParser, argv: list[str] | None
) -> _CliArgs:
    raw = parser.parse_args(argv)
    if not isinstance(raw.report_python, bool):
        raise ValueError("Invalid parsed command-line arguments")
    return _CliArgs(report_python=raw.report_python)


def main(
    argv: list[str] | None = None,
    *,
    python_scan: Callable[[Path], Coroutine[object, object, PythonFindingsByFile]]
    | None = None,
    rust_scan: Callable[[], list[BoundaryViolation]] | None = None,
) -> int:
    """The scanners are read at call time; CI passes neither and gets the real ones."""
    scan_py = scan_python if python_scan is None else python_scan
    scan_rs = violations if rust_scan is None else rust_scan
    parser = argparse.ArgumentParser(description=(__doc__ or "").splitlines()[0])
    parser.add_argument(
        "--report-python",
        action="store_true",
        help="print every Python env-flag finding and exit 0",
    )
    args = _parse_cli_args(parser, argv)

    py_found = asyncio.run(scan_py(REPO_ROOT))

    if args.report_python:
        for path, hits in sorted(py_found.items()):
            for hit in hits:
                print(f"{path}:{hit.line}: {hit.detail}")
        return 0

    rust_found = scan_rs()
    if rust_found or py_found:
        return _report_failures(rust_found, py_found)
    print("env-flag boundary: zero Rust violations; zero Python violations")
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
