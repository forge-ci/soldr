"""`./push` checks formatting before it attests Rust lint (soldr#5261)."""

# pyright: strict

from __future__ import annotations

import asyncio
import sys
from dataclasses import dataclass
from pathlib import Path
from types import ModuleType
from typing import Protocol, cast
from unittest.mock import AsyncMock

import pytest
from conftest import fake_tool_transport, load_script_module

ROOT = Path(__file__).resolve().parents[1]


class _PushLintModule(Protocol):
    importlib: ModuleType
    subprocess: ModuleType
    rust_attestation: ModuleType
    python_test_attestation: ModuleType

    def main(self) -> int: ...

    async def check_rustfmt(self) -> int: ...


@dataclass(frozen=True)
class _FakeGate:
    path: str


@dataclass(frozen=True)
class _FakeCommit:
    sha: str


@dataclass(frozen=True)
class _FakeResult:
    returncode: int


class _FakeGit:
    def is_clean(self) -> bool:
        return True


class _FakeRepo:
    def __init__(self, events: list[str], stamped: list[list[str]]) -> None:
        self.git = _FakeGit()
        self._events = events
        self._stamped = stamped

    def commit(self) -> _FakeCommit:
        return _FakeCommit(sha="head")

    def stamp(self, gates: list[str], *, secs: int) -> None:
        assert secs >= 0
        self._events.append("stamp")
        self._stamped.append(gates)


class _FakeProoft:
    def __init__(self, repo: _FakeRepo) -> None:
        self._repo = repo

    def open(self, _path: str) -> _FakeRepo:
        return self._repo


class _FakeRunner:
    def default_base(self, _repo: _FakeRepo, _remote: str) -> str:
        return "main"


class _FakePythonRule:
    PYTHON_UNCHANGED = _FakeGate(path="python/all/unchanged")

    def python_changed(self, _cwd: Path, _base: str, _sha: str) -> bool:
        return False


def _load_push_lint(
    monkeypatch: pytest.MonkeyPatch, module_name: str
) -> _PushLintModule:
    monkeypatch.setattr(sys, "path", [str(ROOT / "ci"), *sys.path])
    return cast(_PushLintModule, load_script_module("ci/push_lint.py", module_name))


_FakeModule = _FakeProoft | _FakeRunner | _FakePythonRule


@dataclass(frozen=True)
class _FakeModules:
    prooft: _FakeProoft
    runner: _FakeRunner
    python_rule: _FakePythonRule

    def lookup(self, name: str) -> _FakeModule:
        modules: dict[str, _FakeModule] = {
            "prooft": self.prooft,
            "prooft.runner": self.runner,
            "ci_lint.python_attestation": self.python_rule,
        }
        return modules[name]


def _install_fake_imports(
    monkeypatch: pytest.MonkeyPatch,
    push_lint: _PushLintModule,
    repo: _FakeRepo,
) -> None:
    fakes = _FakeModules(
        prooft=_FakeProoft(repo),
        runner=_FakeRunner(),
        python_rule=_FakePythonRule(),
    )

    monkeypatch.setattr(push_lint.importlib, "import_module", fakes.lookup)


@pytest.mark.parametrize("fmt_status", [0, 1])
def test_main_runs_rustfmt_before_lint_and_attests_only_when_it_passes(
    monkeypatch: pytest.MonkeyPatch, fmt_status: int
) -> None:
    push_lint = _load_push_lint(monkeypatch, "push_lint_rustfmt_test")
    events: list[str] = []
    stamped: list[list[str]] = []
    repo = _FakeRepo(events, stamped)
    _install_fake_imports(monkeypatch, push_lint, repo)

    def fake_fetch_base(_remote: str, _branch: str) -> str:
        return "base"

    def fake_rust_unchanged(
        _cwd: Path, _base: str, _head: str, *, check_clean: bool = False
    ) -> bool:
        assert check_clean is True
        return False

    def fake_run(cmd: list[str], *, cwd: Path, check: bool) -> _FakeResult:
        assert cmd == [
            "soldr",
            "lint",
            "rust",
            "--check",
            "--host-only",
            "--only",
            "fmt",
        ]
        assert cwd == Path.cwd()
        assert check is False
        events.append("rustfmt")
        return _FakeResult(returncode=fmt_status)

    def fake_run_lint(
        _base: str,
        _changed: bool,
        *,
        with_python_tests: bool | None = None,
        rust_unchanged: bool = False,
    ) -> int:
        assert rust_unchanged is False
        assert with_python_tests is False
        events.append("lint")
        return 0

    def fake_py_tests_unchanged(
        _cwd: Path, _base: str, _head: str, *, check_clean: bool = False
    ) -> bool:
        assert check_clean is True
        return True

    monkeypatch.setattr(
        push_lint, "fetch_base_async", AsyncMock(side_effect=fake_fetch_base)
    )
    monkeypatch.setattr(
        push_lint.rust_attestation,
        "can_use_rust_unchanged",
        AsyncMock(side_effect=fake_rust_unchanged),
    )
    monkeypatch.setattr(
        push_lint.python_test_attestation,
        "can_use_python_tests_unchanged",
        AsyncMock(side_effect=fake_py_tests_unchanged),
    )
    fake_tool_transport(
        monkeypatch,
        "soldr",
        lambda plan: fake_run(list(plan.argv), cwd=cast(Path, plan.cwd), check=False),
    )
    monkeypatch.setattr(
        push_lint, "run_lint_async", AsyncMock(side_effect=fake_run_lint)
    )

    assert push_lint.main() == fmt_status
    expected = ["rustfmt"] if fmt_status else ["rustfmt", "lint", "stamp"]
    assert events == expected


