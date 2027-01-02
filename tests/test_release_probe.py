"""Golden argv, validation, decoder, cancellation, heartbeat, and live worker tests for async release probes (#5663, #5723)."""

# pyright: strict, reportUnnecessaryComparison=error, reportUnnecessaryContains=error, reportMatchNotExhaustive=error

from __future__ import annotations

import asyncio
import json
import os
import sys
import time
from pathlib import Path

import pytest

ROOT = Path(__file__).resolve().parents[1]
for _p in (ROOT / "src", ROOT / "ci"):
    if str(_p) not in sys.path:
        sys.path.insert(0, str(_p))

from _tools import (  # noqa: E402
    AUTHENTICODE_SCRIPT,
    WORKER_SCRIPT,
    AsyncCommandOutcome,
    AsyncInvocationPlan,
    AsyncReleaseProbeClient,
    AsyncReleaseProbeError,
    AsyncReleaseProbeErrorKind,
    AsyncReleaseProbeManifest,
    AsyncReleaseProbeOptions,
    AsyncToolId,
    AuthenticodeStatusRequest,
    AuthenticodeVerdict,
    CancellationToken,
    CheckDistVersionRequest,
    CheckModuleImportRequest,
    CleanupState,
    DistVersionResult,
    ModuleImportResult,
    ModuleName,
    PackageName,
    PartialOutputStatus,
    PipeDrainState,
    ProbeBinaryPath,
    StdioMode,
    TerminationReason,
    VersionSpec,
    decode_authenticode_output,
    decode_dist_version_output,
    decode_module_import_output,
)


def _outcome(
    *,
    reason: TerminationReason = TerminationReason.COMPLETED,
    returncode: int | None = 0,
    stdout: str = "",
    stderr: str = "",
) -> AsyncCommandOutcome:
    return AsyncCommandOutcome(
        reason=reason,
        missing_executable=reason is TerminationReason.SPAWN_FAILED,
        returncode=returncode,
        stdout=stdout.encode("utf-8"),
        stderr=stderr.encode("utf-8"),
        partial=PartialOutputStatus(
            stdout=PipeDrainState.COMPLETE,
            stderr=PipeDrainState.COMPLETE,
            cleanup=CleanupState.NOT_NEEDED,
        ),
        elapsed_secs=0.001,
    )


def test_release_probe_value_types_reject_unsafe_inputs() -> None:
    for bad_pkg in ("", "-bad", "bad pkg", "soldr;id", "bad\nname"):
        with pytest.raises(ValueError):
            PackageName(bad_pkg)
    for bad_ver in ("", "-1.0", "1.0 2.0", "1.0\n2.0"):
        with pytest.raises(ValueError):
            VersionSpec(bad_ver)
    for bad_mod in ("", "soldr..bad", "123mod", "soldr;import os", "soldr-pkg"):
        with pytest.raises(ValueError):
            ModuleName(bad_mod)
    for bad_path in (Path(""), Path("   "), Path("bad\npath"), Path("bad\x00path")):
        with pytest.raises(ValueError):
            ProbeBinaryPath(bad_path)

    assert PackageName("soldr-maturin").value == "soldr-maturin"
    assert VersionSpec("1.14.1.post1").value == "1.14.1.post1"
    assert ModuleName("soldr._process").value == "soldr._process"


def test_async_release_probe_manifest_renders_golden_argv_without_dash_c_or_dash_command(
    tmp_path: Path,
) -> None:
    worker = tmp_path / "worker.py"
    ps1 = tmp_path / "authenticode.ps1"
    manifest = AsyncReleaseProbeManifest(worker_script=worker, authenticode_script=ps1)

    py = ProbeBinaryPath(tmp_path / "venv" / "bin" / "python")
    dist_plan = manifest.render(
        CheckDistVersionRequest(
            python=py,
            package=PackageName("soldr-maturin"),
            expected_version=VersionSpec("1.14.1.post1"),
        )
    )
    assert dist_plan.tool is AsyncToolId.RELEASE_PROBE
    assert dist_plan.operation == "dist-version"
    assert "-c" not in dist_plan.argv
    assert dist_plan.argv == (
        str(py.value),
        "-I",
        str(worker),
        "dist-version",
        "--package",
        "soldr-maturin",
        "--expected",
        "1.14.1.post1",
    )

    mod_plan = manifest.render(
        CheckModuleImportRequest(
            python=py,
            module=ModuleName("soldr"),
        )
    )
    assert mod_plan.operation == "module-import"
    assert "-c" not in mod_plan.argv
    assert mod_plan.argv == (
        str(py.value),
        "-I",
        str(worker),
        "module-import",
        "--module",
        "soldr",
    )

    binary = tmp_path / "bin with 'quotes'" / "soldr.exe"
    auth_plan = manifest.render(
        AuthenticodeStatusRequest(binary=ProbeBinaryPath(binary))
    )
    assert auth_plan.operation == "authenticode-status"
    assert "-Command" not in auth_plan.argv
    assert auth_plan.deferred_canonical_path == binary
    assert auth_plan.canonical_arg_index == len(auth_plan.argv) - 1
    assert auth_plan.argv == (
        "powershell",
        "-NoProfile",
        "-NonInteractive",
        "-ExecutionPolicy",
        "Bypass",
        "-File",
        str(ps1),
        "-LiteralPath",
        str(binary),
    )


