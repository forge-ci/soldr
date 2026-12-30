#!/usr/bin/env python3
"""Measurement-only inventory of synchronous command interfaces and direct
launches across Rust and Python (soldr#5548, forge-ci/ci.yml#737).

This report is strictly for measurement and debt tracking — NEVER an allowlist.
"""

# pyright: strict, reportUnnecessaryComparison=error, reportUnnecessaryContains=error, reportMatchNotExhaustive=error

from __future__ import annotations

import argparse
import ast
import json
import re
import sys
from collections import Counter
from dataclasses import dataclass
from enum import Enum
from pathlib import Path
from typing import NamedTuple

ROOT = Path(__file__).resolve().parent.parent
_BOOTSTRAP_NAMES: frozenset[str] = frozenset({"install", "push", "lint"})
_PYCACHE_DIRS: frozenset[str] = frozenset({"__pycache__"})


class SyncPrimitive(Enum):
    """Measured synchronous command invocation primitive."""

    WAIT_OUTPUT_FOR = "wait::output_for"
    WAIT_STATUS_FOR = "wait::status_for"
    WAIT_WAIT_FOR = "wait::wait_for"
    COMMAND_OUTPUT_WITH_TIMEOUT = "command_output_with_timeout"
    COMMAND_NEW = "Command::new"
    MANAGED_COMMAND_NEW = "ManagedCommand::new"
    RUNNING_PROCESS_SPAWN = "running_process::spawn"
    BLOCK_ON_FOR = "block_on_for"
    SUBPROCESS_RUN = "subprocess.run"
    SUBPROCESS_POPEN = "subprocess.Popen"
    SUBPROCESS_CHECK_CALL = "subprocess.check_call"
    SUBPROCESS_CHECK_OUTPUT = "subprocess.check_output"
    SUBPROCESS_CALL = "subprocess.call"
    RUN_CAPTURED = "run_captured"
    CHECKED_OUTPUT = "checked_output"
    OS_SYSTEM = "os.system"


@dataclass(frozen=True)
class _RustPattern:
    primitive: SyncPrimitive
    regex: re.Pattern[str]


_RUST_PATTERNS: tuple[_RustPattern, ...] = (
    _RustPattern(SyncPrimitive.WAIT_OUTPUT_FOR, re.compile(r"\bwait::output_for\s*\(")),
    _RustPattern(SyncPrimitive.WAIT_STATUS_FOR, re.compile(r"\bwait::status_for\s*\(")),
    _RustPattern(SyncPrimitive.WAIT_WAIT_FOR, re.compile(r"\bwait::wait_for\s*\(")),
    _RustPattern(
        SyncPrimitive.COMMAND_OUTPUT_WITH_TIMEOUT,
        re.compile(r"\bcommand_output_with_timeout\w*\s*\("),
    ),
    _RustPattern(
        SyncPrimitive.COMMAND_NEW, re.compile(r"(?<![A-Za-z0-9_])Command::new\s*\(")
    ),
    _RustPattern(
        SyncPrimitive.MANAGED_COMMAND_NEW, re.compile(r"\bManagedCommand::new\s*\(")
    ),
    _RustPattern(
        SyncPrimitive.RUNNING_PROCESS_SPAWN,
        re.compile(r"\brunning_process::spawn\w*\s*\("),
    ),
    _RustPattern(
        SyncPrimitive.BLOCK_ON_FOR, re.compile(r"\bblock_on(?:_handle)?_for\s*\(")
    ),
)

_PY_PRIMITIVE_MEMBERS: tuple[SyncPrimitive, ...] = (
    SyncPrimitive.SUBPROCESS_RUN,
    SyncPrimitive.SUBPROCESS_POPEN,
    SyncPrimitive.SUBPROCESS_CHECK_CALL,
    SyncPrimitive.SUBPROCESS_CHECK_OUTPUT,
    SyncPrimitive.SUBPROCESS_CALL,
    SyncPrimitive.RUN_CAPTURED,
    SyncPrimitive.CHECKED_OUTPUT,
    SyncPrimitive.OS_SYSTEM,
)


