"""Tests for glibc_container_smoke.py (soldr#1060 item 3, soldr#5717).

`verify_glibc_baseline.py` proves a binary's declared symbol floor
statically; this script proves the binary actually starts inside an old
glibc environment. The two failure modes worth pinning: docker missing
(surfaced as `AsyncDockerErrorKind.UNAVAILABLE` from the managed transport,
with zero `shutil.which` pre-checks), and a container run that "succeeds"
(exit 0) but printed nothing, which would otherwise be a false pass.
"""

from __future__ import annotations

import sys
from pathlib import Path

import pytest
from _script_loader import load_script_module

REPO_ROOT = Path(__file__).resolve().parents[2]
for _p in (REPO_ROOT / "src", REPO_ROOT / "ci"):
    if str(_p) not in sys.path:
        sys.path.insert(0, str(_p))  # pyright: ignore[reportSysPathMutation]

from _tools import (  # noqa: E402  # pylint: disable=wrong-import-position
    AsyncCommandOutcome,
    AsyncDockerClient,
    AsyncInvocationPlan,
    CleanupState,
    PartialOutputStatus,
    PipeDrainState,
    TerminationReason,
)

SCRIPT = Path(__file__).resolve().parent / "glibc_container_smoke.py"


@pytest.fixture()
def mod():
    return load_script_module(SCRIPT, "glibc_container_smoke")


def _outcome(
    *,
    returncode: int | None = 0,
    stdout: bytes = b"",
    stderr: bytes = b"",
    reason: TerminationReason = TerminationReason.COMPLETED,
    missing_executable: bool = False,
    spawn_error: str | None = None,
) -> AsyncCommandOutcome:
    return AsyncCommandOutcome(
        reason=reason,
        returncode=returncode,
        stdout=stdout,
        stderr=stderr,
        partial=PartialOutputStatus(
            stdout=PipeDrainState.COMPLETE,
            stderr=PipeDrainState.COMPLETE,
            cleanup=CleanupState.NOT_NEEDED,
        ),
        elapsed_secs=0.01,
        missing_executable=missing_executable,
        spawn_error=spawn_error,
    )


def test_missing_docker_fails(mod, monkeypatch, tmp_path):
    async def missing_transport(_plan: AsyncInvocationPlan) -> AsyncCommandOutcome:
        return _outcome(
            reason=TerminationReason.SPAWN_FAILED,
            returncode=None,
            missing_executable=True,
            spawn_error="No such file or directory: 'docker'",
        )

    monkeypatch.setattr(
        mod, "_make_client", lambda: AsyncDockerClient(transport=missing_transport)
    )
    binary = tmp_path / "soldr"
    binary.write_bytes(b"\x7fELF")
    assert mod.main([str(binary)]) == 1


def test_missing_binary_fails(mod):
    assert mod.main(["/nonexistent/soldr"]) == 1


def test_successful_run_passes(mod, monkeypatch, tmp_path):
    binary = tmp_path / "soldr"
    binary.write_bytes(b"\x7fELF")

    async def fake_transport(plan: AsyncInvocationPlan) -> AsyncCommandOutcome:
        assert plan.argv[0] == "docker"
        if plan.operation == "image_inspect":
            return _outcome(stdout=b'[{"Id":"sha256:cached"}]')
        assert plan.operation == "run"
        assert plan.policy.deadline_secs == 300.0
        assert "--pull=never" in plan.argv
        assert "--version" in plan.argv
        return _outcome(returncode=0, stdout=b"soldr 0.9.21\n")

    monkeypatch.setattr(
        mod, "_make_client", lambda: AsyncDockerClient(transport=fake_transport)
    )
    assert mod.main([str(binary)]) == 0


def test_nonzero_exit_fails(mod, monkeypatch, tmp_path):
    binary = tmp_path / "soldr"
    binary.write_bytes(b"\x7fELF")

    async def fake_transport(_plan: AsyncInvocationPlan) -> AsyncCommandOutcome:
        if _plan.operation == "image_inspect":
            return _outcome(stdout=b'[{"Id":"sha256:cached"}]')
        return _outcome(returncode=1, stderr=b"version `GLIBC_2.39' not found\n")

    monkeypatch.setattr(
        mod, "_make_client", lambda: AsyncDockerClient(transport=fake_transport)
    )
    assert mod.main([str(binary)]) == 1


def test_silent_success_is_treated_as_suspicious(mod, monkeypatch, tmp_path):
    binary = tmp_path / "soldr"
    binary.write_bytes(b"\x7fELF")

    async def fake_transport(_plan: AsyncInvocationPlan) -> AsyncCommandOutcome:
        if _plan.operation == "image_inspect":
            return _outcome(stdout=b'[{"Id":"sha256:cached"}]')
        return _outcome(returncode=0, stdout=b"")

    monkeypatch.setattr(
        mod, "_make_client", lambda: AsyncDockerClient(transport=fake_transport)
    )
    assert mod.main([str(binary)]) == 1


def test_default_image_is_manylinux2014(mod):
    assert "manylinux2014" in mod.DEFAULT_IMAGE


def test_custom_image_is_used(mod, monkeypatch, tmp_path):
    binary = tmp_path / "soldr"
    binary.write_bytes(b"\x7fELF")
    seen: dict[str, tuple[str, ...]] = {}

    async def fake_transport(plan: AsyncInvocationPlan) -> AsyncCommandOutcome:
        if plan.operation == "image_inspect":
            return _outcome(stdout=b'[{"Id":"sha256:cached"}]')
        seen["command"] = plan.argv
        return _outcome(returncode=0, stdout=b"soldr 0.9.21\n")

    monkeypatch.setattr(
        mod, "_make_client", lambda: AsyncDockerClient(transport=fake_transport)
    )
    assert mod.main(["--image", "centos:7", str(binary)]) == 0
    assert "centos:7" in seen["command"]


@pytest.mark.parametrize("pull_result", ["success", "failed", "timeout"])
def test_cold_pull_has_separate_budget_and_fails_closed(
    mod, tmp_path, monkeypatch, capsys, pull_result
):
    binary = tmp_path / "soldr"
    binary.write_bytes(b"\x7fELF")
    calls: list[str] = []

    async def transport(plan: AsyncInvocationPlan) -> AsyncCommandOutcome:
        calls.append(plan.operation)
        if plan.operation == "image_inspect":
            return _outcome(returncode=1)
        if plan.operation == "image_pull":
            assert plan.argv == (
                "docker",
                "pull",
                "--platform",
                "linux/amd64",
                "centos:7",
            )
            assert plan.policy.deadline_secs == 900.0
            if pull_result == "timeout":
                return _outcome(
                    reason=TerminationReason.TIMED_OUT,
                    returncode=None,
                    stdout=b"layer pending",
                )
            if pull_result == "failed":
                return _outcome(returncode=1, stderr=b"registry unavailable")
            return _outcome()
        assert plan.operation == "run"
        assert plan.policy.deadline_secs == 300.0
        assert "--pull=never" in plan.argv
        return _outcome(stdout=b"soldr 0.9.21\n")

    monkeypatch.setattr(
        mod, "_make_client", lambda: AsyncDockerClient(transport=transport)
    )
    status = mod.main(["--image", "centos:7", str(binary)])
    if pull_result == "success":
        assert status == 0
        assert calls == ["image_inspect", "image_pull", "run"]
    else:
        assert status == 1
        assert calls == ["image_inspect", "image_pull"]
        stderr = capsys.readouterr().err
        assert "image_pull" in stderr
        assert (
            "layer pending" if pull_result == "timeout" else "registry unavailable"
        ) in stderr
