from __future__ import annotations

import asyncio
import json
import sys
from pathlib import Path

import pytest
from conftest import load_script_module

from soldr._async_process import (
    AsyncCommandOutcome,
    CleanupState,
    PartialOutputStatus,
    PipeDrainState,
    TerminationReason,
    execute_async,
)
from soldr._process import run_captured

REPO_ROOT = Path(__file__).resolve().parents[1]
SCRIPT_PATH = REPO_ROOT / ".github" / "actions" / "setup-soldr" / "verify_soldr.py"


def _load_module():
    return load_script_module(SCRIPT_PATH, "verify_soldr")


def _completed(
    returncode: int = 0, *, stdout: str = "", stderr: str = ""
) -> AsyncCommandOutcome:
    return AsyncCommandOutcome(
        reason=TerminationReason.COMPLETED,
        returncode=returncode,
        stdout=stdout.encode("utf-8"),
        stderr=stderr.encode("utf-8"),
        partial=PartialOutputStatus(
            stdout=PipeDrainState.COMPLETE,
            stderr=PipeDrainState.COMPLETE,
            cleanup=CleanupState.NOT_NEEDED,
        ),
        elapsed_secs=0.01,
    )


def _timed_out() -> AsyncCommandOutcome:
    return AsyncCommandOutcome(
        reason=TerminationReason.TIMED_OUT,
        returncode=None,
        stdout=b"",
        stderr=b"",
        partial=PartialOutputStatus(
            stdout=PipeDrainState.PARTIAL,
            stderr=PipeDrainState.PARTIAL,
            cleanup=CleanupState.TREE_VERIFIED,
        ),
        elapsed_secs=30.0,
    )


def test_main_tolerates_missing_zccache_daemon_during_status_probe(
    tmp_path: Path, monkeypatch: pytest.MonkeyPatch
) -> None:
    module = _load_module()
    github_output = tmp_path / "github.output"
    monkeypatch.setenv("SETUP_SOLDR_PATH", "C:/temp/soldr.exe")
    monkeypatch.setenv("GITHUB_OUTPUT", str(github_output))

    calls: list[tuple[str, ...]] = []

    async def fake_transport(plan) -> AsyncCommandOutcome:
        calls.append(plan.argv)
        if plan.argv == ("C:/temp/soldr.exe", "version", "--json"):
            return _completed(0, stdout=json.dumps({"soldr_version": "0.7.4"}))
        if plan.argv == ("soldr", "status", "--json"):
            return _completed(
                1,
                stderr=(
                    "soldr: zccache status failed: daemon not running at "
                    "\\\\.\\pipe\\zccache-runneradmin"
                ),
            )
        return _completed(0, stdout="ok\n")

    client = module.AsyncBootstrapToolsClient(transport=fake_transport)
    module.main(client=client)

    assert calls == [
        ("C:/temp/soldr.exe", "version", "--json"),
        ("cargo", "--version"),
        ("rustc", "--version"),
        ("soldr", "status", "--json"),
    ]
    assert github_output.read_text(encoding="utf-8") == "soldr_version=0.7.4\n"


def test_main_propagates_unexpected_status_failures(
    tmp_path: Path, monkeypatch: pytest.MonkeyPatch
) -> None:
    module = _load_module()
    github_output = tmp_path / "github.output"
    monkeypatch.setenv("SETUP_SOLDR_PATH", "C:/temp/soldr.exe")
    monkeypatch.setenv("GITHUB_OUTPUT", str(github_output))

    async def fake_transport(plan) -> AsyncCommandOutcome:
        if plan.argv == ("C:/temp/soldr.exe", "version", "--json"):
            return _completed(0, stdout=json.dumps({"soldr_version": "0.7.4"}))
        if plan.argv == ("soldr", "status", "--json"):
            return _completed(1, stderr="unexpected failure")
        return _completed(0)

    client = module.AsyncBootstrapToolsClient(transport=fake_transport)
    with pytest.raises(module.BootstrapToolError, match="unexpected failure"):
        module.main(client=client)


def test_bootstrap_client_translates_timeouts() -> None:
    module = _load_module()

    async def fake_transport(plan) -> AsyncCommandOutcome:
        assert plan.policy.deadline_secs == 30.0
        return _timed_out()

    client = module.AsyncBootstrapToolsClient(transport=fake_transport)
    with pytest.raises(RuntimeError, match="version --json timed out after 30s"):
        asyncio.run(client.soldr_version_json("soldr", deadline_secs=30.0))
    with pytest.raises(RuntimeError, match="status --json timed out after 30s"):
        asyncio.run(client.soldr_status_json("soldr", deadline_secs=30.0))


def test_captured_probe_preserves_large_output_and_failure_stderr() -> None:
    module = _load_module()

    async def run_large(plan) -> AsyncCommandOutcome:
        return await execute_async(
            [sys.executable, "-c", "print('x' * 262144)"],
            policy=plan.policy,
        )

    client_ok = module.AsyncBootstrapToolsClient(transport=run_large)
    stdout = asyncio.run(client_ok.soldr_version_json("soldr"))
    assert len(stdout.strip()) == 262144

    async def run_fail(plan) -> AsyncCommandOutcome:
        return await execute_async(
            [
                sys.executable,
                "-c",
                "import sys; print('partial'); print('diagnostic', file=sys.stderr); sys.exit(7)",
            ],
            policy=plan.policy,
        )

    client_fail = module.AsyncBootstrapToolsClient(transport=run_fail)
    with pytest.raises(module.BootstrapToolError) as failure:
        asyncio.run(client_fail.soldr_status_json("soldr"))
    assert failure.value.returncode == 7
    assert failure.value.stdout.strip() == "partial"
    assert failure.value.stderr.strip() == "diagnostic"


def test_failed_version_probe_prints_child_diagnostics(
    tmp_path: Path, monkeypatch: pytest.MonkeyPatch
) -> None:
    monkeypatch.setenv("SETUP_SOLDR_PATH", sys.executable)
    monkeypatch.setenv("GITHUB_OUTPUT", str(tmp_path / "output"))
    # Python rejects the Soldr arguments with a real stderr diagnostic.
    result = run_captured(
        [sys.executable, str(SCRIPT_PATH)], capture_output=True, text=True, timeout=10
    )
    assert result.returncode != 0
    assert "version" in result.stderr
