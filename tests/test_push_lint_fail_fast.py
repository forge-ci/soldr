"""Fast static/policy checks fail fast before heavy Rust lint runs (soldr#4531)."""

from __future__ import annotations

import sys
from collections.abc import Awaitable, Callable
from pathlib import Path
from typing import TYPE_CHECKING, NoReturn

import pytest
from conftest import load_script_module

ROOT = Path(__file__).resolve().parents[1]

if TYPE_CHECKING:
    import push_lint
else:
    push_lint = load_script_module(ROOT / "ci" / "push_lint.py", "soldr_push_lint_test")


def _isolate_push_env(monkeypatch: pytest.MonkeyPatch) -> None:
    # soldr#5555: isolate ambient push/remote env vars so unit tests cannot
    # bypass the attest-plan mock and spawn a real `soldr lint` subprocess.
    for key in (
        "SOLDR_REMOTE_ONLY",
        "SOLDR_PUSH_REQUIRE_ATTEST_PLAN",
        "SOLDR_PUSH_LEGACY_FANOUT",
        "SOLDR_PUSH_PYTHON_TESTS",
    ):
        monkeypatch.delenv(key, raising=False)


def _supports(value: bool) -> push_lint.SupportsAttestPlan:
    async def supports(
        _root: Path,
        /,
        *,
        with_python_tests: bool,
        python_changed: bool,
        which: push_lint.WhichFn,
        client_factory: push_lint.SoldrClientFactory,
    ) -> bool:
        return value

    return supports


def _can_use(value: bool) -> push_lint.CanUseUnchanged:
    async def can_use(
        _repo: Path, _base: str, _head: str, /, *, check_clean: bool = False
    ) -> bool:
        return value

    return can_use


def _gate(events: list[str], label: str, value: int) -> push_lint.LocalGateRunner:
    async def gate(argv: list[str], /, *, base_ref: str | None = None) -> int:
        events.append(label)
        return value

    return gate


def _python_lane(
    events: list[str], label: str, value: int
) -> Callable[[push_lint.LocalGateRunner], Awaitable[int]]:
    async def lane(_run_gate: push_lint.LocalGateRunner, /) -> int:
        events.append(label)
        return value

    return lane


def _rust_lane(
    events: list[str], label: str, value: int
) -> Callable[[], Awaitable[int]]:
    async def lane() -> int:
        events.append(label)
        return value

    return lane


def _unexpected_lane(
    label: str,
) -> Callable[[push_lint.LocalGateRunner], Awaitable[int]]:
    async def lane(_run_gate: push_lint.LocalGateRunner, /) -> int:
        raise AssertionError(f"unexpected {label} in push_lint unit test")

    return lane


def _unexpected_rust_lane() -> Callable[[], Awaitable[int]]:
    async def lane() -> int:
        raise AssertionError("unexpected rust lint in push_lint unit test")

    return lane


def _forbid_soldr_client(_options: object, /) -> NoReturn:
    raise AssertionError(
        f"unexpected real Soldr client in push_lint unit test: {_options!r}"
    )


class _GateRecorder:
    def __init__(self) -> None:
        self.argvs: list[list[str]] = []

    async def __call__(self, argv: list[str], /, *, base_ref: str | None = None) -> int:
        self.argvs.append(argv)
        return 0


def _deps(
    *,
    run_local_gate: push_lint.LocalGateRunner,
    run_python_lint: Callable[[push_lint.LocalGateRunner], Awaitable[int]],
    run_python_tests: Callable[[push_lint.LocalGateRunner], Awaitable[int]],
    run_rust_lint: Callable[[], Awaitable[int]],
) -> push_lint.PushLintDeps:
    """Guards that never touch Soldr, attestation stubs, and the given lanes."""
    return push_lint.PushLintDeps(
        run_local_gate=run_local_gate,
        run_python_lint=run_python_lint,
        run_python_tests=run_python_tests,
        run_rust_lint=run_rust_lint,
        supports_attest_plan=_supports(False),
        can_use_rust_unchanged=_can_use(False),
        can_use_python_tests_unchanged=_can_use(True),
        soldr_client=_forbid_soldr_client,
    )


