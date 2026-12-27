"""Tests for `.claude/hooks/tool_guard.py` PreToolUse policy (soldr#4811)."""

from __future__ import annotations

import json
from pathlib import Path

import pytest
from conftest import load_script_module

ROOT = Path(__file__).resolve().parents[1]


def _guard():
    return load_script_module(
        ROOT / ".claude" / "hooks" / "tool_guard.py", "tool_guard"
    )


@pytest.mark.parametrize(
    "command",
    [
        "soldr cargo test",
        "soldr cargo test -p soldr-cli",
        "soldr cargo nextest run",
        "soldr nextest run",
        "soldr ci-test",
        "pytest tests/test_foo.py",
        "uv run --no-project pytest",
        "uv run --no-project pytest tests",
        "uv run --no-sync pytest -n auto tests -v",
        "uv run --no-project pytest tests/test_tool_guard.py tests",
        "uv run --no-project --with pytest pytest -k guard",
        "uv run --no-project pytest tests/test_*.py",
        "uv run --no-project pytest tests/test_foo.py $(ls tests/test_*.py)",
        "uv run --no-project python -m pytest",
        "uv run --no-project -m pytest tests",
        "uv run --no-project --with pytest python -m pytest tests/ -q",
        "./test",
        "ci/workspace_test.py",
        "uv run --no-project python ci/workspace_test.py",
    ],
)
def test_denies_direct_test_runners(command: str) -> None:
    guard = _guard()
    result = guard.check_command(command)
    assert result is not None, f"expected deny for {command!r}"
    _, reason = result
    assert "soldr test" in reason


@pytest.mark.parametrize(
    "command",
    [
        "soldr test",
        "soldr test -p soldr-daemon",
        "soldr test -E 'test(/^broker::/)'",
        "soldr test -- --nocapture",
        "SOLDR_TEST_FORCE=1 soldr test",
        "soldr cargo build",
        "soldr lint",
        "uv run --no-project python ci/gen_env_keys_py.py",
    ],
)
def test_allows_soldr_test_and_non_test_commands(command: str) -> None:
    guard = _guard()
    assert guard.check_command(command) is None, f"unexpected deny for {command!r}"


@pytest.mark.parametrize(
    "command",
    [
        "uv run --no-sync pytest tests/test_forge_env.py -k probe",
        "uv run --no-project pytest tests/test_foo.py::test_one",
        "uv run --no-project --with pytest pytest tests/test_foo.py",
        "uv run --no-project --with pytest python -m pytest tests/test_foo.py -q",
        "uv run --no-project --with pytest -m pytest tests/test_foo.py",
        "uv run --no-project pytest -q .github/scripts/test_audit_policy.py | tail -5",
        "uv run --no-project pytest tests/test_foo.py 2>&1 | tail -5",
    ],
)
def test_allows_focused_pytest_file_runs(command: str) -> None:
    """soldr#5203: `soldr test` has no filtered Python run, so named files may."""
    guard = _guard()
    assert guard.check_command(command) is None, f"unexpected deny for {command!r}"


def test_focused_pytest_still_needs_the_uv_rebuild_guard() -> None:
    result = _guard().check_command("uv run pytest tests/test_foo.py")
    assert result is not None
    assert result[0] == "uv run"


def test_claude_and_codex_hooks_wire_tool_guard() -> None:
    claude = json.loads(
        (ROOT / ".claude" / "settings.json").read_text(encoding="utf-8")
    )
    codex = json.loads((ROOT / ".codex" / "hooks.json").read_text(encoding="utf-8"))
    assert "tool_guard.py" in json.dumps(claude["hooks"]["PreToolUse"])
    assert "tool_guard.py" in json.dumps(codex["hooks"]["PreToolUse"])


@pytest.mark.parametrize(
    "command",
    [
        "soldr --no-cache cargo build",
        "soldr build --no-cache --target x86_64-unknown-linux-gnu",
        "soldr cargo --no-cache check",
        "uv run --no-project soldr --no-cache cargo build",
        "SOLDR_CACHE_ENABLED=0 soldr cargo build",
        "SOLDR_CACHE_ENABLED=false soldr test",
        "export SOLDR_CACHE_ENABLED=0",
        "env SOLDR_CACHE_ENABLED=0 soldr cargo build",
    ],
)
def test_denies_soldr_no_cache_and_cache_disabled_env(command: str) -> None:
    result = _guard().check_command(command)
    assert result is not None, f"expected deny for {command!r}"
    _, reason = result
    assert "tests only" in reason
    assert "root cause" in reason


@pytest.mark.parametrize(
    "command",
    [
        "soldr --no-cache-states cargo build",
        "apk add --no-cache gcc musl-dev",
        "docker build --no-cache -f Dockerfile .",
        "uv pip install --no-cache-dir pytest",
        "SOLDR_CACHE_ENABLED=1 soldr cargo build",
    ],
)
def test_allows_unrelated_no_cache_flags(command: str) -> None:
    assert _guard().check_command(command) is None, f"unexpected deny for {command!r}"
