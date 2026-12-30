"""Fast static/policy checks fail fast before heavy Rust lint runs (soldr#4531)."""

from __future__ import annotations

import sys
from pathlib import Path
from typing import Any
from unittest.mock import AsyncMock

import pytest
from conftest import load_script_module

ROOT = Path(__file__).resolve().parents[1]


def _load_push_lint(monkeypatch: pytest.MonkeyPatch) -> Any:
    monkeypatch.syspath_prepend(str(ROOT / "ci"))
    # soldr#5555: isolate ambient push/remote env vars so unit tests cannot
    # bypass the attest-plan mock and spawn a real `soldr lint` subprocess.
    for key in (
        "SOLDR_REMOTE_ONLY",
        "SOLDR_PUSH_REQUIRE_ATTEST_PLAN",
        "SOLDR_PUSH_LEGACY_FANOUT",
        "SOLDR_PUSH_PYTHON_TESTS",
    ):
        monkeypatch.delenv(key, raising=False)
    mod = load_script_module(ROOT / "ci" / "push_lint.py", "soldr_push_lint_test")
    monkeypatch.setattr(
        mod,
        "soldr_supports_attest_plan",
        AsyncMock(side_effect=lambda _root, **_kw: False),
    )
    monkeypatch.setattr(
        mod.rust_attestation,
        "can_use_rust_unchanged",
        AsyncMock(return_value=False),
    )
    monkeypatch.setattr(
        mod.python_test_attestation,
        "can_use_python_tests_unchanged",
        AsyncMock(return_value=True),
    )

    def _forbid_subprocess(*args: object, **kwargs: object) -> Any:
        raise AssertionError(
            f"unexpected real Soldr client in push_lint unit test: {args!r} {kwargs!r}"
        )

    monkeypatch.setattr(mod, "AsyncSoldrClient", _forbid_subprocess)
    return mod


def test_push_lint_skips_rust_when_policy_guards_fail(
    monkeypatch: pytest.MonkeyPatch,
) -> None:
    mod = _load_push_lint(monkeypatch)
    rust_calls: list[str] = []

    monkeypatch.setattr(mod.local_gate, "main_async", AsyncMock(return_value=1))
    monkeypatch.setattr(mod, "run_python_lint", AsyncMock(return_value=0))
    monkeypatch.setattr(
        mod,
        "run_rust_lint_async",
        AsyncMock(side_effect=lambda: (rust_calls.append("rust"), 0)[1]),
    )

    assert mod.run_lint("abc123", python_changed=True) == 1
    assert rust_calls == []


def test_push_lint_skips_rust_when_python_lint_fails(
    monkeypatch: pytest.MonkeyPatch,
) -> None:
    mod = _load_push_lint(monkeypatch)
    rust_calls: list[str] = []

    monkeypatch.setattr(mod.local_gate, "main_async", AsyncMock(return_value=0))
    monkeypatch.setattr(mod, "run_python_lint", AsyncMock(return_value=2))
    monkeypatch.setattr(
        mod,
        "run_rust_lint_async",
        AsyncMock(side_effect=lambda: (rust_calls.append("rust"), 0)[1]),
    )

    assert mod.run_lint("abc123", python_changed=True) == 2
    assert rust_calls == []


def test_push_lint_skips_rust_when_guards_fail_and_python_unchanged(
    monkeypatch: pytest.MonkeyPatch,
) -> None:
    mod = _load_push_lint(monkeypatch)
    called: list[str] = []

    monkeypatch.setattr(mod.local_gate, "main_async", AsyncMock(return_value=1))
    monkeypatch.setattr(
        mod,
        "run_python_lint",
        AsyncMock(side_effect=lambda: (called.append("python"), 0)[1]),
    )
    monkeypatch.setattr(
        mod,
        "run_rust_lint_async",
        AsyncMock(side_effect=lambda: (called.append("rust"), 0)[1]),
    )

    assert mod.run_lint("abc123", python_changed=False) == 1
    assert called == []


def test_push_lint_runs_rust_after_fast_checks_pass(
    monkeypatch: pytest.MonkeyPatch,
) -> None:
    mod = _load_push_lint(monkeypatch)
    order: list[str] = []

    def fake_guards(*_args: object, **_kwargs: object) -> int:
        order.append("guards")
        return 0

    def fake_python() -> int:
        order.append("python")
        return 0

    def fake_rust() -> int:
        order.append("rust")
        return 0

    monkeypatch.setattr(
        mod.local_gate, "main_async", AsyncMock(side_effect=fake_guards)
    )
    monkeypatch.setattr(mod, "run_python_lint", AsyncMock(side_effect=fake_python))
    monkeypatch.setattr(mod, "run_rust_lint_async", AsyncMock(side_effect=fake_rust))

    assert mod.run_lint("abc123", python_changed=True) == 0
    assert order[-1] == "rust"
    assert set(order[:2]) == {"guards", "python"}


