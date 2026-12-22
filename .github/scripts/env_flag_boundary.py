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

from __future__ import annotations

import argparse
import ast
import json
import re
import sys
from dataclasses import dataclass
from pathlib import Path

sys.path.insert(0, str(Path(__file__).resolve().parents[2] / "src"))
from soldr._process import (  # noqa: E402  # pylint: disable=wrong-import-position
    run_captured,
)

REPO_ROOT = Path(__file__).resolve().parents[2]
SOURCE_ROOT = Path("crates")
# The definition site.
DEFINITION_SITE = "crates/soldr-core/src/core/env_flag.rs"
PYTHON_DEFINITION_SITE = "src/soldr/_env.py"
# soldr#2740: `PYO3_NO_PYTHON`-style detection matches
# `"1" | "true" | "yes" | "sysroot"` -- a tri-state whose third arm is a domain
# value, not a flag spelling. Routing it through `flag` would silently drop
# `sysroot`, so it stays hand-written. An entry here is a reviewed exception.
EXEMPT = frozenset({DEFINITION_SITE, "crates/soldr-cli/src/pyo3_detect.rs"})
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
PYTHON_BASELINE_REL = "ci/python-env-flag-baseline.json"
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


def boundary_sources() -> list[Path]:
    """Every hand-written workspace Rust source file, repo-relative."""
    return sorted(path for path in SOURCE_ROOT.glob("**/*.rs") if path.is_file())


@dataclass(frozen=True)
class BoundaryViolation:
    """Findings for one workspace file that parses an env flag outside env_flag."""

    path: str
    details: tuple[str, ...]


def violations() -> list[BoundaryViolation]:
    """One record per workspace file that parses a flag locally."""
    found: list[BoundaryViolation] = []
    for path in boundary_sources():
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


class PythonFlagCounts(dict[str, int]):
    """Per-file hand-rolled Python env-flag finding counts."""


class PythonFindingsByFile(dict[str, list[PythonFlagFinding]]):
    """Per-file hand-rolled Python env-flag findings."""


@dataclass(frozen=True)
class PythonBaselineCheck:
    """Violations and stale entries from comparing Python counts to baseline."""

    violations: tuple[str, ...]
    stale: tuple[str, ...]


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
        end_lineno = getattr(node, "end_lineno", None)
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


def tracked_python_sources(root: Path = REPO_ROOT) -> list[str]:
    """Tracked and untracked-non-ignored Python files under PYTHON_SCOPE."""
    proc = run_captured(
        ["git", "ls-files", "-z", "--cached", "--others", "--exclude-standard"],
        cwd=root,
        capture_stdout=True,
        text=True,
        check=True,
    )
    out: list[str] = []
    for rel in sorted(set(proc.stdout.split("\0"))):
        if not python_in_scope(rel):
            continue
        full = root / rel
        if full.is_file() and not full.is_symlink():
            out.append(rel)
    return out


def scan_python(root: Path = REPO_ROOT) -> PythonFindingsByFile:
    """Map repo-relative Python path -> findings for every file with >= 1 hit."""
    found = PythonFindingsByFile()
    for rel in tracked_python_sources(root):
        try:
            text = (root / rel).read_text(encoding="utf-8")
        except (OSError, UnicodeDecodeError):
            continue
        hits = python_hand_rolled_flag_sets(text)
        if hits:
            found[rel] = hits
    return found


def load_python_baseline(path: Path) -> PythonFlagCounts:
    if not path.is_file():
        return PythonFlagCounts()
    data = json.loads(path.read_text(encoding="utf-8"))
    files = data.get("files", {}) if isinstance(data, dict) else {}
    return PythonFlagCounts({str(k): int(v) for k, v in files.items()})


def check_python_baseline(
    current: PythonFlagCounts, baseline: PythonFlagCounts
) -> PythonBaselineCheck:
    """Return violations and stale entries against the shrink-only Python baseline."""
    bad: list[str] = []
    stale: list[str] = []
    for path, count in sorted(current.items()):
        allowed = baseline.get(path, 0)
        if count > allowed:
            bad.append(
                f"{path}: {count} hand-rolled Python env-flag site(s) (baseline {allowed})"
            )
    for path, allowed in sorted(baseline.items()):
        count = current.get(path, 0)
        if count < allowed:
            stale.append(f"{path}: {allowed} -> {count}")
    return PythonBaselineCheck(violations=tuple(bad), stale=tuple(stale))


def _write_python_baseline(path: Path, counts: PythonFlagCounts) -> None:
    payload = {
        "_comment": (
            "Python env-flag boundary ratchet (soldr#5131). Counts may only go down; "
            "new files start at 0. Use `soldr._env.flag(EnvKey.*)` / `is_off_value` / "
            "`foreign_flag` instead of hand-rolled truthy/falsy sets or `== 'true'`. "
            "Regenerate with `.github/scripts/env_flag_boundary.py --update-python-baseline`."
        ),
        "files": dict(sorted(counts.items())),
    }
    path.write_text(json.dumps(payload, indent=2) + "\n", encoding="utf-8")


def _update_python_baseline_file(
    baseline_path: Path, py_counts: PythonFlagCounts
) -> int:
    if baseline_path.is_file():
        old = load_python_baseline(baseline_path)
        shrunk = {
            path: min(allowed, py_counts.get(path, 0))
            for path, allowed in sorted(old.items())
        }
        updated = PythonFlagCounts(
            {path: count for path, count in shrunk.items() if count > 0}
        )
    else:
        updated = py_counts
    _write_python_baseline(baseline_path, updated)
    print(
        f"env-flag boundary (python): baseline {len(updated)} file(s), "
        f"{sum(updated.values())} hit(s)"
    )
    return 0


def _report_failures(
    rust_found: list[BoundaryViolation], py_check: PythonBaselineCheck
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
    for msg in py_check.violations:
        print(
            f"  {msg}. Use `soldr._env.flag(EnvKey.*)` / `is_off_value` / "
            "`foreign_flag` (soldr#5131)"
        )
    for msg in py_check.stale:
        print(f"  stale python baseline: {msg}")
    if py_check.stale:
        print(
            "  run `.github/scripts/env_flag_boundary.py --update-python-baseline` "
            "to record the lower count"
        )
    return 1


def main(argv: list[str] | None = None) -> int:
    parser = argparse.ArgumentParser(description=(__doc__ or "").splitlines()[0])
    parser.add_argument(
        "--report-python",
        action="store_true",
        help="print every Python env-flag finding and exit 0",
    )
    parser.add_argument(
        "--update-python-baseline",
        action="store_true",
        help="update ci/python-env-flag-baseline.json (shrink-only if file exists)",
    )
    args = parser.parse_args(argv)

    py_found = scan_python(REPO_ROOT)
    py_counts = PythonFlagCounts(
        {path: len(hits) for path, hits in sorted(py_found.items())}
    )
    baseline_path = REPO_ROOT / PYTHON_BASELINE_REL

    if args.report_python:
        for path, hits in sorted(py_found.items()):
            for hit in hits:
                print(f"{path}:{hit.line}: {hit.detail}")
        return 0
    if args.update_python_baseline:
        return _update_python_baseline_file(baseline_path, py_counts)

    rust_found = violations()
    py_check = check_python_baseline(py_counts, load_python_baseline(baseline_path))
    if rust_found or py_check.violations or py_check.stale:
        return _report_failures(rust_found, py_check)
    print(
        f"env-flag boundary: zero Rust violations; Python baseline ok "
        f"({sum(py_counts.values())} baselined)"
    )
    return 0


if __name__ == "__main__":
    raise SystemExit(main())
