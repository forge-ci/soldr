"""`./push` checks formatting before it attests Rust lint (soldr#5261)."""

from __future__ import annotations

from pathlib import Path
from types import SimpleNamespace

import pytest
from conftest import load_script_module

ROOT = Path(__file__).resolve().parents[1]


@pytest.mark.parametrize("fmt_status", [0, 1])
def test_main_runs_rustfmt_before_lint_and_attests_only_when_it_passes(
    monkeypatch: pytest.MonkeyPatch, fmt_status: int
) -> None:
    monkeypatch.syspath_prepend(str(ROOT / "ci"))
    push_lint = load_script_module("ci/push_lint.py", "push_lint_rustfmt_test")
    events: list[str] = []

    repo = SimpleNamespace(
        git=SimpleNamespace(is_clean=lambda: True),
        commit=lambda: SimpleNamespace(sha="head"),
        stamp=lambda _gates, *, secs: events.append("stamp"),
    )
    fakes = {
        "prooft": SimpleNamespace(open=lambda _path: repo),
        "prooft.runner": SimpleNamespace(default_base=lambda _repo, _remote: "main"),
        "ci_lint.python_attestation": SimpleNamespace(
            python_changed=lambda *_a: False,
            PYTHON_UNCHANGED=SimpleNamespace(path="python/all/unchanged"),
        ),
    }

    def fake_run(cmd: list[str], *, cwd: Path, check: bool) -> SimpleNamespace:
        assert cmd == ["soldr", "cargo", "fmt", "--all", "--", "--check"]
        events.append("rustfmt")
        return SimpleNamespace(returncode=fmt_status)

    monkeypatch.setattr(push_lint.importlib, "import_module", fakes.__getitem__)
    monkeypatch.setattr(push_lint, "fetch_base", lambda _remote, _branch: "base")
    monkeypatch.setattr(push_lint.subprocess, "run", fake_run)
    monkeypatch.setattr(
        push_lint, "run_lint", lambda *_a, **_kw: (events.append("lint"), 0)[1]
    )

    assert push_lint.main() == fmt_status
    expected = ["rustfmt"] if fmt_status else ["rustfmt", "lint", "stamp"]
    assert events == expected


def test_missing_soldr_fails_closed_with_a_message(
    monkeypatch: pytest.MonkeyPatch, capsys: pytest.CaptureFixture[str]
) -> None:
    monkeypatch.syspath_prepend(str(ROOT / "ci"))
    push_lint = load_script_module("ci/push_lint.py", "push_lint_no_soldr_test")

    def no_soldr(cmd: list[str], *, cwd: Path, check: bool) -> SimpleNamespace:
        raise FileNotFoundError(2, "No such file or directory", cmd[0])

    monkeypatch.setattr(push_lint.subprocess, "run", no_soldr)

    assert push_lint.check_rustfmt() != 0
    assert "soldr is not on PATH" in capsys.readouterr().err