def test_main_checks_ci_policy_on_rust_unchanged_fast_path(
    monkeypatch: pytest.MonkeyPatch,
) -> None:
    push_lint = _load_push_lint(monkeypatch, "push_lint_unchanged_fmt_test")
    events: list[str] = []
    stamped: list[list[str]] = []
    repo = _FakeRepo(events, stamped)
    _install_fake_imports(monkeypatch, push_lint, repo)

    def fake_fetch_base(_remote: str, _branch: str) -> str:
        return "base"

    def fake_rust_unchanged(
        _cwd: Path, _base: str, _head: str, *, check_clean: bool = False
    ) -> bool:
        assert check_clean is True
        return True

    def policy_check(cmd: list[str], *, cwd: Path, check: bool) -> _FakeResult:
        assert cmd[-6:] == ["lint", "rust", "--check", "--host-only", "--only", "fmt"]
        events.append("policy")
        return _FakeResult(returncode=0)

    def fake_run_lint(
        _base: str,
        _changed: bool,
        *,
        with_python_tests: bool | None = None,
        rust_unchanged: bool = False,
    ) -> int:
        assert rust_unchanged is True
        assert with_python_tests is False
        events.append("lint")
        return 0

    def fake_py_tests_unchanged(
        _cwd: Path, _base: str, _head: str, *, check_clean: bool = False
    ) -> bool:
        assert check_clean is True
        return True

    monkeypatch.setattr(
        push_lint, "fetch_base_async", AsyncMock(side_effect=fake_fetch_base)
    )
    monkeypatch.setattr(
        push_lint.rust_attestation,
        "can_use_rust_unchanged",
        AsyncMock(side_effect=fake_rust_unchanged),
    )
    monkeypatch.setattr(
        push_lint.python_test_attestation,
        "can_use_python_tests_unchanged",
        AsyncMock(side_effect=fake_py_tests_unchanged),
    )
    fake_tool_transport(
        monkeypatch,
        "soldr",
        lambda plan: policy_check(
            list(plan.argv), cwd=cast(Path, plan.cwd), check=False
        ),
    )
    monkeypatch.setattr(
        push_lint, "run_lint_async", AsyncMock(side_effect=fake_run_lint)
    )

    assert push_lint.main() == 0
    assert events == ["policy", "lint", "stamp"]
    assert stamped == [
        [
            "general/all/lint-policy",
            "rust/all/unchanged",
            "python/all/unchanged",
            "python/all/pytest-unchanged",
        ]
    ]


def test_missing_soldr_fails_closed_with_a_message(
    monkeypatch: pytest.MonkeyPatch, capsys: pytest.CaptureFixture[str]
) -> None:
    push_lint = _load_push_lint(monkeypatch, "push_lint_no_soldr_test")

    def no_soldr(cmd: list[str], *, cwd: Path, check: bool) -> _FakeResult:
        raise FileNotFoundError(2, "No such file or directory", cmd[0])

    fake_tool_transport(
        monkeypatch,
        "soldr",
        lambda plan: no_soldr(list(plan.argv), cwd=cast(Path, plan.cwd), check=False),
    )

    assert asyncio.run(push_lint.check_rustfmt()) == 127
    assert "soldr is not on PATH" in capsys.readouterr().err
