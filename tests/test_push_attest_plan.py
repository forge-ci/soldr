"""Unit tests for the unified `soldr lint attest-plan` push lane (soldr#4493)."""

from __future__ import annotations

import json
import sys
from pathlib import Path
from types import SimpleNamespace

import pytest
from conftest import load_script_module

ROOT = Path(__file__).resolve().parents[1]
NINE_TARGETS = [
    "x86_64-pc-windows-msvc",
    "x86_64-pc-windows-gnu",
    "aarch64-pc-windows-msvc",
    "x86_64-apple-darwin",
    "aarch64-apple-darwin",
    "x86_64-unknown-linux-gnu",
    "aarch64-unknown-linux-gnu",
    "x86_64-unknown-linux-musl",
    "aarch64-unknown-linux-musl",
]


def _make_passing_report_json(required: set[str]) -> str:
    return json.dumps(
        {
            "schema_version": 1,
            "host": "x86_64-unknown-linux-gnu",
            "targets": NINE_TARGETS,
            "required_gates": sorted(required),
            "steps": [
                {
                    "gate": gate,
                    "label": gate,
                    "tool": "clippy" if gate.endswith("/clippy") else "dylint",
                    "target": gate.split("/")[1],
                    "args": [],
                    "status": "passed",
                    "exit_code": 0,
                    "duration_ms": 10,
                }
                for gate in sorted(required)
            ],
            "failed_gates": [],
            "skipped_gates": [],
            "missing_gates": [],
            "scope_mismatched_gates": [],
            "authorized": True,
            "exit_code": 0,
        }
    )


@pytest.mark.parametrize("python_changed", [True, False])
def test_run_lint_invokes_single_soldr_attest_plan_for_changed_and_unchanged_python(
    monkeypatch: pytest.MonkeyPatch,
    python_changed: bool,
) -> None:
    monkeypatch.syspath_prepend(str(ROOT / "ci"))
    monkeypatch.delenv("SOLDR_PUSH_LEGACY_FANOUT", raising=False)
    monkeypatch.delenv("SOLDR_REMOTE_ONLY", raising=False)
    push_lint = load_script_module("ci/push_lint.py", "push_lint_plan_test")

    calls: list[list[str]] = []

    def fake_run(cmd: list[str], *, cwd: Path, check: bool) -> SimpleNamespace:
        assert cwd == ROOT
        assert check is False
        calls.append(cmd)
        report_path = Path(cmd[cmd.index("--report-out") + 1])
        required = push_lint.required_rust_gates(NINE_TARGETS) | {
            "general/all/lint-policy"
        }
        if python_changed:
            required.update(
                {
                    "python/all/ruff-format",
                    "python/all/ruff-check",
                    "python/all/basedpyright",
                    "python/all/py-policy",
                    "python/all/lint-stringly",
                }
            )
        report_path.write_text(_make_passing_report_json(required), encoding="utf-8")
        return SimpleNamespace(returncode=0)

    monkeypatch.setattr(push_lint, "soldr_supports_attest_plan", lambda _root: True)
    monkeypatch.setattr(
        push_lint.rust_attestation,
        "can_use_rust_unchanged",
        lambda *_a, **_kw: False,
    )
    monkeypatch.setattr(push_lint.subprocess, "run", fake_run)
    code = push_lint.run_lint("abc1234", python_changed, root=ROOT)
    assert code == 0
    assert len(calls) == 1
    assert calls[0][:3] == ["soldr", "lint", "attest-plan"]
    assert "--with-guards" in calls[0]
    assert "--base-ref" in calls[0]
    expected_py_flag = "--python-changed" if python_changed else "--python-unchanged"
    assert expected_py_flag in calls[0]


