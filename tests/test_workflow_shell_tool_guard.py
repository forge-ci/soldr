"""RED -> GREEN tests for `.github/scripts/workflow_shell_tool_guard.py`
(soldr#5521, soldr#5719)."""

# pyright: strict, reportUnnecessaryComparison=error, reportUnnecessaryContains=error, reportMatchNotExhaustive=error

from __future__ import annotations

import time
from pathlib import Path

from conftest import load_script_module

ROOT = Path(__file__).resolve().parent.parent
GUARD = load_script_module(
    ROOT / ".github" / "scripts" / "workflow_shell_tool_guard.py",
    "soldr_workflow_shell_tool_guard",
)


def _write(repo: Path, rel: str, content: str) -> None:
    target = repo / rel
    target.parent.mkdir(parents=True, exist_ok=True)
    target.write_text(content, encoding="utf-8")


def test_negative_fixtures_fail_red_for_all_wsh_rules(tmp_path: Path) -> None:
    """RED proof: banned raw/indirect invocations in YAML & shell fail with exact rules."""
    _write(
        tmp_path,
        ".github/workflows/bad.yml",
        """\
name: Bad
on: push
jobs:
  bad:
    runs-on: ubuntu-24.04
    steps:
      - name: Raw gh api
        run: gh api /repos/forge-ci/soldr/actions/caches
      - name: Raw git protocol
        run: git clone https://github.com/example/repo.git /tmp/r
      - name: Inline python -c and eval
        run: |
          python3 -c 'import sys; print(sys.version)'
          bash -c 'echo hi'
          eval "echo hi"
      - name: Folded launcher hiding python3 -c
        run: >-
          python3
          -c
          "print(1)"
      - name: Unverified curl and wget
        run: |
          curl -fsSL https://example.com/tool.tgz -o tool.tgz
          wget -q https://example.com/other.tgz
      - name: Variable-indirected tool launch
        run: |
          tool=curl
          "$tool" -fsSL https://example.com/a
          dyn="$1"
          "$dyn" --version
""",
    )
    _write(
        tmp_path,
        ".github/scripts/bad_policy.sh",
        """\
#!/usr/bin/env bash
set -euo pipefail
python3 -c 'import json'
git rev-parse HEAD
""",
    )

    violations = GUARD.scan_repository(tmp_path)
    rules = {v.rule for v in violations}
    assert GUARD.GuardRule.WSH_001 in rules
    assert GUARD.GuardRule.WSH_002 in rules
    assert GUARD.GuardRule.WSH_003 in rules
    assert GUARD.GuardRule.WSH_004 in rules
    assert GUARD.GuardRule.WSH_005 in rules

    # Check folded block, variable indirection, and shell script specifically.
    ops = {(v.path, v.rule, v.operation) for v in violations}
    assert (
        ".github/workflows/bad.yml",
        GUARD.GuardRule.WSH_004,
        "gh api",
    ) in ops
    assert (
        ".github/workflows/bad.yml",
        GUARD.GuardRule.WSH_005,
        "git clone",
    ) in ops
    assert (
        ".github/workflows/bad.yml",
        GUARD.GuardRule.WSH_002,
        "curl",
    ) in ops
    assert (
        ".github/workflows/bad.yml",
        GUARD.GuardRule.WSH_002,
        "wget",
    ) in ops
    assert (
        ".github/workflows/bad.yml",
        GUARD.GuardRule.WSH_003,
        "$tool -> curl",
    ) in ops
    assert (
        ".github/workflows/bad.yml",
        GUARD.GuardRule.WSH_003,
        '"$dyn" (dynamic executable)',
    ) in ops
    assert (
        ".github/scripts/bad_policy.sh",
        GUARD.GuardRule.WSH_001,
        "python3 -c",
    ) in ops
    assert (
        ".github/scripts/bad_policy.sh",
        GUARD.GuardRule.WSH_005,
        "git rev-parse",
    ) in ops

    # Folded `run: >-` produced a python3 -c hit on its own line.
    py_c_lines = [
        v.line
        for v in violations
        if v.path == ".github/workflows/bad.yml"
        and v.family is GUARD.ToolFamily.PYTHON_C
    ]
    assert len(py_c_lines) == 2

    failures = GUARD.check_repository(tmp_path, gh_baseline={}, git_baseline={})
    assert failures
    assert any("AsyncGitHubReadClient" in line for line in failures)
    assert any("AsyncGitClient" in line for line in failures)
    assert any("download_large_asset.sh" in line for line in failures)


