"""`./push` must exit non-zero when the lanes it ran left the commit unattested.

prooft's `lane 'rust' failed ... nothing was attested` used to be followed by a
non-strict read-back that only warned, then pushed and exited 0.
"""

from __future__ import annotations

import json
import subprocess
import sys
from dataclasses import dataclass, field
from pathlib import Path
from types import SimpleNamespace
from unittest.mock import AsyncMock

import pytest
from conftest import fake_tool_transport, load_script_module

SHA = "a" * 40
TREE = "t" * 40
PARENT = "3" * 40
STALE_TREE = "2" * 40
RUST_GATE = "rust/x86_64-unknown-linux-gnu/dylint"
CLEAN_MESSAGE = "fix(push): clean commit\n\nSigned-off-by: Dev <dev@example.com>\n"


@dataclass(frozen=True)
class _Gate:
    path: str
    lane: str


@dataclass(frozen=True)
class _Policy:
    gates: dict[str, _Gate]

    def lane_gates(self, lane: str) -> list[_Gate]:
        return [gate for gate in self.gates.values() if gate.lane == lane]


@dataclass(frozen=True)
class _Commit:
    sha: str
    tree: str
    parents: tuple[str, ...]
    message: str


@dataclass(frozen=True)
class _Options:
    """The fields `./push` sets; a real dataclass so `dataclasses.replace` works."""

    base: str
    remote: str
    pr: bool
    push: bool
    dry_run: bool = False


@dataclass
class _Git:
    """`amend_message` is only allowed in tests that expect a trailer prune."""

    allow_amend: bool
    amended: list[str] = field(default_factory=list)

    def is_clean(self) -> bool:
        return True

    def branch(self) -> str:
        return "topic"

    def amend_message(self, message: str) -> str:
        if not self.allow_amend:
            raise AssertionError(
                "amend_message must not run: there is no stale trailer"
            )
        self.amended.append(message)
        return "c" * 40


@dataclass(frozen=True)
class _PythonRule:
    PYTHON_LINT_PYRIGHTER: tuple[_Gate, ...] = ()
    PYTHON_UNCHANGED: _Gate = _Gate("python/all/unchanged", "python")

    def python_changed(self, _repo: Path, _base: str, _head: str, /) -> bool:
        return False


class _Bundle(dict[str, object]):
    """The JSON document that `prooft emit` prints."""


@dataclass
class _Repo:
    root: Path
    git: _Git
    policy_value: _Policy
    head: _Commit
    bundle: _Bundle

    def policy(self) -> _Policy:
        return self.policy_value

    def commit(self) -> _Commit:
        return self.head

    def emit(self, _sha: str) -> _Bundle:
        return self.bundle


class _Process:
    """Stands in for `subprocess.run` on the two `./push` paths: lanes and publish.

    Records each argv. `lane_code` is the exit code of `prooft run`; any other
    command exits 0. Like `check=True`, a failing command raises.
    """

    def __init__(self) -> None:
        self.lane_code = 0
        self.calls: list[list[str]] = []

    def __call__(
        self,
        argv: list[str],
        *,
        cwd: Path,
        check: bool,
        env: object = None,
    ) -> SimpleNamespace:
        self.calls.append(list(argv))
        code = self.lane_code if argv[:2] == ["prooft", "run"] else 0
        if check and code:
            raise subprocess.CalledProcessError(code, argv)
        return SimpleNamespace(returncode=code)


@pytest.fixture
def process() -> _Process:
    return _Process()


def _install_fakes(
    monkeypatch: pytest.MonkeyPatch,
    tmp_path: Path,
    process: _Process,
    *,
    lane_code: int,
    emitted: set[str],
) -> None:
    process.lane_code = lane_code
    bundle = _Bundle(v=1, attestations=[{"gate": g} for g in sorted(emitted)])
    repo = _Repo(
        root=tmp_path,
        git=_Git(allow_amend=False),
        policy_value=_Policy(gates={RUST_GATE: _Gate(RUST_GATE, "rust")}),
        head=_Commit(sha=SHA, tree=TREE, parents=(PARENT,), message=CLEAN_MESSAGE),
        bundle=bundle,
    )
    lane = SimpleNamespace(lane="rust", argv=["soldr", "lint"], stage="lint")
    push = SimpleNamespace(lane="push", argv=["git", "push"], stage="push")

    def plan(policy, opts, *, branch, base):
        return [lane, push] if opts.push else [lane]

    runner = SimpleNamespace(
        Options=_Options,
        Refused=RuntimeError,
        plan=plan,
        record_lint=lambda repo, tree: None,
        _pinned_push=lambda argv, sha: list(argv),
    )
    modules = {
        "prooft": SimpleNamespace(open=lambda path: repo),
        "prooft.repo": SimpleNamespace(same_content=lambda a, b: True),
        "prooft.runner": runner,
        "ci_lint.python_attestation": _PythonRule(),
        "push_lint": SimpleNamespace(fetch_base_async=AsyncMock(return_value="b" * 40)),
        "ci_lint.proc": SimpleNamespace(
            run_captured=lambda argv, **kw: SimpleNamespace(
                ok=True, stdout=json.dumps(bundle), stderr=""
            )
        ),
    }
    for name, module in modules.items():
        monkeypatch.setitem(sys.modules, name, module)
    monkeypatch.delenv("PUSH_REQUIRE_ATTESTATION", raising=False)