def test_run_lint_refuses_missing_skipped_or_python_test_failure(
    monkeypatch: pytest.MonkeyPatch,
) -> None:
    monkeypatch.syspath_prepend(str(ROOT / "ci"))
    monkeypatch.delenv("SOLDR_PUSH_LEGACY_FANOUT", raising=False)
    push_lint = load_script_module("ci/push_lint.py", "push_lint_plan_fail_test")

    # 1. Missing required gate in report even with exit 0 -> fails closed.
    def fake_missing(cmd: list[str], *, cwd: Path, check: bool) -> SimpleNamespace:
        report_path = Path(cmd[cmd.index("--report-out") + 1])
        required = push_lint.required_rust_gates(NINE_TARGETS)
        required.remove("rust/aarch64-apple-darwin/dylint")
        report_path.write_text(_make_passing_report_json(required), encoding="utf-8")
        return SimpleNamespace(returncode=0)

    monkeypatch.setattr(push_lint, "soldr_supports_attest_plan", lambda _root: True)
    monkeypatch.setattr(
        push_lint.rust_attestation,
        "can_use_rust_unchanged",
        lambda *_a, **_kw: False,
    )
    monkeypatch.setattr(push_lint.subprocess, "run", fake_missing)
    assert push_lint.run_lint("abc1234", False, root=ROOT) == 1

    # 2. Python test failure -> non-zero exit code blocks stamping.
    def fake_py_test_fail(cmd: list[str], *, cwd: Path, check: bool) -> SimpleNamespace:
        assert "--with-python-tests" in cmd
        return SimpleNamespace(returncode=1)

    monkeypatch.setattr(push_lint.subprocess, "run", fake_py_test_fail)
    assert push_lint.run_lint("abc1234", True, root=ROOT, with_python_tests=True) == 1


def test_run_lint_falls_back_when_bootstrap_soldr_lacks_attest_plan(
    monkeypatch: pytest.MonkeyPatch,
) -> None:
    monkeypatch.syspath_prepend(str(ROOT / "ci"))
    monkeypatch.delenv("SOLDR_PUSH_LEGACY_FANOUT", raising=False)
    monkeypatch.delenv("SOLDR_PUSH_REQUIRE_ATTEST_PLAN", raising=False)
    monkeypatch.delenv("SOLDR_REMOTE_ONLY", raising=False)
    push_lint = load_script_module("ci/push_lint.py", "push_lint_fallback_test")

    events: list[str] = []
    monkeypatch.setattr(push_lint, "soldr_supports_attest_plan", lambda _root: False)
    monkeypatch.setattr(
        push_lint.local_gate,
        "main",
        lambda argv, *, base_ref=None: (events.append(f"guards:{base_ref}"), 0)[1],
    )
    monkeypatch.setattr(
        push_lint, "run_python_lint", lambda: (events.append("py"), 0)[1]
    )
    monkeypatch.setattr(
        push_lint, "run_rust_lint", lambda: (events.append("rust"), 0)[1]
    )

    assert push_lint.run_lint("abc1234", True, root=ROOT) == 0
    assert events == ["guards:abc1234", "py", "rust"]


