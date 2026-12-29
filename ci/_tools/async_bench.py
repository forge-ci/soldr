"""Awaitable typed host-probe and benchmark tool clients (soldr#5720, #5548).

Exposes only ``async def`` command methods backed by ``AsyncHostProbeManifest``
and ``AsyncBenchManifest``. Zero argv assembly or synchronous subprocess calls
live here.
"""

# pyright: strict, reportUnnecessaryComparison=error, reportUnnecessaryContains=error, reportMatchNotExhaustive=error

from __future__ import annotations

import json
from collections.abc import Sequence
from dataclasses import dataclass
from enum import Enum
from pathlib import Path
from typing import Any, assert_never, cast

from ._async_transport import (
    AsyncCommandOutcome,
    AsyncCommandStream,
    AsyncCommandTransport,
    AsyncStreamTransport,
    EnvOverride,
    PartialOutputStatus,
    TerminationReason,
    default_async_stream_transport,
    default_async_transport,
    redact_sensitive,
)
from .async_bench_manifest import (
    AsyncBenchManifest,
    AsyncHostProbeManifest,
    BenchToolRequest,
    ContainerName,
    ContainerPath,
    DarwinTarget,
    DefenderExclusionsRequest,
    DockerBuildSoldrRequest,
    DockerRemovePathRequest,
    DockerSoldrDylintRequest,
    DockerSoldrStatusRequest,
    ExecutablePath,
    HexAddress,
    LlvmNmDefinedRequest,
    LlvmSymbolizerAddressRequest,
    ProcessCpuSnapshotRequest,
    SoldrDarwinReleaseBuildRequest,
    SoldrDylintWorkspaceRequest,
    SoldrWorkspaceReleaseBuildRequest,
)

_DEFAULT_DOCKER_WORKDIR = ContainerPath("/repo")
_DEFAULT_DOCKER_TARGET_DIR = ContainerPath("/target")
_DEFAULT_DOCKER_SOLDR_BIN = ContainerPath("/target/debug/soldr")


class AsyncBenchErrorKind(Enum):
    """Typed failure classification for async bench/host-probe operations."""

    UNAVAILABLE = "unavailable"
    TIMEOUT = "timeout"
    CANCELLED = "cancelled"
    OUTPUT_LIMIT = "output-limit"
    EXIT_ERROR = "exit-error"
    MALFORMED_OUTPUT = "malformed-output"


class AsyncBenchError(Exception):
    """Structured, redacted error raised by async bench/host-probe clients."""

    def __init__(
        self,
        kind: AsyncBenchErrorKind,
        operation: str,
        detail: str,
        *,
        returncode: int | None = None,
        partial: PartialOutputStatus | None = None,
    ) -> None:
        self.kind = kind
        self.operation = operation
        self.returncode = returncode
        self.partial = partial
        self.detail = redact_sensitive(detail)
        super().__init__(
            f"{operation} failed ({_bench_error_kind_wire(self.kind)}: {self.detail})"
        )


# stringly: edge
# pyrighter: edge
def _bench_error_kind_wire(kind: AsyncBenchErrorKind) -> str:
    return kind.value


@dataclass(frozen=True)
class ProcessStatSample:
    """One Windows process CPU/memory/handle snapshot row."""

    name: str
    pid: int
    cpu_seconds: float
    working_set_bytes: int
    handles: int


@dataclass(frozen=True)
class BenchCommandResult:
    """Captured stdout/stderr/returncode of one typed benchmark tool command."""

    returncode: int
    stdout: str
    stderr: str
    argv: tuple[str, ...]
    partial: PartialOutputStatus


def _check_outcome(operation: str, outcome: AsyncCommandOutcome) -> int:
    match outcome.reason:
        case TerminationReason.COMPLETED:
            return outcome.returncode if outcome.returncode is not None else 1
        case TerminationReason.TIMED_OUT:
            raise AsyncBenchError(
                AsyncBenchErrorKind.TIMEOUT,
                operation,
                "command timed out",
                partial=outcome.partial,
            )
        case TerminationReason.CANCELLED:
            raise AsyncBenchError(
                AsyncBenchErrorKind.CANCELLED,
                operation,
                "command cancelled",
                partial=outcome.partial,
            )
        case TerminationReason.OUTPUT_LIMIT_EXCEEDED:
            raise AsyncBenchError(
                AsyncBenchErrorKind.OUTPUT_LIMIT,
                operation,
                f"output limit exceeded on {outcome.exceeded_stream}",
                partial=outcome.partial,
            )
        case TerminationReason.SPAWN_FAILED:
            kind = (
                AsyncBenchErrorKind.UNAVAILABLE
                if outcome.missing_executable
                else AsyncBenchErrorKind.EXIT_ERROR
            )
            raise AsyncBenchError(
                kind,
                operation,
                outcome.spawn_error or "failed to spawn executable",
                partial=outcome.partial,
            )
        case _:
            assert_never(outcome.reason)