# stringly: edge
def _parse_py_primitive(name: str | None) -> SyncPrimitive | None:
    if name is None:
        return None
    for member in _PY_PRIMITIVE_MEMBERS:
        if member.value == name:
            return member
    return None


class SurfaceCategory(Enum):
    """Repository surface classification for inventory reporting."""

    RUST_PRODUCTION = "rust-production"
    RUST_TESTS = "rust-tests"
    PYTHON_PACKAGE = "python-package"
    PYTHON_CI_SCRIPTS = "python-ci-scripts"
    PYTHON_TESTS = "python-tests"
    BOOTSTRAP_SCRIPTS = "bootstrap-scripts"


@dataclass(frozen=True)
class InventoryFinding:
    """One measured synchronous command site (for reporting only)."""

    category: SurfaceCategory
    path: str
    line: int
    primitive: SyncPrimitive


@dataclass(frozen=True)
class CategoryCount:
    """Site and distinct file counts for one repository surface category."""

    category: SurfaceCategory
    sites: int
    files: int


@dataclass(frozen=True)
class PrimitiveCount:
    """Site count for one measured synchronous primitive."""

    primitive: SyncPrimitive
    sites: int


@dataclass(frozen=True)
class InventorySummary:
    """Deterministic measurement-only summary of synchronous command sites."""

    measurement_only: bool
    allowlist: bool
    total_sites: int
    by_category: tuple[CategoryCount, ...]
    by_primitive: tuple[PrimitiveCount, ...]

    def to_json_text(self) -> str:
        payload = {
            "measurement_only": self.measurement_only,
            "allowlist": self.allowlist,
            "total_sites": self.total_sites,
            "by_category": {
                row.category.value: {"sites": row.sites, "files": row.files}
                for row in self.by_category
            },
            "by_primitive": {
                row.primitive.value: row.sites for row in self.by_primitive
            },
        }
        return json.dumps(payload, indent=2, sort_keys=True)


def _classify_rust(rel: str) -> SurfaceCategory:
    if (
        "/tests/" in rel
        or rel.endswith("_tests.rs")
        or rel.endswith("/tests.rs")
        or rel.startswith("dylints/")
    ):
        return SurfaceCategory.RUST_TESTS
    return SurfaceCategory.RUST_PRODUCTION


def _classify_python(rel: str) -> SurfaceCategory:
    if rel.startswith("src/"):
        return SurfaceCategory.PYTHON_PACKAGE
    if rel.startswith("bench/"):
        return SurfaceCategory.PYTHON_CI_SCRIPTS
    if rel.startswith("tests/") or "/test_" in rel:
        return SurfaceCategory.PYTHON_TESTS
    if rel.startswith(("ci/", ".github/", "tools/", ".claude/")):
        return SurfaceCategory.PYTHON_CI_SCRIPTS
    return SurfaceCategory.BOOTSTRAP_SCRIPTS


def _scan_rust_file(root: Path, path: Path) -> list[InventoryFinding]:
    rel = path.relative_to(root).as_posix()
    category = _classify_rust(rel)
    findings: list[InventoryFinding] = []
    text = path.read_text(encoding="utf-8", errors="replace")
    for lineno, raw_line in enumerate(text.splitlines(), start=1):
        code = raw_line.split("//", 1)[0]
        for rule in _RUST_PATTERNS:
            if rule.regex.search(code):
                findings.append(
                    InventoryFinding(
                        category=category,
                        path=rel,
                        line=lineno,
                        primitive=rule.primitive,
                    )
                )
    return findings


def _dotted_call_name(node: ast.expr) -> str | None:
    if isinstance(node, ast.Name):
        return node.id
    if isinstance(node, ast.Attribute):
        parent = _dotted_call_name(node.value)
        return f"{parent}.{node.attr}" if parent else node.attr
    return None