def test_push_lint_skips_rust_when_policy_guards_fail(
    monkeypatch: pytest.MonkeyPatch,
) -> None:
    _isolate_push_env(monkeypatch)
    rust_calls: list[str] = []
    deps = _deps(
        run_local_gate=_gate([], "guards", 1),
        run_python_lint=_python_lane([], "python", 0),
        run_python_tests=_unexpected_lane("python tests"),
        run_rust_lint=_rust_lane(rust_calls, "rust", 0),
    )

    assert push_lint.run_lint("abc123", python_changed=True, deps=deps) == 1
    assert rust_calls == []


def test_push_lint_skips_rust_when_python_lint_fails(
    monkeypatch: pytest.MonkeyPatch,
) -> None:
    _isolate_push_env(monkeypatch)
    rust_calls: list[str] = []
    deps = _deps(
        run_local_gate=_gate([], "guards", 0),
        run_python_lint=_python_lane([], "python", 2),
        run_python_tests=_unexpected_lane("python tests"),
        run_rust_lint=_rust_lane(rust_calls, "rust", 0),
    )

    assert push_lint.run_lint("abc123", python_changed=True, deps=deps) == 2
    assert rust_calls == []


def test_push_lint_skips_rust_when_guards_fail_and_python_unchanged(
    monkeypatch: pytest.MonkeyPatch,
) -> None:
    _isolate_push_env(monkeypatch)
    called: list[str] = []
    deps = _deps(
        run_local_gate=_gate([], "guards", 1),
        run_python_lint=_python_lane(called, "python", 0),
        run_python_tests=_unexpected_lane("python tests"),
        run_rust_lint=_rust_lane(called, "rust", 0),
    )

    assert push_lint.run_lint("abc123", python_changed=False, deps=deps) == 1
    assert called == []


def test_push_lint_runs_rust_after_fast_checks_pass(
    monkeypatch: pytest.MonkeyPatch,
) -> None:
    _isolate_push_env(monkeypatch)
    order: list[str] = []
    deps = _deps(
        run_local_gate=_gate(order, "guards", 0),
        run_python_lint=_python_lane(order, "python", 0),
        run_python_tests=_unexpected_lane("python tests"),
        run_rust_lint=_rust_lane(order, "rust", 0),
    )

    assert push_lint.run_lint("abc123", python_changed=True, deps=deps) == 0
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

    _isolate_push_env(monkeypatch)
    rust_calls: list[str] = []
    deps = _deps(
        run_local_gate=_gate([], "guards", 0),
        run_python_lint=_python_lane([], "python", 2),
        run_python_tests=_unexpected_lane("python tests"),
        run_rust_lint=_rust_lane(rust_calls, "rust", 0),
    )

    assert push_lint.run_lint("abc123", python_changed=True, deps=deps) == 2
    assert rust_calls == []

    deps = _deps(
        run_local_gate=_gate([], "guards", 0),
        run_python_lint=_python_lane([], "python", 0),
        run_python_tests=_unexpected_lane("python tests"),
        run_rust_lint=_rust_lane(rust_calls, "rust", 0),
    )
    assert push_lint.run_lint("abc123", python_changed=True, deps=deps) == 0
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
    _isolate_push_env(monkeypatch)
    gate = _GateRecorder()
    deps = _deps(
        run_local_gate=gate,
        run_python_lint=push_lint.run_python_lint,
        run_python_tests=push_lint.run_python_tests,
        run_rust_lint=_unexpected_rust_lane(),
    )

    assert (
        push_lint.run_lint(
            "abc123", True, with_python_tests=True, rust_unchanged=True, deps=deps
        )
        == 0
    )
    assert gate.argvs == [
        ["--lane", "guards"],
        ["--lane", "py-static"],
        ["--lane", "python-tests"],
    ]