def parse_process_cpu_snapshot(raw: str) -> tuple[ProcessStatSample, ...]:
    """Decode JSON output from ``process_cpu_snapshot.ps1``."""
    trimmed = raw.strip()
    if not trimmed:
        return ()
    try:
        parsed: object = json.loads(trimmed)
    except json.JSONDecodeError as exc:
        raise AsyncBenchError(
            AsyncBenchErrorKind.MALFORMED_OUTPUT,
            "process_cpu_snapshot",
            f"invalid JSON payload: {exc}",
        ) from exc
    rows_raw: list[object]
    if isinstance(parsed, dict):
        rows_raw = [parsed]
    elif isinstance(parsed, list):
        rows_raw = cast(list[object], parsed)
    else:
        raise AsyncBenchError(
            AsyncBenchErrorKind.MALFORMED_OUTPUT,
            "process_cpu_snapshot",
            "expected JSON object or array",
        )
    samples: list[ProcessStatSample] = []
    for item in rows_raw:
        if not isinstance(item, dict):
            continue
        row = cast(dict[str, Any], item)
        try:
            pid = int(row["Id"])
            cpu = float(row["CPU"])
            name = str(row.get("Name", "?"))
            working_set = int(row.get("WorkingSet", 0) or 0)
            handles = int(row.get("Handles", 0) or 0)
        except (KeyError, TypeError, ValueError) as exc:
            raise AsyncBenchError(
                AsyncBenchErrorKind.MALFORMED_OUTPUT,
                "process_cpu_snapshot",
                f"malformed process entry: {exc}",
            ) from exc
        samples.append(
            ProcessStatSample(
                name=name,
                pid=pid,
                cpu_seconds=cpu,
                working_set_bytes=working_set,
                handles=handles,
            )
        )
    return tuple(samples)


class AsyncHostProbeClient:
    """Awaitable Windows host-probe client backed by ``AsyncHostProbeManifest``."""

    def __init__(
        self,
        manifest: AsyncHostProbeManifest | None = None,
        *,
        transport: AsyncCommandTransport | None = None,
    ) -> None:
        self._manifest = manifest or AsyncHostProbeManifest()
        self._transport: AsyncCommandTransport = transport or default_async_transport

    @property
    def manifest(self) -> AsyncHostProbeManifest:
        return self._manifest

    async def defender_exclusions(
        self, *, deadline_secs: float = 10.0
    ) -> tuple[str, ...] | None:
        """Return Defender exclusion paths, or ``None`` if unavailable/failed."""
        plan = self._manifest.render(
            DefenderExclusionsRequest(deadline_secs=deadline_secs)
        )
        outcome = await self._transport(plan)
        if outcome.reason is not TerminationReason.COMPLETED or outcome.returncode != 0:
            return None
        text = outcome.stdout.decode("utf-8", errors="replace")
        return tuple(line.strip() for line in text.splitlines() if line.strip())

    async def process_cpu_snapshot(
        self, *, deadline_secs: float = 20.0
    ) -> tuple[ProcessStatSample, ...] | None:
        """Return per-process CPU samples, or ``None`` if unavailable/failed."""
        plan = self._manifest.render(
            ProcessCpuSnapshotRequest(deadline_secs=deadline_secs)
        )
        outcome = await self._transport(plan)
        if outcome.reason is not TerminationReason.COMPLETED or outcome.returncode != 0:
            return None
        text = outcome.stdout.decode("utf-8", errors="replace")
        if not text.strip():
            return None
        return parse_process_cpu_snapshot(text)