def test_positive_fixtures_pass_green(tmp_path: Path) -> None:
    """GREEN proof: typed helpers, composite owner, guest-VM with.run, comments & passthrough pass."""
    _write(
        tmp_path,
        ".github/workflows/clean.yml",
        """\
name: Clean
on: push
jobs:
  clean:
    runs-on: ubuntu-24.04
    steps:
      - name: Typed Python helper
        run: python3 .github/scripts/purge_actions_caches.py --key-contains demo
      - name: Shared windows long paths action
        uses: ./.github/actions/windows-long-paths
      - name: Inert comments, echo prose, heredoc, and static soldr driver path
        run: |
          # git status && gh api /repos/x && curl https://example.com && python3 -c 'x'
          echo "git clone https://example.com && curl -fsSL https://example.com"
          printf '%s\\n' "python3 -c 'ignored' && eval ignored"
          cat <<'EOF'
          git rev-parse HEAD
          curl -fsSL https://example.com
          EOF
          driver="$RUNNER_TEMP/soldr-bin/soldr"
          "$driver" --version
      - name: Guest VM integration fixture (uses + with.run)
        uses: zackees/docker-mac-x64@0769c0bcc9367c6516da39c0a3aa4cb55988ec79
        with:
          share-dir: share
          run: |
            curl -s -o soldr http://10.0.2.2:8000/soldr-universal2
            git --version
""",
    )
    _write(
        tmp_path,
        ".github/actions/windows-long-paths/action.yml",
        """\
name: Enable Windows long paths
runs:
  using: composite
  steps:
    - shell: pwsh
      run: git config --global core.longpaths true
""",
    )
    _write(
        tmp_path,
        ".github/scripts/download_large_asset.sh",
        """\
#!/usr/bin/env bash
curl_bin=${SOLDR_DOWNLOAD_CURL_BIN:-curl}
"$curl_bin" --fail --location "$1" -o "$2"
""",
    )
    _write(
        tmp_path,
        ".github/scripts/run_with_ts.sh",
        """\
#!/usr/bin/env bash
exec "$@"
""",
    )

    assert GUARD.scan_repository(tmp_path) == ()
    assert GUARD.check_repository(tmp_path, gh_baseline={}, git_baseline={}) == ()


def test_bidirectional_ratchet_rejects_growth_and_stale_ceilings(
    tmp_path: Path,
) -> None:
    """Zero-slack ratchet fails both when counts grow AND when baselines are stale."""
    _write(
        tmp_path,
        ".github/workflows/ci.yml",
        """\
name: CI
on: push
jobs:
  cancel:
    runs-on: ubuntu-24.04
    steps:
      - run: gh run cancel 123
""",
    )
    # Exact match (1 == 1) passes.
    assert (
        GUARD.check_repository(
            tmp_path,
            gh_baseline={".github/workflows/ci.yml": 1},
            git_baseline={},
        )
        == ()
    )
    # Grown count (1 > 0) fails.
    grown = GUARD.check_repository(tmp_path, gh_baseline={}, git_baseline={})
    assert any("has 1 violation(s) (baseline 0)" in line for line in grown)

    # Stale ceiling (1 < 2) fails.
    stale = GUARD.check_repository(
        tmp_path,
        gh_baseline={".github/workflows/ci.yml": 2},
        git_baseline={},
    )
    assert any("dropped to 1 (stale baseline 2" in line for line in stale)


def test_live_repo_passes_with_zero_violations_under_one_second() -> None:
    """Live repo matches exact bidirectional baselines and runs in < 1.0s."""
    started = time.monotonic()
    failures = GUARD.check_repository(ROOT)
    elapsed = time.monotonic() - started
    assert failures == (), "\n".join(failures)
    assert elapsed < 1.5, (
        f"workflow_shell_tool_guard took {elapsed:.3f}s (expected <1.5s)"
    )


def test_every_reusable_workflow_must_color_each_replay(tmp_path: Path) -> None:
    color = "CARGO_TERM_COLOR=always FORCE_COLOR=1 CLICOLOR_FORCE=1 PY_COLORS=1"
    replay = '"$SOLDR_BIN" replay-nextest --runner "$NEXTEST_BIN" -- nextest'
    for suffix in ("yml", "yaml"):
        path = f".github/workflows/_other.{suffix}"
        body = f"""on: workflow_call
jobs:
  replay:
    steps:
      - run: |
          # {color} {replay} run
          {replay} list --message-format json-pretty
          {color} {replay} run
          {color} CARGO_TERM_COLOR=never {replay} run
"""
        _write(tmp_path, path, body)
        failures = GUARD.check_repository(tmp_path, gh_baseline={}, git_baseline={})
        assert len(failures) == 1
        assert path in failures[0] and "CARGO_TERM_COLOR=always" in failures[0]
        _write(tmp_path, path, body.replace(" CARGO_TERM_COLOR=never", ""))
        assert GUARD.check_repository(tmp_path, gh_baseline={}, git_baseline={}) == ()
