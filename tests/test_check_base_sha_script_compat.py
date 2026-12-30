"""Tests for `.github/scripts/check_base_sha_script_compat.py` (soldr#5463)."""

from __future__ import annotations

import asyncio
from pathlib import Path

import pytest
from conftest import commit_all, git, load_script_module

ROOT = Path(__file__).resolve().parents[1]
SCRIPT = ROOT / ".github" / "scripts" / "check_base_sha_script_compat.py"


@pytest.fixture(scope="module")
def mod():
    return load_script_module(SCRIPT, "check_base_sha_script_compat")


def _write(repo: Path, rel: str, content: str) -> None:
    path = repo / rel
    path.parent.mkdir(parents=True, exist_ok=True)
    path.write_text(content, encoding="utf-8")


BASE_SCRIPT = """\
import argparse

def main() -> int:
    parser = argparse.ArgumentParser()
    parser.add_argument("--mode", required=True)
    parser.add_argument("--verbose", action=argparse.BooleanOptionalAction)
    parser.parse_args()
    return 0
"""

HEAD_SCRIPT_WITH_NEW_FLAG = """\
import argparse

def main() -> int:
    parser = argparse.ArgumentParser()
    parser.add_argument("--mode", required=True)
    parser.add_argument("--verbose", action=argparse.BooleanOptionalAction)
    parser.add_argument("--new-head-only-flag", action="store_true")
    parser.parse_args()
    return 0
"""


def test_real_repo_passes_and_covers_all_base_sha_sites(mod) -> None:
    invocations = []
    for wf in sorted((ROOT / ".github" / "workflows").glob("*.yml")):
        invocations.extend(
            mod.scan_workflow_invocations(
                wf.relative_to(ROOT).as_posix(), wf.read_text(encoding="utf-8")
            )
        )
    scripts_seen = {inv.script_rel for inv in invocations}
    assert ".github/scripts/ci_event.py" in scripts_seen
    assert ".github/scripts/forge_route.py" in scripts_seen
    assert {
        inv.subcommand
        for inv in invocations
        if inv.script_rel == ".github/scripts/prefetch_proof_blobs.py"
    } == {"resolve-head", "prepare-pr", "prefetch"}
    assert ".github/scripts/ci_mode.py" in scripts_seen
    assert ".github/scripts/ci_plan.py" in scripts_seen
    assert ".github/scripts/ci_full_coverage.py" in scripts_seen
    assert ".github/scripts/ci_summary.py" in scripts_seen
    assert ".github/scripts/check_cache_budget.py" in scripts_seen
    assert ".github/scripts/cache_budget_plan.py" in scripts_seen
    assert asyncio.run(mod.check_repo(ROOT, base_ref=None)) == []


def test_script_dir_is_resolved_only_in_its_own_step(mod, tmp_path: Path) -> None:
    _write(tmp_path, ".github/scripts/tool.py", BASE_SCRIPT)
    _write(
        tmp_path,
        ".github/workflows/ci.yml",
        """\
jobs:
  check:
    steps:
      - uses: actions/checkout@abc123
        with:
          ref: ${{ github.event.pull_request.base.sha }}
          path: .ci-selector
      - env:
          PLANNER: ${{ fromJSON(steps.edge.outputs.event).script_dir }}
        run: python3 "${PLANNER}/tool.py" --head-only-option
      - run: python3 "$PLANNER/tool.py" --unrelated
""",
    )
    violations = asyncio.run(mod.check_repo(tmp_path, base_ref=None))
    assert len(violations) == 1
    assert violations[0].violation is mod.ViolationKind.UNKNOWN_FLAG
    assert "--head-only-option" in violations[0].detail


def test_unknown_flag_in_base_sha_workflow_fails(mod, tmp_path: Path) -> None:
    _write(tmp_path, ".github/scripts/tool.py", BASE_SCRIPT)
    _write(
        tmp_path,
        ".github/workflows/ci.yml",
        """\
name: CI
on: pull_request
jobs:
  check:
    runs-on: ubuntu-24.04
    steps:
      - uses: actions/checkout@abc123
        with:
          ref: ${{ github.event.pull_request.base.sha || github.sha }}
      - run: python3 .github/scripts/tool.py --mode pr --nonexistent-flag
""",
    )
    violations = asyncio.run(mod.check_repo(tmp_path, base_ref=None))
    assert len(violations) == 1
    assert violations[0].violation is mod.ViolationKind.UNKNOWN_FLAG
    assert "--nonexistent-flag" in violations[0].detail


def test_boolean_optional_action_and_bash_array_args_are_accepted(
    mod, tmp_path: Path
) -> None:
    _write(tmp_path, ".github/scripts/tool.py", BASE_SCRIPT)
    _write(
        tmp_path,
        ".github/workflows/ci.yml",
        """\
name: CI
on: pull_request
jobs:
  check:
    runs-on: ubuntu-24.04
    steps:
      - uses: actions/checkout@abc123
        with:
          ref: ${{ github.event.pull_request.base.sha || github.sha }}
      - run: |
          args=(--mode pr)
          if true; then args+=(--no-verbose); fi
          python3 .github/scripts/tool.py "${args[@]}"
""",
    )
    assert asyncio.run(mod.check_repo(tmp_path, base_ref=None)) == []