def _scan_python_file(root: Path, path: Path) -> list[InventoryFinding]:
    rel = path.relative_to(root).as_posix()
    category = _classify_python(rel)
    text = path.read_text(encoding="utf-8", errors="replace")
    try:
        tree = ast.parse(text, filename=rel)
    except SyntaxError:
        return []
    findings: list[InventoryFinding] = []
    for node in ast.walk(tree):
        if not isinstance(node, ast.Call):
            continue
        name = _dotted_call_name(node.func)
        primitive = _parse_py_primitive(name)
        if primitive is not None:
            findings.append(
                InventoryFinding(
                    category=category,
                    path=rel,
                    line=node.lineno,
                    primitive=primitive,
                )
            )
    return findings


def collect_inventory(root: Path = ROOT) -> list[InventoryFinding]:
    """Scan Rust and Python surfaces under ``root`` for synchronous command sites."""
    findings: list[InventoryFinding] = []
    crates_dir = root / "crates"
    if crates_dir.is_dir():
        for path in sorted(crates_dir.rglob("*.rs")):
            findings.extend(_scan_rust_file(root, path))

    for sub in (
        "src",
        "ci",
        ".github/scripts",
        ".github/actions",
        "tests",
        "tools",
        "bench",
        ".claude",
    ):
        base = root / sub
        if not base.is_dir():
            continue
        for path in sorted(base.rglob("*.py")):
            if _PYCACHE_DIRS.intersection(path.parts):
                continue
            findings.extend(_scan_python_file(root, path))

    for top in sorted(root.iterdir()):
        if top.is_file() and top.name in _BOOTSTRAP_NAMES:
            findings.extend(_scan_python_file(root, top))

    return findings


def summarize(findings: list[InventoryFinding]) -> InventorySummary:
    """Produce a deterministic measurement-only summary of inventory counts."""
    by_category: Counter[SurfaceCategory] = Counter()
    by_primitive: Counter[SyncPrimitive] = Counter()
    files_by_category: dict[SurfaceCategory, set[str]] = {}
    for item in findings:
        by_category[item.category] += 1
        by_primitive[item.primitive] += 1
        files_by_category.setdefault(item.category, set()).add(item.path)

    cat_rows = tuple(
        CategoryCount(
            category=cat,
            sites=by_category[cat],
            files=len(files_by_category.get(cat, set())),
        )
        for cat in sorted(by_category, key=lambda c: c.value)
    )
    prim_rows = tuple(
        PrimitiveCount(primitive=prim, sites=by_primitive[prim])
        for prim in sorted(by_primitive, key=lambda p: p.value)
    )
    return InventorySummary(
        measurement_only=True,
        allowlist=False,
        total_sites=len(findings),
        by_category=cat_rows,
        by_primitive=prim_rows,
    )


class CliArgs(NamedTuple):
    root: Path
    as_json: bool


def parse_cli(argv: list[str] | None = None) -> CliArgs:
    parser = argparse.ArgumentParser(
        description="Measure synchronous command interfaces & launches (soldr#5548)."
    )
    parser.add_argument("--root", type=Path, default=ROOT)
    parser.add_argument("--json", action="store_true", dest="as_json")
    raw = parser.parse_args(argv)
    return CliArgs(root=raw.root, as_json=raw.as_json)


def main(argv: list[str] | None = None) -> int:
    args = parse_cli(argv)

    findings = collect_inventory(args.root)
    report = summarize(findings)
    if args.as_json:
        print(report.to_json_text())
    else:
        print(
            "Synchronous Command Interface Inventory (measurement-only, NOT an allowlist):"
        )
        print(f"  total sites: {report.total_sites}")
        for row in report.by_category:
            print(
                f"  {row.category.value}: {row.sites} site(s) across {row.files} file(s)"
            )
        print("  by primitive:")
        for prim_row in report.by_primitive:
            print(f"    {prim_row.primitive.value}: {prim_row.sites}")
    return 0


if __name__ == "__main__":
    sys.exit(main())