def _load():
    return load_script_module("ci/push_prooft.py", "push_lane_failure_exit")


def _patch_python_gate(monkeypatch: pytest.MonkeyPatch) -> None:
    monkeypatch.setitem(sys.modules, "ci_lint.python_attestation", _PythonRule())


def test_lane_that_attests_nothing_fails_push(
    monkeypatch: pytest.MonkeyPatch, tmp_path: Path, process: _Process
) -> None:
    # prooft run exits 0 but the read-back shows the rust gate missing.
    _install_fakes(monkeypatch, tmp_path, process, lane_code=0, emitted=set())
    _patch_python_gate(monkeypatch)
    mod = _load()
    assert mod.main([], run_process=process) != 0
    assert ["git", "push"] not in process.calls, "must not publish an unattested commit"


def test_failed_lane_fails_push(
    monkeypatch: pytest.MonkeyPatch, tmp_path: Path, process: _Process
) -> None:
    _install_fakes(monkeypatch, tmp_path, process, lane_code=1, emitted=set())
    _patch_python_gate(monkeypatch)
    mod = _load()
    assert mod.main([], run_process=process) != 0
    assert ["git", "push"] not in process.calls


def test_complete_attestation_pushes(
    monkeypatch: pytest.MonkeyPatch, tmp_path: Path, process: _Process
) -> None:
    emitted = {
        "rust/x86_64-unknown-linux-gnu/dylint",
        "python/all/unchanged",
        "python/all/pytest",
    }
    _install_fakes(monkeypatch, tmp_path, process, lane_code=0, emitted=emitted)
    _patch_python_gate(monkeypatch)
    mod = _load()
    assert mod.main([], run_process=process) == 0
    assert ["git", "push"] in process.calls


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
    process: _Process,
    capsys: pytest.CaptureFixture[str],
    stdout: str,
    stderr: str,
    returncode: int,
    expected_snippet: str,
) -> None:
    """soldr#5453: failed proof emission exits non-zero, never pushes, and prints
    sanitized cause, SHA, and safe diagnostic command."""
    _install_fakes(monkeypatch, tmp_path, process, lane_code=0, emitted=set())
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
    mod = _load()

    code = mod.main([], run_process=process)

    assert code == 1
    assert ["git", "push"] not in process.calls
    err = capsys.readouterr().err
    assert expected_snippet in err
    assert SHA[:12] in err
    assert f"prooft verify {SHA}" in err
    assert "ghp_superSecretToken1234567890" not in err
    assert "nothing was pushed" in err


def test_prune_amends_head_once_when_it_carries_a_stale_trailer(
    monkeypatch: pytest.MonkeyPatch, tmp_path: Path, process: _Process
) -> None:
    """The trailer prune that the tests above never reach with a stale trailer:
    the stale trailer is removed and `amend_message` runs exactly once."""
    _install_fakes(monkeypatch, tmp_path, process, lane_code=0, emitted=set())
    _patch_python_gate(monkeypatch)
    mod = _load()
    stale = (
        'Ci-Attestation: {"gate":"rust/x86_64-unknown-linux-gnu/dylint",'
        f'"tree":"{STALE_TREE}","parents":["{PARENT}"]}}'
    )
    message = (
        "fix(push): stale trailer\n\nSigned-off-by: Dev <dev@example.com>\n"
        + stale
        + "\n"
    )
    git = _Git(allow_amend=True)
    repo = _Repo(
        root=tmp_path,
        git=git,
        policy_value=_Policy(gates={RUST_GATE: _Gate(RUST_GATE, "rust")}),
        head=_Commit(sha=SHA, tree=TREE, parents=(PARENT,), message=message),
        bundle=_Bundle(v=1, attestations=[]),
    )

    pruned = mod._prune_stale_trailers_on_head(repo, repo.policy())

    assert pruned == 1
    assert len(git.amended) == 1
    assert "Ci-Attestation" not in git.amended[0]
    assert "Signed-off-by: Dev <dev@example.com>" in git.amended[0]


@pytest.fixture(autouse=True)
def _mock_prooft(monkeypatch, process: _Process):
    monkeypatch.syspath_prepend(str(Path(__file__).resolve().parents[1] / "ci"))
    __import__("_tools.async_prooft")

    def run(plan):
        if plan.argv[1] == "emit":
            return sys.modules["ci_lint.proc"].run_captured(
                list(plan.argv), cwd=plan.cwd, timeout=plan.policy.deadline_secs
            )
        if plan.argv[1] == "run":
            return process(list(plan.argv), cwd=plan.cwd, check=False)
        raise AssertionError(f"unexpected prooft request: {plan.argv}")

    fake_tool_transport(monkeypatch, "prooft", run)
