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
        "uv run --no-project pytest tests/test_foo.py",
        "uv run --no-project --with pytest pytest tests/test_foo.py",
        "uv run --no-project python -m pytest",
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


def test_claude_and_codex_hooks_wire_tool_guard() -> None:
    claude = json.loads(
        (ROOT / ".claude" / "settings.json").read_text(encoding="utf-8")
    )
    codex = json.loads((ROOT / ".codex" / "hooks.json").read_text(encoding="utf-8"))
    assert "tool_guard.py" in json.dumps(claude["hooks"]["PreToolUse"])
    assert "tool_guard.py" in json.dumps(codex["hooks"]["PreToolUse"])
