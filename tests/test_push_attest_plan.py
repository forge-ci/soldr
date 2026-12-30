"""Unit tests for the unified `soldr lint attest-plan` push lane (soldr#4493)."""

from __future__ import annotations

import asyncio
import json
import sys
from pathlib import Path
from types import SimpleNamespace
from typing import cast
from unittest.mock import AsyncMock

import pytest
from conftest import fake_tool_transport, load_script_module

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
            "general/all/lint-policy",
            "python/all/tests",
        }
        if python_changed:
            required.update(
                {
                    "python/all/ruff-format",
                    "python/all/ruff-check",
                    "python/all/pyrighter",
                    "python/all/py-policy",
                    "python/all/lint-stringly",
                }
            )
        report_path.write_text(_make_passing_report_json(required), encoding="utf-8")
        return SimpleNamespace(returncode=0)

    monkeypatch.setattr(
        push_lint, "soldr_supports_attest_plan", AsyncMock(return_value=True)
    )
    monkeypatch.setattr(
        push_lint.rust_attestation,
        "can_use_rust_unchanged",
        AsyncMock(return_value=False),
    )
    monkeypatch.setattr(
        push_lint.python_test_attestation,
        "can_use_python_tests_unchanged",
        AsyncMock(return_value=False),
    )
    fake_tool_transport(
        monkeypatch,
        "soldr",
        lambda plan: fake_run(list(plan.argv), cwd=cast(Path, plan.cwd), check=False),
    )
    code = push_lint.run_lint("abc1234", python_changed, root=ROOT)
    assert code == 0
    assert len(calls) == 1
    assert calls[0][:3] == ["soldr", "lint", "attest-plan"]
    assert "--with-guards" in calls[0]
    assert "--base-ref" in calls[0]
    assert "--with-python-tests" in calls[0]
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

    monkeypatch.setattr(
        push_lint, "soldr_supports_attest_plan", AsyncMock(return_value=True)
    )
    monkeypatch.setattr(
        push_lint.rust_attestation,
        "can_use_rust_unchanged",
        AsyncMock(return_value=False),
    )
    monkeypatch.setattr(
        push_lint.python_test_attestation,
        "can_use_python_tests_unchanged",
        AsyncMock(return_value=False),
    )
    fake_tool_transport(
        monkeypatch,
        "soldr",
        lambda plan: fake_missing(
            list(plan.argv), cwd=cast(Path, plan.cwd), check=False
        ),
    )
    assert push_lint.run_lint("abc1234", False, root=ROOT) == 1

    # 2. Python test failure -> non-zero exit code blocks stamping.
    def fake_py_test_fail(cmd: list[str], *, cwd: Path, check: bool) -> SimpleNamespace:
        assert "--with-python-tests" in cmd
        return SimpleNamespace(returncode=1)

    fake_tool_transport(
        monkeypatch,
        "soldr",
        lambda plan: fake_py_test_fail(
            list(plan.argv), cwd=cast(Path, plan.cwd), check=False
        ),
    )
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
    monkeypatch.setattr(
        push_lint, "soldr_supports_attest_plan", AsyncMock(return_value=False)
    )
    monkeypatch.setattr(
        push_lint.rust_attestation,
        "can_use_rust_unchanged",
        AsyncMock(return_value=False),
    )
    monkeypatch.setattr(
        push_lint.python_test_attestation,
        "can_use_python_tests_unchanged",
        AsyncMock(return_value=False),
    )
    monkeypatch.setattr(
        push_lint.local_gate,
        "main_async",
        AsyncMock(
            side_effect=lambda argv, *, base_ref=None: (
                events.append(f"guards:{base_ref}"),
                0,
            )[1]
        ),
    )
    monkeypatch.setattr(
        push_lint,
        "run_python_lint",
        AsyncMock(side_effect=lambda: (events.append("py"), 0)[1]),
    )
    monkeypatch.setattr(
        push_lint,
        "run_rust_lint_async",
        AsyncMock(side_effect=lambda: (events.append("rust"), 0)[1]),
    )
    monkeypatch.setattr(
        push_lint,
        "run_python_tests",
        AsyncMock(side_effect=lambda: (events.append("pytest"), 0)[1]),
    )

    assert push_lint.run_lint("abc1234", True, root=ROOT) == 0
    assert events == ["guards:abc1234", "py", "rust", "pytest"]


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
        SimpleNamespace(path="python/all/pyrighter"),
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
        monkeypatch.setattr(
            push_lint, "fetch_base_async", AsyncMock(return_value="b" * 40)
        )
        monkeypatch.setattr(
            push_lint.rust_attestation,
            "can_use_rust_unchanged",
            AsyncMock(return_value=False),
        )
        monkeypatch.setattr(
            push_lint.python_test_attestation,
            "can_use_python_tests_unchanged",
            AsyncMock(return_value=not changed),
        )
        monkeypatch.setattr(push_lint, "check_rustfmt", AsyncMock(return_value=0))
        monkeypatch.setattr(push_lint, "run_lint_async", AsyncMock(return_value=0))

    # Dirty tree before run -> refused.
    install_stubs(FakeRepo(["a" * 40], [False]), changed=False)
    with pytest.raises(ValueError, match="commit the working tree"):
        push_lint.main()

    # Moved HEAD during run -> refused, never stamps.
    install_stubs(FakeRepo(["a" * 40, "c" * 40], [True, True]), changed=False)
    with pytest.raises(ValueError, match="lint changed the commit or worktree"):
        push_lint.main()
    assert stamped == []

    # Clean run with changed Python -> stamps exact existing Python gates + python/all/pytest,
    # compatible with push_prooft.emitted_gates.
    install_stubs(FakeRepo(["a" * 40, "a" * 40], [True, True]), changed=True)
    assert push_lint.main() == 0
    assert stamped == [
        [
            "python/all/ruff-format",
            "python/all/ruff-check",
            "python/all/pyrighter",
            "python/all/pytest",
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

    monkeypatch.setattr(
        push_lint, "soldr_supports_attest_plan", AsyncMock(return_value=True)
    )
    monkeypatch.setattr(
        push_lint.rust_attestation,
        "can_use_rust_unchanged",
        AsyncMock(return_value=False),
    )
    monkeypatch.setattr(
        push_lint.python_test_attestation,
        "can_use_python_tests_unchanged",
        AsyncMock(return_value=True),
    )
    fake_tool_transport(
        monkeypatch,
        "soldr",
        lambda plan: fake_run(list(plan.argv), cwd=cast(Path, plan.cwd), check=False),
    )
    code = push_lint.run_lint(
        "abc1234", False, root=ROOT, rust_unchanged=True, remote_only=True
    )
    assert code == 0
    assert len(calls) == 1
    assert "--remote-only" not in calls[0]
    assert "--with-python-tests" not in calls[0]


def test_soldr_supports_attest_plan_separates_stderr_and_fails_closed(
    monkeypatch: pytest.MonkeyPatch,
    tmp_path: Path,
) -> None:
    """soldr#5556 Bug B: stderr notices must never corrupt JSON parsing, and
    invalid JSON, non-object JSON, non-zero exit, or missing required gates
    must fail CLOSED (return False)."""
    monkeypatch.syspath_prepend(str(ROOT / "ci"))
    push_lint = load_script_module("ci/push_lint.py", "push_lint_probe_5556_test")
    outcome = push_lint.AttestPlanProbeOutcome

    new_compile_json = json.dumps(
        {
            "required_gates": [
                "rust/x86_64-unknown-linux-gnu/clippy",
                "rust/all/ci-static",
                "python/all/pyrighter",
                "python/all/py-policy",
                "python/all/lint-stringly",
            ],
            "steps": [{"argv": ["uv", "run"]}],
        }
    )
    new_unchanged_json = json.dumps(
        {
            "required_gates": [
                "rust/all/unchanged",
                "python/all/pyrighter",
                "python/all/py-policy",
                "python/all/lint-stringly",
            ],
            "steps": [{"argv": ["uv", "run"]}],
        }
    )
    stale_0970_json = json.dumps(
        {
            "required_gates": [
                "rust/x86_64-unknown-linux-gnu/clippy",
                "python/all/py-policy",
                "python/all/lint-stringly",
            ],
            "steps": [{"argv": ["uv", "run"]}],
        }
    )
    missing_py_policy_json = json.dumps(
        {
            "required_gates": [
                "rust/all/ci-static",
                "python/all/ruff-check",
            ],
            "steps": [{"argv": ["uv", "run"]}],
        }
    )

    always_found = lambda _prog: "/usr/bin/uv"  # noqa: E731
    never_found = lambda _prog: None  # noqa: E731

    # Pure probe outcomes:
    assert (
        push_lint.evaluate_attest_plan_probe(0, new_compile_json, which=always_found)
        is outcome.SUPPORTED
    )
    assert (
        push_lint.evaluate_attest_plan_probe(0, new_unchanged_json, which=always_found)
        is outcome.SUPPORTED
    )
    assert (
        push_lint.evaluate_attest_plan_probe(1, new_compile_json, which=always_found)
        is outcome.EXECUTION_FAILED
    )
    assert (
        push_lint.evaluate_attest_plan_probe(
            0,
            "soldr: delegating to newer global soldr v0.9.70\n" + new_compile_json,
            which=always_found,
        )
        is outcome.INVALID_JSON
    )
    assert (
        push_lint.evaluate_attest_plan_probe(0, "[]", which=always_found)
        is outcome.INVALID_SCHEMA
    )
    assert (
        push_lint.evaluate_attest_plan_probe(0, "{}", which=always_found)
        is outcome.INVALID_SCHEMA
    )
    assert (
        push_lint.evaluate_attest_plan_probe(0, stale_0970_json, which=always_found)
        is outcome.MISSING_REQUIRED_GATES
    )
    assert (
        push_lint.evaluate_attest_plan_probe(
            0, missing_py_policy_json, which=always_found
        )
        is outcome.MISSING_REQUIRED_GATES
    )
    assert (
        push_lint.evaluate_attest_plan_probe(0, new_compile_json, which=never_found)
        is outcome.MISSING_PROGRAM
    )

    # Subprocess separation: stderr delegation banner never corrupts JSON stdout.
    def make_fake_run(rc: int, stdout: str, stderr: str):
        def _fake(
            cmd: list[str],
            *,
            cwd: Path,
            capture_stdout: bool,
            capture_stderr: bool,
            text: bool,
            check: bool,
            timeout: float,
        ) -> SimpleNamespace:
            assert cmd[:3] == ["soldr", "lint", "attest-plan"]
            assert cwd == tmp_path
            assert capture_stdout is True
            assert capture_stderr is True
            assert text is True
            assert check is False
            assert timeout > 0
            return SimpleNamespace(returncode=rc, stdout=stdout, stderr=stderr)

        return _fake

    monkeypatch.setattr(push_lint.shutil, "which", always_found)
    # New soldr with stderr delegation notice -> True.
    _mock_probe(
        monkeypatch,
        make_fake_run(
            0,
            new_compile_json,
            "soldr: delegating to newer global soldr v0.9.71 at /usr/bin/soldr\n",
        ),
    )
    assert asyncio.run(push_lint.soldr_supports_attest_plan(tmp_path)) is True

    # Stale 0.9.70 soldr with stderr delegation notice -> False (fail closed).
    _mock_probe(
        monkeypatch,
        make_fake_run(
            0,
            stale_0970_json,
            "soldr: delegating to newer global soldr v0.9.70 at /usr/bin/soldr\n",
        ),
    )
    assert asyncio.run(push_lint.soldr_supports_attest_plan(tmp_path)) is False

    # Corrupt JSON on stdout -> False (fail closed, never True).
    _mock_probe(
        monkeypatch,
        make_fake_run(0, "not-json{", ""),
    )
    assert asyncio.run(push_lint.soldr_supports_attest_plan(tmp_path)) is False

    # Missing binary (OSError) -> False (fail closed).
    def _missing(*_args: object, **_kwargs: object) -> SimpleNamespace:
        raise FileNotFoundError("soldr")

    fake_tool_transport(monkeypatch, "soldr", _missing)
    assert asyncio.run(push_lint.soldr_supports_attest_plan(tmp_path)) is False


def test_evaluate_attest_plan_probe_allows_rust_compile_cargo_subcommands(
    monkeypatch: pytest.MonkeyPatch,
) -> None:
    """soldr#5614: live `soldr lint attest-plan --explain-plan --format json`
    emits `kind == "rust_compile"` steps whose `argv[0]` is a Cargo subcommand
    ("clippy" / "dylint"), not an OS executable on PATH. Local step kinds
    (`format`, `guard`, `python_lint`, `python_test`) and untyped steps must
    still require their `argv[0]` executable on PATH (fail-closed)."""
    monkeypatch.syspath_prepend(str(ROOT / "ci"))
    push_lint = load_script_module("ci/push_lint.py", "push_lint_probe_5614_test")
    outcome = push_lint.AttestPlanProbeOutcome

    live_compile_plan = {
        "schema_version": 1,
        "host": "x86_64-unknown-linux-gnu",
        "targets": ["x86_64-unknown-linux-gnu", "x86_64-pc-windows-msvc"],
        "capabilities": ["format_reentrancy_sanctioned"],
        "required_gates": [
            "rust/x86_64-unknown-linux-gnu/clippy",
            "rust/x86_64-unknown-linux-gnu/dylint",
            "rust/x86_64-pc-windows-msvc/clippy",
            "rust/x86_64-pc-windows-msvc/dylint",
            "rust/all/ci-static",
            "python/all/ruff-format",
            "python/all/ruff-check",
            "python/all/pyrighter",
            "python/all/py-policy",
            "python/all/lint-stringly",
        ],
        "steps": [
            {
                "gate": "rust/x86_64-unknown-linux-gnu/clippy",
                "kind": "rust_compile",
                "label": "clippy",
                "tool": "clippy",
                "target": "x86_64-unknown-linux-gnu",
                "argv": [
                    "clippy",
                    "--workspace",
                    "--all-targets",
                    "--",
                    "-D",
                    "warnings",
                ],
            },
            {
                "gate": "rust/x86_64-unknown-linux-gnu/dylint",
                "kind": "rust_compile",
                "label": "dylint",
                "tool": "dylint",
                "target": "x86_64-unknown-linux-gnu",
                "argv": ["dylint", "--all", "--", "--workspace", "--lib", "--bins"],
            },
            {
                "gate": "rust/all/ci-static",
                "kind": "format",
                "label": "rustfmt",
                "tool": "fmt",
                "target": "all",
                "argv": ["soldr", "cargo", "fmt", "--all", "--", "--check"],
            },
            {
                "gate": "python/all/py-policy",
                "kind": "python_lint",
                "label": "ci-lint",
                "tool": "ci-lint",
                "target": "all",
                "argv": ["uvx", "ci-lint", "py", "lint"],
            },
            {
                "gate": "python/all/lint-stringly",
                "kind": "python_lint",
                "label": "lint-stringly",
                "tool": "lint-stringly",
                "target": "all",
                "argv": ["uv", "run", "python", ".github/scripts/lint_stringly.py"],
            },
        ],
    }

    real_bins = {
        "soldr": "/home/niteris/.venv/bin/soldr",
        "uv": "/home/niteris/.venv/bin/uv",
        "uvx": "/home/niteris/.venv/bin/uvx",
    }
    assert (
        push_lint.evaluate_attest_plan_probe(
            0, json.dumps(live_compile_plan), which=real_bins.get
        )
        is outcome.SUPPORTED
    )

    # Fail-closed when a real local-step executable (`soldr`, `uv`, `uvx`) is missing.
    for missing_prog in ("soldr", "uv", "uvx"):
        partial_bins = {k: v for k, v in real_bins.items() if k != missing_prog}
        assert (
            push_lint.evaluate_attest_plan_probe(
                0, json.dumps(live_compile_plan), which=partial_bins.get
            )
            is outcome.MISSING_PROGRAM
        )

    # Fail-closed when a Format step is planned by an unpatched soldr 0.9.70
    # binary that does not advertise format_reentrancy_sanctioned (soldr#5614).
    unsanctioned_format = {
        k: v for k, v in live_compile_plan.items() if k != "capabilities"
    }
    assert (
        push_lint.evaluate_attest_plan_probe(
            0, json.dumps(unsanctioned_format), which=real_bins.get
        )
        is outcome.MISSING_FORMAT_REENTRANCY_SANCTION
    )

    # Fail-closed when a non-rust_compile or untyped step names a non-existent program.
    untyped_clippy = {
        **live_compile_plan,
        "steps": [
            {"gate": "rust/x86_64-unknown-linux-gnu/clippy", "argv": ["clippy"]},
        ],
    }
    assert (
        push_lint.evaluate_attest_plan_probe(
            0, json.dumps(untyped_clippy), which=real_bins.get
        )
        is outcome.MISSING_PROGRAM
    )


def test_pyrighter_probe_auto_falls_back_on_pre_5777_host_soldr_and_uses_native_when_supported(
    monkeypatch: pytest.MonkeyPatch,
    tmp_path: Path,
    capsys: pytest.CaptureFixture[str],
) -> None:
    """forge-ci/soldr#5798 Item #15 (RED -> GREEN):
    - Host soldr advertising `python/all/basedpyright` (missing `python/all/pyrighter`)
      returns `MISSING_PYRIGHTER`, emits a crisp 1-line diagnostic note, and
      auto-falls back cleanly to `ci/local_gate.py` fan-out when Python changed.
    - Host soldr advertising `python/all/pyrighter` returns `SUPPORTED` and runs
      native `soldr lint attest-plan`.
    - When `python_changed=False`, pre-#5777 host soldr still runs native
      `soldr lint attest-plan --python-unchanged` without falling back.
    """
    monkeypatch.syspath_prepend(str(ROOT / "ci"))
    monkeypatch.delenv("SOLDR_PUSH_LEGACY_FANOUT", raising=False)
    monkeypatch.delenv("SOLDR_PUSH_REQUIRE_ATTEST_PLAN", raising=False)
    monkeypatch.delenv("SOLDR_REMOTE_ONLY", raising=False)
    push_lint = load_script_module("ci/push_lint.py", "push_lint_pyrighter_5798_test")
    outcome = push_lint.AttestPlanProbeOutcome

    pre_5777_plan = json.dumps(
        {
            "schema_version": 1,
            "capabilities": ["format_reentrancy_sanctioned"],
            "required_gates": [
                "rust/all/unchanged",
                "python/all/ruff-format",
                "python/all/ruff-check",
                "python/all/basedpyright",
                "python/all/py-policy",
                "python/all/lint-stringly",
                "python/all/tests",
            ],
            "steps": [
                {
                    "gate": "python/all/basedpyright",
                    "kind": "python_lint",
                    "argv": ["uv", "run", "basedpyright"],
                }
            ],
        }
    )
    post_5777_plan = json.dumps(
        {
            "schema_version": 1,
            "capabilities": ["format_reentrancy_sanctioned"],
            "required_gates": [
                "rust/all/unchanged",
                "python/all/ruff-format",
                "python/all/ruff-check",
                "python/all/pyrighter",
                "python/all/py-policy",
                "python/all/lint-stringly",
                "python/all/tests",
            ],
            "steps": [
                {
                    "gate": "python/all/pyrighter",
                    "kind": "python_lint",
                    "argv": ["uv", "run", "pyrighter"],
                }
            ],
        }
    )

    always_found = lambda _prog: "/usr/bin/uv"  # noqa: E731
    assert (
        push_lint.evaluate_attest_plan_probe(
            0, pre_5777_plan, which=always_found, require_python_tests=True
        )
        is outcome.MISSING_PYRIGHTER
    )
    assert (
        push_lint.evaluate_attest_plan_probe(
            0,
            pre_5777_plan,
            which=always_found,
            require_python_tests=True,
            require_pyrighter=False,
        )
        is outcome.SUPPORTED
    )
    assert (
        push_lint.evaluate_attest_plan_probe(
            0, post_5777_plan, which=always_found, require_python_tests=True
        )
        is outcome.SUPPORTED
    )

    # Repo detection helper honors [tool.pyrighter] vs [tool.basedpyright] vs local-gate.toml.
    pyrighter_repo = tmp_path / "pyrighter_repo"
    pyrighter_repo.mkdir()
    (pyrighter_repo / "pyproject.toml").write_text(
        "[tool.pyrighter]\ntypeCheckingMode = 'basic'\n", encoding="utf-8"
    )
    assert push_lint.repo_requires_pyrighter(pyrighter_repo) is True

    legacy_repo = tmp_path / "legacy_repo"
    legacy_repo.mkdir()
    (legacy_repo / "pyproject.toml").write_text(
        "[tool.basedpyright]\ntypeCheckingMode = 'basic'\n", encoding="utf-8"
    )
    assert push_lint.repo_requires_pyrighter(legacy_repo) is False

    local_gate_repo = tmp_path / "local_gate_repo"
    local_gate_repo.mkdir()
    (local_gate_repo / "local-gate.toml").write_text(
        '[gate.lanes.py-static]\nkeep = [".pyrighter/baseline.json"]\n',
        encoding="utf-8",
    )
    assert push_lint.repo_requires_pyrighter(local_gate_repo) is True

    # End-to-end run_lint: pre-#5777 host soldr auto-falls back to legacy fan-out cleanly.
    monkeypatch.setattr(push_lint.shutil, "which", lambda _p: "/usr/bin/soldr")
    _mock_probe(
        monkeypatch,
        lambda *_a, **_kw: SimpleNamespace(
            returncode=0, stdout=pre_5777_plan, stderr=""
        ),
    )
    monkeypatch.setattr(
        push_lint.rust_attestation,
        "can_use_rust_unchanged",
        AsyncMock(return_value=True),
    )
    monkeypatch.setattr(
        push_lint.python_test_attestation,
        "can_use_python_tests_unchanged",
        AsyncMock(return_value=False),
    )

    events: list[str] = []
    monkeypatch.setattr(
        push_lint.local_gate,
        "main_async",
        AsyncMock(
            side_effect=lambda argv, *, base_ref=None: (
                events.append(f"guards:{base_ref}"),
                0,
            )[1]
        ),
    )
    monkeypatch.setattr(
        push_lint,
        "run_python_lint",
        AsyncMock(side_effect=lambda: (events.append("py"), 0)[1]),
    )
    monkeypatch.setattr(
        push_lint,
        "run_python_tests",
        AsyncMock(side_effect=lambda: (events.append("pytest"), 0)[1]),
    )

    assert push_lint.run_lint("abc1234", True, root=ROOT) == 0
    assert events == ["guards:abc1234", "py", "pytest"]
    out_lines = [
        line for line in capsys.readouterr().out.splitlines() if "push_lint:" in line
    ]
    assert len(out_lines) == 1
    assert "python/all/pyrighter" in out_lines[0]
    assert "ci/local_gate.py" in out_lines[0]

    # When python_changed=False, pre-#5777 host soldr STILL uses native attest-plan!
    native_unchanged_calls: list[list[str]] = []

    def fake_native_unchanged(
        cmd: list[str], *, cwd: Path, check: bool
    ) -> SimpleNamespace:
        native_unchanged_calls.append(cmd)
        report_path = Path(cmd[cmd.index("--report-out") + 1])
        report_path.write_text(
            _make_passing_report_json(
                {"rust/all/unchanged", "general/all/lint-policy", "python/all/tests"}
            ),
            encoding="utf-8",
        )
        return SimpleNamespace(returncode=0)

    _mock_probe(
        monkeypatch,
        lambda *_a, **_kw: SimpleNamespace(
            returncode=0, stdout=pre_5777_plan, stderr=""
        ),
        fake_native_unchanged,
    )
    assert push_lint.run_lint("abc1234", False, root=ROOT) == 0
    assert len(native_unchanged_calls) == 1
    assert "--python-unchanged" in native_unchanged_calls[0]

    # Host soldr WITH python/all/pyrighter uses native `soldr lint attest-plan`!
    native_pyrighter_calls: list[list[str]] = []

    def fake_native_pyrighter(
        cmd: list[str], *, cwd: Path, check: bool
    ) -> SimpleNamespace:
        native_pyrighter_calls.append(cmd)
        report_path = Path(cmd[cmd.index("--report-out") + 1])
        report_path.write_text(
            _make_passing_report_json(
                {
                    "rust/all/unchanged",
                    "general/all/lint-policy",
                    "python/all/ruff-format",
                    "python/all/ruff-check",
                    "python/all/pyrighter",
                    "python/all/py-policy",
                    "python/all/lint-stringly",
                    "python/all/tests",
                }
            ),
            encoding="utf-8",
        )
        return SimpleNamespace(returncode=0)

    _mock_probe(
        monkeypatch,
        lambda *_a, **_kw: SimpleNamespace(
            returncode=0, stdout=post_5777_plan, stderr=""
        ),
        fake_native_pyrighter,
    )
    assert push_lint.run_lint("abc1234", True, root=ROOT) == 0
    assert len(native_pyrighter_calls) == 1
    assert native_pyrighter_calls[0][:3] == ["soldr", "lint", "attest-plan"]
    assert "--python-changed" in native_pyrighter_calls[0]


def _mock_probe(monkeypatch, runner, native=None):
    def dispatch(plan):
        if "--explain-plan" in plan.argv:
            return runner(
                list(plan.argv),
                cwd=cast(Path, plan.cwd),
                capture_stdout=True,
                capture_stderr=True,
                text=True,
                check=False,
                timeout=plan.policy.deadline_secs,
            )
        if native is not None:
            return native(list(plan.argv), cwd=cast(Path, plan.cwd), check=False)
        raise AssertionError(f"unexpected tool plan: {plan.argv}")

    fake_tool_transport(monkeypatch, "soldr", dispatch)