def test_push_lint_main_refuses_dirty_or_moved_head_and_stamps_existing_prooft_gates(
    monkeypatch: pytest.MonkeyPatch,
) -> None:
    monkeypatch.syspath_prepend(str(ROOT / "ci"))
    push_lint = load_script_module("ci/push_lint.py", "push_lint_main_test")
    push_prooft = load_script_module("ci/push_prooft.py", "push_prooft_compat_test")

    stamped: list[list[str]] = []

    class FakeGit:
        def __init__(self, clean_sequence: list[bool]) -> None:
            self._clean = list(clean_sequence)

        def is_clean(self) -> bool:
            return self._clean.pop(0) if len(self._clean) > 1 else self._clean[0]

    class FakeRepo:
        def __init__(self, shas: list[str], clean: list[bool]) -> None:
            self._shas = list(shas)
            self.git = FakeGit(clean)

        def commit(self) -> SimpleNamespace:
            sha = self._shas.pop(0) if len(self._shas) > 1 else self._shas[0]
            return SimpleNamespace(sha=sha)

        def stamp(self, gates: list[str], *, secs: int) -> None:
            assert secs >= 0
            stamped.append(gates)

    py_lint_gates = (
        SimpleNamespace(path="python/all/ruff-format"),
        SimpleNamespace(path="python/all/ruff-check"),
        SimpleNamespace(path="python/all/basedpyright"),
    )
    py_unchanged = SimpleNamespace(path="python/all/unchanged")

    def install_stubs(repo: FakeRepo, *, changed: bool) -> None:
        monkeypatch.setitem(sys.modules, "prooft", SimpleNamespace(open=lambda _: repo))
        monkeypatch.setitem(
            sys.modules,
            "prooft.runner",
            SimpleNamespace(default_base=lambda _r, _rem: "main"),
        )
        monkeypatch.setitem(
            sys.modules,
            "ci_lint.python_attestation",
            SimpleNamespace(
                python_changed=lambda _cwd, _base, _sha: changed,
                PYTHON_LINT=py_lint_gates,
                PYTHON_UNCHANGED=py_unchanged,
            ),
        )
        monkeypatch.setattr(push_lint, "fetch_base", lambda _rem, _br: "b" * 40)
        monkeypatch.setattr(
            push_lint.rust_attestation,
            "can_use_rust_unchanged",
            lambda *_a, **_kw: False,
        )
        monkeypatch.setattr(push_lint, "check_rustfmt", lambda: 0)
        monkeypatch.setattr(push_lint, "run_lint", lambda _base, _changed, **_kw: 0)

    # Dirty tree before run -> refused.
    install_stubs(FakeRepo(["a" * 40], [False]), changed=False)
    with pytest.raises(ValueError, match="commit the working tree"):
        push_lint.main()

    # Moved HEAD during run -> refused, never stamps.
    install_stubs(FakeRepo(["a" * 40, "c" * 40], [True, True]), changed=False)
    with pytest.raises(ValueError, match="lint changed the commit or worktree"):
        push_lint.main()
    assert stamped == []

    # Clean run with changed Python -> stamps exact existing Python gates,
    # compatible with push_prooft.emitted_gates.
    install_stubs(FakeRepo(["a" * 40, "a" * 40], [True, True]), changed=True)
    assert push_lint.main() == 0
    assert stamped == [
        [
            "python/all/ruff-format",
            "python/all/ruff-check",
            "python/all/basedpyright",
        ]
    ]
    bundle = {
        "v": 1,
        "attestations": [{"gate": g} for g in stamped[0]],
    }
    assert push_prooft.emitted_gates(bundle) == set(stamped[0])


def test_run_lint_rust_unchanged_fast_path_skips_rust_targets(
    monkeypatch: pytest.MonkeyPatch,
) -> None:
    monkeypatch.syspath_prepend(str(ROOT / "ci"))
    monkeypatch.delenv("SOLDR_PUSH_LEGACY_FANOUT", raising=False)
    monkeypatch.delenv("SOLDR_REMOTE_ONLY", raising=False)
    push_lint = load_script_module("ci/push_lint.py", "push_lint_unchanged_test")

    calls: list[list[str]] = []

    def fake_run(cmd: list[str], *, cwd: Path, check: bool) -> SimpleNamespace:
        calls.append(cmd)
        report_path = Path(cmd[cmd.index("--report-out") + 1])
        required = {"rust/all/unchanged", "general/all/lint-policy"}
        report_path.write_text(_make_passing_report_json(required), encoding="utf-8")
        return SimpleNamespace(returncode=0)

    monkeypatch.setattr(push_lint, "soldr_supports_attest_plan", lambda _root: True)
    monkeypatch.setattr(
        push_lint.rust_attestation,
        "can_use_rust_unchanged",
        lambda *_a, **_kw: False,
    )
    monkeypatch.setattr(push_lint.subprocess, "run", fake_run)
    code = push_lint.run_lint(
        "abc1234", False, root=ROOT, rust_unchanged=True, remote_only=True
    )
    assert code == 0
    assert len(calls) == 1
    assert "--remote-only" not in calls[0]
