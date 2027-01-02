"""`./push` checks formatting before it attests Rust lint (soldr#5261)."""

# pyright: strict

from __future__ import annotations

import asyncio
from collections.abc import Callable
from dataclasses import dataclass
from pathlib import Path
from typing import TYPE_CHECKING, cast

import pytest
from conftest import fake_tool_transport, load_script_module

if TYPE_CHECKING:
    import push_lint
else:
    push_lint = load_script_module("ci/push_lint.py", "push_lint_rustfmt_test")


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
    """A prooft `Repo` stand-in. `root` is a directory with no policy file."""

    def __init__(self, events: list[str], stamped: list[list[str]], root: Path) -> None:
        self.git = _FakeGit()
        self.root = root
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


class _FakePythonRule:
    PYTHON_LINT_PYRIGHTER: tuple[_FakeGate, ...] = (
        _FakeGate(path="python/all/pyrighter"),
    )
    PYTHON_UNCHANGED = _FakeGate(path="python/all/unchanged")

    def python_changed(self, _repo: Path, _base: str, _head: str, /) -> bool:
        return False


def _default_base(_repo: object, _remote: str, /) -> str:
    return "main"


def _load_prooft_fake(repo: _FakeRepo) -> Callable[[], push_lint.ProoftModules]:
    """The `prooft` repo and Python rule the push lint reads, as typed fakes."""
    prooft = _FakeProoft(repo)
    rule = _FakePythonRule()

    def load() -> push_lint.ProoftModules:
        return push_lint.ProoftModules(
            open_repo=prooft.open,
            default_base=_default_base,
            python_rule=rule,
        )

    return load


@pytest.mark.parametrize("fmt_status", [0, 1])
def test_main_runs_rustfmt_before_lint_and_attests_only_when_it_passes(
    monkeypatch: pytest.MonkeyPatch, tmp_path: Path, fmt_status: int
) -> None:
    events: list[str] = []
    stamped: list[list[str]] = []
    repo = _FakeRepo(events, stamped, tmp_path)

    async def fake_fetch_base(_remote: str, _branch: str) -> str:
        return "base"

    async def fake_rust_unchanged(
        _cwd: Path, _base: str, _head: str, /, *, check_clean: bool = False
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

    async def fake_run_lint(
        _base: str,
        _changed: bool,
        /,
        *,
        with_python_tests: bool | None,
        rust_unchanged: bool | None,
        deps: object,
    ) -> int:
        assert rust_unchanged is False
        assert with_python_tests is False
        events.append("lint")
        return 0

    async def fake_py_tests_unchanged(
        _cwd: Path, _base: str, _head: str, /, *, check_clean: bool = False
    ) -> bool:
        assert check_clean is True
        return True

    fake_tool_transport(
        monkeypatch,
        "soldr",
        lambda plan: fake_run(list(plan.argv), cwd=cast(Path, plan.cwd), check=False),
    )
    deps = push_lint.PushLintDeps(
        load_prooft=_load_prooft_fake(repo),
        fetch_base=fake_fetch_base,
        can_use_rust_unchanged=fake_rust_unchanged,
        can_use_python_tests_unchanged=fake_py_tests_unchanged,
        lint_all=fake_run_lint,
    )

    assert push_lint.main(deps) == fmt_status
    expected = ["rustfmt"] if fmt_status else ["rustfmt", "lint", "stamp"]
    assert events == expected


def test_main_checks_ci_policy_on_rust_unchanged_fast_path(
    monkeypatch: pytest.MonkeyPatch, tmp_path: Path
) -> None:
    events: list[str] = []
    stamped: list[list[str]] = []
    repo = _FakeRepo(events, stamped, tmp_path)

    async def fake_fetch_base(_remote: str, _branch: str) -> str:
        return "base"

    async def fake_rust_unchanged(
        _cwd: Path, _base: str, _head: str, /, *, check_clean: bool = False
    ) -> bool:
        assert check_clean is True
        return True

    def policy_check(cmd: list[str], *, cwd: Path, check: bool) -> _FakeResult:
        assert cmd[-6:] == ["lint", "rust", "--check", "--host-only", "--only", "fmt"]
        events.append("policy")
        return _FakeResult(returncode=0)

    async def fake_run_lint(
        _base: str,
        _changed: bool,
        /,
        *,
        with_python_tests: bool | None,
        rust_unchanged: bool | None,
        deps: object,
    ) -> int:
        assert rust_unchanged is True
        assert with_python_tests is False
        events.append("lint")
        return 0

    async def fake_py_tests_unchanged(
        _cwd: Path, _base: str, _head: str, /, *, check_clean: bool = False
    ) -> bool:
        assert check_clean is True
        return True

    fake_tool_transport(
        monkeypatch,
        "soldr",
        lambda plan: policy_check(
            list(plan.argv), cwd=cast(Path, plan.cwd), check=False
        ),
    )
    deps = push_lint.PushLintDeps(
        load_prooft=_load_prooft_fake(repo),
        fetch_base=fake_fetch_base,
        can_use_rust_unchanged=fake_rust_unchanged,
        can_use_python_tests_unchanged=fake_py_tests_unchanged,
        lint_all=fake_run_lint,
    )

    assert push_lint.main(deps) == 0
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
    def no_soldr(cmd: list[str], *, cwd: Path, check: bool) -> _FakeResult:
        raise FileNotFoundError(2, "No such file or directory", cmd[0])

    fake_tool_transport(
        monkeypatch,
        "soldr",
        lambda plan: no_soldr(list(plan.argv), cwd=cast(Path, plan.cwd), check=False),
    )

    assert asyncio.run(push_lint.check_rustfmt()) == 127
    assert "soldr is not on PATH" in capsys.readouterr().err