class _NoResolvePath(Path):
    """A path that fails if render() resolves it; render builds no other paths."""

    def resolve(self, strict: bool = False) -> Path:
        raise AssertionError("Path.resolve() must not be called inside pure render()")


def test_async_release_probe_manifest_render_performs_zero_filesystem_io(
    tmp_path: Path,
) -> None:
    manifest = AsyncReleaseProbeManifest(
        worker_script=_NoResolvePath(tmp_path / "worker.py"),
        authenticode_script=_NoResolvePath(tmp_path / "authenticode.ps1"),
    )
    target = _NoResolvePath("nonexistent-dir") / "soldr.exe"
    plan = manifest.render(AuthenticodeStatusRequest(binary=ProbeBinaryPath(target)))
    assert plan.argv[-2:] == ("-LiteralPath", str(target))
    assert plan.deferred_canonical_path == target
    assert plan.canonical_arg_index == len(plan.argv) - 1


def test_release_probe_decoders_classify_valid_and_error_outputs() -> None:
    assert decode_dist_version_output(
        json.dumps({"package": "soldr-maturin", "version": "1.14.1.post1"}),
        expected_package="soldr-maturin",
        expected_version="1.14.1.post1",
    ) == DistVersionResult(package="soldr-maturin", version="1.14.1.post1")

    with pytest.raises(AsyncReleaseProbeError) as mismatch:
        decode_dist_version_output(
            json.dumps({"package": "soldr-maturin", "version": "0.0.1"}),
            expected_package="soldr-maturin",
            expected_version="1.14.1.post1",
        )
    assert mismatch.value.kind is AsyncReleaseProbeErrorKind.VERSION_MISMATCH

    assert decode_module_import_output(
        json.dumps({"module": "soldr", "file": "/venv/soldr/__init__.py"}),
        expected_module="soldr",
    ) == ModuleImportResult(module="soldr", file_path="/venv/soldr/__init__.py")

    with pytest.raises(AsyncReleaseProbeError) as missing_file:
        decode_module_import_output(
            json.dumps({"module": "soldr", "file": ""}),
            expected_module="soldr",
        )
    assert missing_file.value.kind is AsyncReleaseProbeErrorKind.MISSING_MODULE_FILE

    valid_auth = decode_authenticode_output("Valid\r\n")
    assert valid_auth.verdict is AuthenticodeVerdict.VALID
    assert valid_auth.is_valid
    assert valid_auth.raw_label == "Valid"

    unsigned_auth = decode_authenticode_output("NotSigned\n")
    assert unsigned_auth.verdict is AuthenticodeVerdict.NOT_SIGNED
    assert not unsigned_auth.is_valid

    other_auth = decode_authenticode_output("CustomStatus")
    assert other_auth.verdict is AuthenticodeVerdict.OTHER
    assert other_auth.raw_label == "CustomStatus"

    with pytest.raises(AsyncReleaseProbeError) as empty_auth:
        decode_authenticode_output("   ")
    assert empty_auth.value.kind is AsyncReleaseProbeErrorKind.INVALID_OUTPUT


def test_async_release_probe_client_maps_transport_errors_and_inherited_output(
    tmp_path: Path,
) -> None:
    recorded: list[AsyncInvocationPlan] = []

    async def ok_inherited(plan: AsyncInvocationPlan) -> AsyncCommandOutcome:
        recorded.append(plan)
        return _outcome(returncode=0, stdout="", stderr="")

    async def _exercise() -> None:
        res = await AsyncReleaseProbeClient(transport=ok_inherited).check_dist_version(
            Path(sys.executable),
            "soldr-maturin",
            "1.14.1.post1",
            inherited_output=True,
        )
        assert res == DistVersionResult(package="soldr-maturin", version="1.14.1.post1")
        assert len(recorded) == 1
        assert recorded[0].stdio_mode is StdioMode.INHERIT

        async def missing_exe(plan: AsyncInvocationPlan) -> AsyncCommandOutcome:
            return _outcome(
                reason=TerminationReason.SPAWN_FAILED,
                returncode=None,
                stderr=f"{plan.argv[0]}: not found",
            )

        with pytest.raises(AsyncReleaseProbeError) as missing_err:
            await AsyncReleaseProbeClient(transport=missing_exe).authenticode_status(
                tmp_path / "soldr.exe"
            )
        assert missing_err.value.kind is AsyncReleaseProbeErrorKind.MISSING_EXECUTABLE

        async def timed_out(_plan: AsyncInvocationPlan) -> AsyncCommandOutcome:
            return _outcome(
                reason=TerminationReason.TIMED_OUT,
                returncode=None,
                stderr="timeout",
            )

        with pytest.raises(AsyncReleaseProbeError) as timeout_err:
            await AsyncReleaseProbeClient(transport=timed_out).check_module_import(
                Path(sys.executable), "json"
            )
        assert timeout_err.value.kind is AsyncReleaseProbeErrorKind.TIMED_OUT

        async def cancelled(_plan: AsyncInvocationPlan) -> AsyncCommandOutcome:
            return _outcome(
                reason=TerminationReason.CANCELLED,
                returncode=None,
                stderr="cancelled",
            )

        with pytest.raises(AsyncReleaseProbeError) as cancel_err:
            await AsyncReleaseProbeClient(transport=cancelled).check_module_import(
                Path(sys.executable), "json"
            )
        assert cancel_err.value.kind is AsyncReleaseProbeErrorKind.CANCELLED

    asyncio.run(_exercise())


