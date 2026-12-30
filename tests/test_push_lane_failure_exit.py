"""`./push` must exit non-zero when the lanes it ran left the commit unattested.

prooft's `lane 'rust' failed ... nothing was attested` used to be followed by a
non-strict read-back that only warned, then pushed and exited 0.
"""

from __future__ import annotations

import subprocess
import sys
from pathlib import Path
from types import SimpleNamespace
from unittest.mock import AsyncMock

import pytest
from conftest import fake_tool_transport, load_script_module

SHA = "a" * 40


def _install_fakes(
    monkeypatch: pytest.MonkeyPatch,
    tmp_path: Path,
    *,
    lane_code: int,
    emitted: set[str],
) -> list[list[str]]:
    calls: list[list[str]] = []
    commit = SimpleNamespace(sha=SHA, tree="t" * 40)
    gates = [SimpleNamespace(path="rust/x86_64-unknown-linux-gnu/dylint")]
    policy = SimpleNamespace(lane_gates=lambda lane: gates)
    git = SimpleNamespace(is_clean=lambda: True, branch=lambda: "topic")
    bundle = {"v": 1, "attestations": [{"gate": g} for g in sorted(emitted)]}
    repo = SimpleNamespace(
        git=git,
        root=tmp_path,
        policy=lambda: policy,
        commit=lambda: commit,
        emit=lambda sha: bundle,
    )
    lane = SimpleNamespace(lane="rust", argv=["soldr", "lint"], stage="lint")
    push = SimpleNamespace(lane="push", argv=["git", "push"], stage="push")

    def plan(policy, opts, *, branch, base):
        return [lane, push] if opts.push else [lane]

    def run(argv, **kwargs):
        calls.append(list(argv))
        code = lane_code if argv[:2] == ["prooft", "run"] else 0
        if kwargs.get("check") and code:
            raise subprocess.CalledProcessError(code, argv)
        return SimpleNamespace(returncode=code)

    runner = SimpleNamespace(
        Options=lambda **kw: SimpleNamespace(**kw),
        Refused=RuntimeError,
        plan=plan,
        record_lint=lambda repo, tree: None,
        _pinned_push=lambda argv, sha: list(argv),
    )
    modules = {
        "prooft": SimpleNamespace(open=lambda path: repo),
        "prooft.repo": SimpleNamespace(same_content=lambda a, b: True),
        "prooft.runner": runner,
        "ci_lint.python_attestation": SimpleNamespace(
            python_changed=lambda *a: False, PYTHON_UNCHANGED=None, PYTHON_LINT=()
        ),
        "push_lint": SimpleNamespace(fetch_base_async=AsyncMock(return_value="b" * 40)),
        "ci_lint.proc": SimpleNamespace(
            run_captured=lambda argv, **kw: SimpleNamespace(
                ok=True, stdout=__import__("json").dumps(bundle), stderr=""
            )
        ),
    }
    for name, module in modules.items():
        monkeypatch.setitem(sys.modules, name, module)
    monkeypatch.setattr(subprocess, "run", run)
    monkeypatch.delenv("PUSH_REQUIRE_ATTESTATION", raising=False)
    return calls


def _load(monkeypatch: pytest.MonkeyPatch):
    mod = load_script_module("ci/push_prooft.py", "push_lane_failure_exit")
    # replace() needs a dataclass; the fake Options is a namespace.
    monkeypatch.setattr(
        mod, "replace", lambda obj, **kw: SimpleNamespace(**{**vars(obj), **kw})
    )
    return mod


def _patch_python_gate(monkeypatch: pytest.MonkeyPatch) -> None:
    monkeypatch.setitem(
        sys.modules,
        "ci_lint.python_attestation",
        SimpleNamespace(
            python_changed=lambda *a: False,
            PYTHON_UNCHANGED=SimpleNamespace(path="python/all/unchanged"),
            PYTHON_LINT=(),
        ),
    )


def test_lane_that_attests_nothing_fails_push(
    monkeypatch: pytest.MonkeyPatch, tmp_path: Path
) -> None:
    # prooft run exits 0 but the read-back shows the rust gate missing.
    calls = _install_fakes(monkeypatch, tmp_path, lane_code=0, emitted=set())
    _patch_python_gate(monkeypatch)
    mod = _load(monkeypatch)
    assert mod.main([]) != 0
    assert ["git", "push"] not in calls, "must not publish an unattested commit"


def test_failed_lane_fails_push(
    monkeypatch: pytest.MonkeyPatch, tmp_path: Path
) -> None:
    calls = _install_fakes(monkeypatch, tmp_path, lane_code=1, emitted=set())
    _patch_python_gate(monkeypatch)
    mod = _load(monkeypatch)
    assert mod.main([]) != 0
    assert ["git", "push"] not in calls


def test_complete_attestation_pushes(
    monkeypatch: pytest.MonkeyPatch, tmp_path: Path
) -> None:
    emitted = {
        "rust/x86_64-unknown-linux-gnu/dylint",
        "python/all/unchanged",
        "python/all/pytest",
    }
    calls = _install_fakes(monkeypatch, tmp_path, lane_code=0, emitted=emitted)
    _patch_python_gate(monkeypatch)
    mod = _load(monkeypatch)
    assert mod.main([]) == 0
    assert ["git", "push"] in calls


@pytest.mark.parametrize(
    ("stdout", "stderr", "returncode", "expected_snippet"),
    [
        ("error: stdout-only emit error", "", 2, "stdout-only emit error"),
        ("", "", 3, "empty stdout and stderr"),
        (
            "",
            "auth failed ghp_superSecretToken1234567890",
            1,
            "[redacted]",
        ),
    ],
)
def test_failed_emit_refuses_to_push_and_prints_truthful_summary(
    monkeypatch: pytest.MonkeyPatch,
    tmp_path: Path,
    capsys: pytest.CaptureFixture[str],
    stdout: str,
    stderr: str,
    returncode: int,
    expected_snippet: str,
) -> None:
    """soldr#5453: failed proof emission exits non-zero, never pushes, and prints
    sanitized cause, SHA, and safe diagnostic command."""
    calls = _install_fakes(monkeypatch, tmp_path, lane_code=0, emitted=set())
    _patch_python_gate(monkeypatch)
    monkeypatch.setitem(
        sys.modules,
        "ci_lint.proc",
        SimpleNamespace(
            run_captured=lambda argv, **kw: SimpleNamespace(
                ok=False, stdout=stdout, stderr=stderr, returncode=returncode
            )
        ),
    )
    mod = _load(monkeypatch)

    code = mod.main([])

    assert code == 1
    assert ["git", "push"] not in calls
    err = capsys.readouterr().err
    assert expected_snippet in err
    assert SHA[:12] in err
    assert f"prooft verify {SHA}" in err
    assert "ghp_superSecretToken1234567890" not in err
    assert "nothing was pushed" in err


@pytest.fixture(autouse=True)
def _mock_prooft(monkeypatch):
    monkeypatch.syspath_prepend(str(Path(__file__).resolve().parents[1] / "ci"))
    __import__("_tools.async_prooft")

    def run(plan):
        if plan.argv[1] == "emit":
            return sys.modules["ci_lint.proc"].run_captured(
                list(plan.argv), cwd=plan.cwd, timeout=plan.policy.deadline_secs
            )
        if plan.argv[1] == "run":
            return subprocess.run(list(plan.argv), cwd=plan.cwd, check=False)
        raise AssertionError(f"unexpected prooft request: {plan.argv}")

    fake_tool_transport(monkeypatch, "prooft", run)
