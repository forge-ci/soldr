"""Unit tests for `.github/scripts/lint_stringly.py` (soldr#5131)."""

from __future__ import annotations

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
    assert len(res.violations) == 2
    assert res.stale == ("ci/b.py: STR001 3 -> 0",)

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
    assert shrunk.files == {"ci/a.py": {"STR001": 1}}


def test_zero_tolerance_forbids_src_soldr_bench_actions_and_str002_to_str005() -> None:
    # RED: findings or baseline entries in src/soldr/, bench/, .github/actions/,
    # or STR002..STR005 always fail, even when explicitly listed in the baseline.
    for path, rule in (
        ("src/soldr/__init__.py", "STR001"),
        ("bench/hit_counts.py", "STR001"),
        (".github/actions/setup-soldr/ensure_soldr.py", "STR001"),
        (".github/actions/setup-soldr/ensure_soldr.py", "OK"),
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

    # GREEN: clean src/soldr/, bench/, .github/actions/, and zero STR002..STR005 pass.
    clean = LINT.CountsTable(files={"ci/example.py": {"STR001": 1}})
    assert LINT.check(clean, clean) == LINT.CheckResult(violations=(), stale=())


def test_repo_baseline_has_no_github_actions_or_ci_str001_entries() -> None:
    """soldr#5551: .github/actions/ is zero-tolerance and ci/ has 0 STR001 hits."""
    baseline = LINT.load_baseline(
        (REPO_ROOT / LINT.BASELINE_REL).read_text(encoding="utf-8")
    )
    actions_entries = [p for p in baseline.files if p.startswith(".github/actions/")]
    assert actions_entries == []
    ci_str001 = [
        p
        for p, rules in baseline.files.items()
        if p.startswith("ci/") and rules.get("STR001", 0) > 0
    ]
    assert ci_str001 == []