class AsyncBenchClient:
    """Awaitable typed client for benchmark ``soldr``, ``docker``, and LLVM tools."""

    def __init__(
        self,
        manifest: AsyncBenchManifest | None = None,
        *,
        transport: AsyncCommandTransport | None = None,
        stream_transport: AsyncStreamTransport | None = None,
    ) -> None:
        self._manifest = manifest or AsyncBenchManifest()
        self._transport: AsyncCommandTransport = transport or default_async_transport
        self._stream_transport: AsyncStreamTransport = (
            stream_transport or default_async_stream_transport
        )

    @property
    def manifest(self) -> AsyncBenchManifest:
        return self._manifest

    async def _run(self, request: BenchToolRequest) -> BenchCommandResult:
        plan = self._manifest.render(request)
        outcome = await self._transport(plan)
        returncode = _check_outcome(plan.operation, outcome)
        return BenchCommandResult(
            returncode=returncode,
            stdout=outcome.stdout.decode("utf-8", errors="replace"),
            stderr=outcome.stderr.decode("utf-8", errors="replace"),
            argv=plan.argv,
            partial=outcome.partial,
        )

    async def stream_workspace_release_build(
        self,
        cwd: Path,
        *,
        env_overrides: Sequence[EnvOverride] = (),
        deadline_secs: float = 7200.0,
    ) -> AsyncCommandStream:
        """Spawn a streaming ``soldr cargo build --workspace --release``."""
        plan = self._manifest.render(
            SoldrWorkspaceReleaseBuildRequest(
                cwd=cwd,
                env_overrides=tuple(env_overrides),
                deadline_secs=deadline_secs,
            )
        )
        return await self._stream_transport(plan)

    async def soldr_darwin_release_build(
        self, cwd: Path, target: DarwinTarget, *, deadline_secs: float = 1800.0
    ) -> BenchCommandResult:
        """Run ``soldr build --release --target <target>``."""
        return await self._run(
            SoldrDarwinReleaseBuildRequest(
                cwd=cwd, target=target, deadline_secs=deadline_secs
            )
        )

    async def soldr_dylint_workspace(
        self, cwd: Path, target_dir: Path, *, deadline_secs: float = 1800.0
    ) -> BenchCommandResult:
        """Run ``soldr cargo dylint --all --workspace`` on the host."""
        return await self._run(
            SoldrDylintWorkspaceRequest(
                cwd=cwd, target_dir=target_dir, deadline_secs=deadline_secs
            )
        )

    async def docker_build_soldr(
        self,
        container: ContainerName,
        *,
        workdir: ContainerPath = _DEFAULT_DOCKER_WORKDIR,
        cargo_target_dir: ContainerPath = _DEFAULT_DOCKER_TARGET_DIR,
        deadline_secs: float = 1800.0,
    ) -> BenchCommandResult:
        """Build ``soldr`` inside the perf Docker container."""
        return await self._run(
            DockerBuildSoldrRequest(
                container=container,
                workdir=workdir,
                cargo_target_dir=cargo_target_dir,
                deadline_secs=deadline_secs,
            )
        )

    async def docker_soldr_status(
        self,
        container: ContainerName,
        workdir: ContainerPath,
        *,
        soldr_bin: ContainerPath = _DEFAULT_DOCKER_SOLDR_BIN,
        deadline_secs: float = 60.0,
    ) -> BenchCommandResult:
        """Run ``<soldr_bin> status`` inside the perf Docker container."""
        return await self._run(
            DockerSoldrStatusRequest(
                container=container,
                workdir=workdir,
                soldr_bin=soldr_bin,
                deadline_secs=deadline_secs,
            )
        )

    async def docker_soldr_dylint(
        self,
        container: ContainerName,
        workdir: ContainerPath,
        cargo_target_dir: ContainerPath,
        *,
        soldr_bin: ContainerPath = _DEFAULT_DOCKER_SOLDR_BIN,
        deadline_secs: float = 1800.0,
    ) -> BenchCommandResult:
        """Run ``<soldr_bin> cargo dylint --all --workspace`` inside Docker."""
        return await self._run(
            DockerSoldrDylintRequest(
                container=container,
                workdir=workdir,
                cargo_target_dir=cargo_target_dir,
                soldr_bin=soldr_bin,
                deadline_secs=deadline_secs,
            )
        )

    async def docker_remove_path(
        self,
        container: ContainerName,
        workdir: ContainerPath,
        target_path: ContainerPath,
        *,
        deadline_secs: float = 120.0,
    ) -> BenchCommandResult:
        """Run ``rm -rf -- <target_path>`` inside the perf Docker container."""
        return await self._run(
            DockerRemovePathRequest(
                container=container,
                workdir=workdir,
                target_path=target_path,
                deadline_secs=deadline_secs,
            )
        )

    async def llvm_nm_defined(
        self,
        program: ExecutablePath,
        binary: ExecutablePath,
        cwd: Path,
        *,
        deadline_secs: float = 60.0,
    ) -> BenchCommandResult:
        """Run ``llvm-nm --defined-only --demangle --numeric-sort <binary>``."""
        return await self._run(
            LlvmNmDefinedRequest(
                program=program, binary=binary, cwd=cwd, deadline_secs=deadline_secs
            )
        )

    async def llvm_symbolizer_address(
        self,
        program: ExecutablePath,
        binary: ExecutablePath,
        address: HexAddress,
        cwd: Path,
        *,
        deadline_secs: float = 60.0,
    ) -> BenchCommandResult:
        """Run ``llvm-symbolizer --inlining=false --obj=<binary> <address>``."""
        return await self._run(
            LlvmSymbolizerAddressRequest(
                program=program,
                binary=binary,
                address=address,
                cwd=cwd,
                deadline_secs=deadline_secs,
            )
        )


__all__ = [
    "AsyncBenchClient",
    "AsyncBenchError",
    "AsyncBenchErrorKind",
    "AsyncHostProbeClient",
    "BenchCommandResult",
    "ProcessStatSample",
    "parse_process_cpu_snapshot",
]