def test_push_lint_fail_fast_isolated_from_ambient_remote_and_attest_env(
    monkeypatch: pytest.MonkeyPatch,
) -> None:
    """soldr#5555: ambient SOLDR_REMOTE_ONLY=1 / SOLDR_PUSH_REQUIRE_ATTEST_PLAN=1
    must never bypass the mock and spawn a real host `soldr` subprocess."""
    monkeypatch.setenv("SOLDR_REMOTE_ONLY", "1")
    monkeypatch.setenv("SOLDR_PUSH_REQUIRE_ATTEST_PLAN", "1")
    monkeypatch.setenv("SOLDR_PUSH_LEGACY_FANOUT", "0")
    monkeypatch.setenv("SOLDR_PUSH_PYTHON_TESTS", "1")

    mod = _load_push_lint(monkeypatch)
    rust_calls: list[str] = []

    monkeypatch.setattr(mod.local_gate, "main_async", AsyncMock(return_value=0))
    monkeypatch.setattr(mod, "run_python_lint", AsyncMock(return_value=2))
    monkeypatch.setattr(
        mod,
        "run_rust_lint_async",
        AsyncMock(side_effect=lambda: (rust_calls.append("rust"), 0)[1]),
    )

    assert mod.run_lint("abc123", python_changed=True) == 2
    assert rust_calls == []

    monkeypatch.setattr(mod, "run_python_lint", AsyncMock(return_value=0))
    assert mod.run_lint("abc123", python_changed=True) == 0
    assert rust_calls == ["rust"]


def test_local_gate_skips_exclusive_checks_after_parallel_failure(
    monkeypatch: pytest.MonkeyPatch,
    tmp_path: Path,
    capsys: pytest.CaptureFixture[str],
) -> None:
    gate = load_script_module(ROOT / "ci" / "local_gate.py", "soldr_local_gate_ff")
    marker = tmp_path / "exclusive-ran.txt"
    fast_fail = gate.Check(
        "fast parallel failure",
        (sys.executable, "-c", "import sys; sys.exit(1)"),
        gate.Lane.GUARDS,
    )
    heavy_exclusive = gate.Check(
        "heavy exclusive check",
        (
            sys.executable,
            "-c",
            f"from pathlib import Path; Path({str(marker)!r}).write_text('ran')",
        ),
        gate.Lane.RUST,
        exclusive=True,
    )
    monkeypatch.setattr(gate, "checks", lambda *_a, **_kw: [fast_fail, heavy_exclusive])
    monkeypatch.setattr(gate, "prepare_log_dir", lambda: tmp_path / "logs")

    code = gate.main(["--lane", "all"], base_ref="origin/main")
    captured = capsys.readouterr()

    assert code == 1
    assert not marker.exists()
    assert "skip 1 exclusive check(s) after parallel failure" in captured.out


def test_local_gate_runs_exclusive_checks_when_parallel_checks_pass(
    monkeypatch: pytest.MonkeyPatch,
    tmp_path: Path,
) -> None:
    gate = load_script_module(ROOT / "ci" / "local_gate.py", "soldr_local_gate_ok")
    marker = tmp_path / "exclusive-ran.txt"
    fast_ok = gate.Check(
        "fast parallel ok",
        (sys.executable, "-c", "import sys; sys.exit(0)"),
        gate.Lane.GUARDS,
    )
    heavy_exclusive = gate.Check(
        "heavy exclusive check",
        (
            sys.executable,
            "-c",
            f"from pathlib import Path; Path({str(marker)!r}).write_text('ran')",
        ),
        gate.Lane.RUST,
        exclusive=True,
    )
    monkeypatch.setattr(gate, "checks", lambda *_a, **_kw: [fast_ok, heavy_exclusive])

    code = gate.main(["--lane", "all"], base_ref="origin/main")

    assert code == 0
    assert marker.read_text(encoding="utf-8") == "ran"


def test_legacy_fanout_awaits_local_gate_lanes(monkeypatch: pytest.MonkeyPatch) -> None:
    """Exercise the real lane wrappers inside the push event loop."""
    mod = _load_push_lint(monkeypatch)
    gate = AsyncMock(return_value=0)
    monkeypatch.setattr(mod.local_gate, "main_async", gate)

    assert (
        mod.run_lint("abc123", True, with_python_tests=True, rust_unchanged=True) == 0
    )
    assert [call.args[0] for call in gate.await_args_list] == [
        ["--lane", "guards"],
        ["--lane", "py-static"],
        ["--lane", "python-tests"],
    ]