def test_live_async_release_probe_worker_runs_isolated_module_import() -> None:
    assert WORKER_SCRIPT.is_file()
    assert AUTHENTICODE_SCRIPT.is_file()
    client = AsyncReleaseProbeClient()
    result = asyncio.run(client.check_module_import(Path(sys.executable), "json"))
    assert result.module == "json"
    assert result.file_path.endswith("__init__.py")


def _pid_alive(pid: int) -> bool:
    try:
        os.kill(pid, 0)
    except OSError:
        return False
    return True


async def _assert_pid_reaped(pid_file: Path, *, label: str) -> None:
    if not pid_file.is_file():
        return
    pid = int(pid_file.read_text(encoding="utf-8").strip())
    deadline = time.monotonic() + 2.0
    while _pid_alive(pid) and time.monotonic() < deadline:
        await asyncio.sleep(0.05)
    assert not _pid_alive(pid), f"{label} child pid={pid} still alive"


def _write_slow_worker(slow_worker: Path, pid_file: Path) -> None:
    # Cancellation can land between opening and flushing the PID file.
    # Publish atomically so a visible PID is always usable for the reap check.
    slow_worker.write_text(
        "import os, pathlib, time\n"
        f"pid = pathlib.Path({str(pid_file)!r})\n"
        "temp = pid.with_suffix('.tmp')\n"
        "temp.write_text(str(os.getpid()), encoding='utf-8')\n"
        "temp.replace(pid)\n"
        "time.sleep(30.0)\n",
        encoding="utf-8",
    )


def test_live_async_release_probe_timeout_no_orphan_and_heartbeat(
    tmp_path: Path,
) -> None:
    """RED -> GREEN: concurrent heartbeat advances while child blocks; timeout reaps child (#5723)."""
    pid_file = tmp_path / "child.pid"
    slow_worker = tmp_path / "slow_worker.py"
    _write_slow_worker(slow_worker, pid_file)

    async def _run() -> None:
        manifest = AsyncReleaseProbeManifest(worker_script=slow_worker)
        client = AsyncReleaseProbeClient(manifest=manifest)
        ticks = 0

        async def _heartbeat() -> None:
            nonlocal ticks
            while True:
                ticks += 1
                await asyncio.sleep(0.02)

        hb = asyncio.create_task(_heartbeat())
        try:
            with pytest.raises(AsyncReleaseProbeError) as exc_info:
                await client.check_module_import(
                    Path(sys.executable), "json", timeout=0.35
                )
            assert exc_info.value.kind is AsyncReleaseProbeErrorKind.TIMED_OUT
        finally:
            hb.cancel()
            with pytest.raises(asyncio.CancelledError):
                await hb

        assert ticks >= 3, f"event loop blocked during child sleep (ticks={ticks})"
        await _assert_pid_reaped(pid_file, label="timed-out probe")

    asyncio.run(_run())


def test_live_async_release_probe_cancellation_reaps_child(tmp_path: Path) -> None:
    """RED -> GREEN: cooperative CancellationToken terminates probe cleanly without orphans (#5723)."""
    pid_file = tmp_path / "child_cancel.pid"
    slow_worker = tmp_path / "slow_worker_cancel.py"
    _write_slow_worker(slow_worker, pid_file)

    async def _run() -> None:
        token = CancellationToken()
        manifest = AsyncReleaseProbeManifest(
            worker_script=slow_worker,
            options=AsyncReleaseProbeOptions(cancellation=token),
        )
        client = AsyncReleaseProbeClient(manifest=manifest)

        async def _cancel_soon() -> None:
            await asyncio.sleep(0.2)
            token.cancel()

        canceller = asyncio.create_task(_cancel_soon())
        try:
            with pytest.raises(AsyncReleaseProbeError) as exc_info:
                await client.check_module_import(
                    Path(sys.executable), "json", timeout=10.0
                )
            assert exc_info.value.kind is AsyncReleaseProbeErrorKind.CANCELLED
        finally:
            await canceller

        await _assert_pid_reaped(pid_file, label="cancelled probe")

    asyncio.run(_run())
