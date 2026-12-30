"""Unit tests for `.github/scripts/lint_stringly.py` (soldr#5131)."""

from __future__ import annotations

import asyncio
from pathlib import Path

from conftest import load_script_module

REPO_ROOT = Path(__file__).resolve().parents[1]
LINT = load_script_module(
    REPO_ROOT / ".github" / "scripts" / "lint_stringly.py", "soldr_lint_stringly"
)


def test_str001_catches_tag_comparison_and_allows_edge_functions() -> None:
    src = """
def check(mode: str) -> bool:
    return mode == "node"

def parse_mode(raw: str) -> bool:
    return raw == "node"

# stringly: edge
def to_wire(raw: str) -> bool:
    return raw in ("node", "actions")
"""
    hits = LINT.scan_text(src)
    assert [(h.line, h.rule) for h in hits] == [(3, "STR001")]


def test_str001_catches_explicit_os_and_ref_tags_and_match_value() -> None:
    """soldr#5753: TAG_RE blind spot for OS names, refs/heads/main, and match/case."""
    src = """
def classify_host(runner_os: str, ref: str, scenario: str) -> str:
    if runner_os in ("Windows", "Linux", "macOS", "Darwin"):
        return "known-os"
    if ref == "refs/heads/main":
        return "main"
    match scenario:
        case "cargo-build-medium-cold":
            return "cold"
        case "Windows":
            return "win"
        case _:
            return "other"

# stringly: edge
def parse_host(runner_os: str, ref: str) -> bool:
    return runner_os == "Windows" and ref == "refs/heads/main"
"""
    hits = LINT.scan_text(src)
    assert [(h.line, h.rule) for h in hits] == [
        (3, "STR001"),
        (5, "STR001"),
        (8, "STR001"),
        (10, "STR001"),
    ]


def test_str002_catches_closed_set_dataclass_fields() -> None:
    src = """
from dataclasses import dataclass

@dataclass(frozen=True)
class Record:
    mode: str
    label: str  # "alpha" | "beta"
    name: str
"""
    hits = LINT.scan_text(src)
    assert [(h.line, h.rule) for h in hits] == [(6, "STR002"), (7, "STR002")]


def test_str003_catches_enum_value_outside_edge_and_exempts_env_key() -> None:
    src = """
from enum import Enum

class Mode(Enum):
    FAST = "fast"

def bad() -> str:
    return Mode.FAST.value

def ok_env() -> str:
    return EnvKey.CI.value
"""
    hits = LINT.scan_text(src, known_enums={"Mode", "EnvKey"})
    assert [(h.line, h.rule) for h in hits] == [(8, "STR003")]


def test_str004_and_str005_and_ok_escape() -> None:
    src = """
from enum import StrEnum
from typing import Literal

ModeLit = Literal["a", "b"]

class BadEnum(StrEnum):
    A = "a"

def f(x: str) -> bool:
    return x == "tag"  # stringly-ok: deliberate wire check
"""
    hits = LINT.scan_text(src)
    assert [(h.line, h.rule) for h in hits] == [
        (5, "STR004"),
        (7, "STR005"),
        (11, "OK"),
    ]


def test_baseline_ratchet_catches_growth_and_staleness_and_base_raises() -> None:
    res = LINT.check(
        LINT.CountsTable(files={"ci/a.py": {"STR001": 2}, "ci/new.py": {"STR004": 1}}),
        LINT.CountsTable(files={"ci/a.py": {"STR001": 1}, "ci/b.py": {"STR001": 3}}),
    )
    # Permanent zero-tolerance mode rejects all current hits and all baseline entries.
    assert len(res.violations) == 4
    assert res.stale == ()

    raised = LINT.ratchet_against_base(
        LINT.CountsTable(
            files={"ci/a.py": {"STR001": 2}, "ci/added.py": {"STR001": 1}}
        ),
        LINT.CountsTable(files={"ci/a.py": {"STR001": 1}}),
    )
    assert len(raised) == 2

    shrunk = LINT.updated_baseline(
        LINT.CountsTable(files={"ci/a.py": {"STR001": 1}, "ci/new.py": {"STR001": 5}}),
        LINT.CountsTable(files={"ci/a.py": {"STR001": 3}, "ci/b.py": {"STR001": 1}}),
    )
    assert shrunk.files == {}


def test_zero_tolerance_forbids_all_rules_and_prefixes() -> None:
    # RED: findings or baseline entries for any rule or prefix always fail.
    for path, rule in (
        ("src/soldr/__init__.py", "STR001"),
        ("bench/hit_counts.py", "STR001"),
        (".github/actions/setup-soldr/ensure_soldr.py", "STR001"),
        (".github/actions/setup-soldr/ensure_soldr.py", "OK"),
        (".github/scripts/example.py", "STR001"),
        ("ci/example.py", "STR001"),
        ("ci/example.py", "OK"),
        ("ci/example.py", "STR002"),
        ("ci/example.py", "STR003"),
        ("ci/example.py", "STR004"),
        ("ci/example.py", "STR005"),
    ):
        table = LINT.CountsTable(files={path: {rule: 1}})
        res_both = LINT.check(table, table)
        assert len(res_both.violations) == 2, (path, rule, res_both)
        res_baseline_only = LINT.check(LINT.CountsTable(files={}), table)
        assert len(res_baseline_only.violations) == 1, (path, rule, res_baseline_only)
        assert LINT.updated_baseline(table, table).files == {}

    # GREEN: clean tree with empty baseline passes.
    empty = LINT.CountsTable(files={})
    assert LINT.check(empty, empty) == LINT.CheckResult(violations=(), stale=())


def test_repo_baseline_deleted_and_zero_findings() -> None:
    """soldr#5753 (BR-6): baseline JSON deleted and entire repo has 0 findings."""
    assert not (REPO_ROOT / LINT.BASELINE_REL).exists()
    allowlist = LINT.load_allowlist(
        (REPO_ROOT / LINT.ALLOWLIST_REL).read_text(encoding="utf-8")
        if (REPO_ROOT / LINT.ALLOWLIST_REL).exists()
        else None
    )
    found = asyncio.run(LINT.scan(REPO_ROOT, allowlist))
    assert found.by_file == {}