def test_missing_from_sparse_checkout_fails(mod, tmp_path: Path) -> None:
    _write(tmp_path, ".github/scripts/tool.py", BASE_SCRIPT)
    _write(
        tmp_path,
        ".github/workflows/ci.yml",
        """\
name: CI
on: pull_request
jobs:
  check:
    runs-on: ubuntu-24.04
    steps:
      - uses: actions/checkout@abc123
        with:
          ref: ${{ github.event.pull_request.base.sha || github.sha }}
          path: .ci-selector
          sparse-checkout: |
            .github/scripts/other.py
      - run: python3 .ci-selector/.github/scripts/tool.py --mode pr
""",
    )
    violations = asyncio.run(mod.check_repo(tmp_path, base_ref=None))
    assert len(violations) == 1
    assert violations[0].violation is mod.ViolationKind.MISSING_SPARSE


def test_head_only_flag_passed_to_base_sha_checkout_fails_red_then_passes_when_probed(
    mod, repo: Path
) -> None:
    """RED -> GREEN: adding a flag in HEAD and passing it to a base.sha checkout fails
    until guarded with a `--help` feature probe (or landed in base first)."""
    workflow_unprobed = """\
name: CI
on: pull_request
jobs:
  selector:
    runs-on: ubuntu-24.04
    steps:
      - uses: actions/checkout@abc123
        with:
          ref: ${{ github.event.pull_request.base.sha || github.sha }}
          path: .ci-selector
      - run: python3 .ci-selector/.github/scripts/tool.py --mode pr --new-head-only-flag
"""
    _write(repo, ".github/scripts/tool.py", BASE_SCRIPT)
    _write(
        repo,
        ".github/workflows/ci.yml",
        workflow_unprobed.replace(" --new-head-only-flag", ""),
    )
    commit_all(repo, "base")

    git(repo, "checkout", "-q", "-b", "topic")
    _write(repo, ".github/scripts/tool.py", HEAD_SCRIPT_WITH_NEW_FLAG)
    _write(repo, ".github/workflows/ci.yml", workflow_unprobed)
    commit_all(repo, "add head-only flag to base.sha workflow")

    # RED: unprobed head-only flag fails against base commit `main`.
    violations = asyncio.run(mod.check_repo(repo, base_ref="main"))
    assert len(violations) == 1
    assert violations[0].violation is mod.ViolationKind.BASE_SKEW_FLAG
    assert "--new-head-only-flag" in violations[0].detail

    # GREEN: guarding with a `--help` feature probe is accepted.
    workflow_probed = """\
name: CI
on: pull_request
jobs:
  selector:
    runs-on: ubuntu-24.04
    steps:
      - uses: actions/checkout@abc123
        with:
          ref: ${{ github.event.pull_request.base.sha || github.sha }}
          path: .ci-selector
      - run: |
          if python3 .ci-selector/.github/scripts/tool.py --help >/dev/null 2>&1; then
            python3 .ci-selector/.github/scripts/tool.py --mode pr --new-head-only-flag
          fi
"""
    _write(repo, ".github/workflows/ci.yml", workflow_probed)
    assert asyncio.run(mod.check_repo(repo, base_ref="main")) == []


def test_default_branch_checkout_also_enforces_base_compat(mod, repo: Path) -> None:
    _write(repo, ".github/scripts/tool.py", BASE_SCRIPT)
    _write(
        repo,
        ".github/workflows/cleanup.yml",
        """\
name: Cleanup
on: pull_request
jobs:
  clean:
    runs-on: ubuntu-24.04
    steps:
      - uses: actions/checkout@abc123
        with:
          ref: ${{ github.event.repository.default_branch }}
      - run: python3 .github/scripts/tool.py --mode pr
""",
    )
    commit_all(repo, "base")

    git(repo, "checkout", "-q", "-b", "topic")
    _write(repo, ".github/scripts/tool.py", HEAD_SCRIPT_WITH_NEW_FLAG)
    _write(
        repo,
        ".github/workflows/cleanup.yml",
        """\
name: Cleanup
on: pull_request
jobs:
  clean:
    runs-on: ubuntu-24.04
    steps:
      - uses: actions/checkout@abc123
        with:
          ref: ${{ github.event.repository.default_branch }}
      - run: python3 .github/scripts/tool.py --mode pr --new-head-only-flag
""",
    )
    commit_all(repo, "head-only flag on default_branch checkout")

    violations = asyncio.run(mod.check_repo(repo, base_ref="main"))
    assert len(violations) == 1
    assert violations[0].violation is mod.ViolationKind.BASE_SKEW_FLAG
    assert "default_branch" in violations[0].detail


def test_subcommand_validation_catches_unknown_subcommand_and_flag(
    mod, tmp_path: Path
) -> None:
    script = """\
import argparse

def main() -> int:
    parser = argparse.ArgumentParser()
    sub = parser.add_subparsers(dest="cmd")
    p_purge = sub.add_parser("purge-prefix")
    p_purge.add_argument("--prefix", required=True)
    p_purge.add_argument("--oidc", action="store_true")
    parser.parse_args()
    return 0
"""
    _write(tmp_path, ".github/scripts/transfer.py", script)
    _write(
        tmp_path,
        ".github/workflows/ci.yml",
        """\
name: CI
on: pull_request
jobs:
  summary:
    runs-on: ubuntu-24.04
    steps:
      - uses: actions/checkout@abc123
        with:
          ref: ${{ github.event.pull_request.base.sha || github.sha }}
      - run: python3 .github/scripts/transfer.py purge-prefix --prefix a/ --bad-flag
      - run: python3 .github/scripts/transfer.py unknown-cmd --prefix a/
""",
    )
    violations = asyncio.run(mod.check_repo(tmp_path, base_ref=None))
    kinds = {v.violation for v in violations}
    assert kinds == {
        mod.ViolationKind.UNKNOWN_FLAG,
        mod.ViolationKind.UNKNOWN_SUBCOMMAND,
    }
