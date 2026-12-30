"""Awaitable typed Python binary inspection, binutils & host-ops client (soldr#5721).

Exposes exclusively ``async def`` public operations backed by
``AsyncBinaryHostManifest`` and ``soldr._async_process``. Zero raw ``readelf``,
``file``, ``objcopy``, ``strip``, ``du``, or ``sudo`` argv assembly lives
outside ``async_binary_host_manifest.py``.
"""

# pyright: strict, reportUnnecessaryComparison=error, reportUnnecessaryContains=error, reportMatchNotExhaustive=error

from __future__ import annotations

import shutil
from collections.abc import Sequence
from dataclasses import dataclass
from enum import Enum
from pathlib import Path
from typing import assert_never

from ._async_transport import (
    AsyncCommandOutcome,
    AsyncCommandTransport,
    AsyncInvocationPlan,
    CancellationToken,
    PartialOutputStatus,
    StdioMode,
    TerminationReason,
    default_async_transport,
    redact_sensitive,
)
from .async_binary_host_manifest import (
    AsyncBinaryHostManifest,
    AsyncBinaryHostOptions,
    AsyncBinaryHostRequest,
    DeviceNodePath,
    DiskUsageRequest,
    FileMetadataRequest,
    ObjcopyAddGnuDebuglinkRequest,
    ObjcopyOnlyKeepDebugRequest,
    ObjcopyToolPath,
    ObjcopyVersionRequest,
    OctalMode,
    ReadelfMode,
    ReadelfRequest,
    ReadelfToolPath,
    SafeAbsolutePath,
    StripBinaryRequest,
    StripMode,
    StripToolPath,
    SudoChmodDeviceRequest,
    SudoInstallDirRequest,
    SudoRmScratchTreeRequest,
    SudoRmTreeOneFsRequest,
)


class AsyncBinaryHostErrorKind(Enum):
    """Typed failure classification for async binary/host CLI operations."""

    UNAVAILABLE = "unavailable"
    EXIT_ERROR = "exit-error"
    TIMEOUT = "timeout"
    CANCELLED = "cancelled"
    OUTPUT_LIMIT = "output-limit"


# stringly: edge
# pyrighter: edge
def _binary_host_error_kind_wire(kind: AsyncBinaryHostErrorKind) -> str:
    return kind.value


class AsyncBinaryHostError(Exception):
    """Structured, redacted error raised by ``AsyncBinaryHostClient``."""

    def __init__(
        self,
        kind: AsyncBinaryHostErrorKind,
        operation: str,
        detail: str,
        *,
        returncode: int | None = None,
        stdout: str = "",
        stderr: str = "",
        partial: PartialOutputStatus | None = None,
        extra_secrets: Sequence[str] = (),
    ) -> None:
        self.kind = kind
        self.operation = operation
        self.returncode = returncode
        self.stdout = stdout
        self.stderr = stderr
        self.partial = partial
        self.detail = redact_sensitive(detail, extra_secrets=extra_secrets)
        super().__init__(
            f"binary/host {operation} failed "
            f"({_binary_host_error_kind_wire(self.kind)}: {self.detail})"
        )


@dataclass(frozen=True)
class BinaryHostCommandResult:
    """Decoded completed binary/host CLI result."""

    returncode: int
    stdout: str
    stderr: str
    partial: PartialOutputStatus
    elapsed_secs: float


@dataclass(frozen=True)
class ReadelfOutput:
    """Decoded ``readelf`` / ``llvm-readelf`` inspection output."""

    returncode: int
    stdout: str
    stderr: str
    combined: str
    tool: str
    partial: PartialOutputStatus


@dataclass(frozen=True)
class FileMetadata:
    """Decoded ``file(1)`` metadata diagnostic output."""

    returncode: int
    description: str
    stderr: str
    partial: PartialOutputStatus


@dataclass(frozen=True)
class ObjcopyVersion:
    """Decoded ``objcopy --version`` probe output."""

    returncode: int
    version_line: str
    stdout: str
    stderr: str
    partial: PartialOutputStatus


@dataclass(frozen=True)
class DiskUsageSummary:
    """Decoded ``du -sh`` disk-usage summary."""

    target: Path
    returncode: int
    human_size: str | None
    raw_output: str
    stderr: str
    partial: PartialOutputStatus


def resolve_readelf_binary() -> ReadelfToolPath | None:
    """Locate ``readelf`` or ``llvm-readelf`` on PATH outside the pure manifest."""
    found = shutil.which("readelf") or shutil.which("llvm-readelf")
    return ReadelfToolPath(found) if found is not None else None


def _check_outcome(
    plan: AsyncInvocationPlan,
    outcome: AsyncCommandOutcome,
    *,
    check_exit: bool,
) -> BinaryHostCommandResult:
    stdout_text = outcome.stdout.decode("utf-8", errors="replace")
    stderr_text = outcome.stderr.decode("utf-8", errors="replace")
    match outcome.reason:
        case TerminationReason.COMPLETED:
            rc = outcome.returncode if outcome.returncode is not None else 1
            if check_exit and rc != 0:
                excerpt = (stderr_text or stdout_text).strip()
                raise AsyncBinaryHostError(
                    AsyncBinaryHostErrorKind.EXIT_ERROR,
                    plan.operation,
                    excerpt or f"exit {rc}",
                    returncode=rc,
                    stdout=stdout_text,
                    stderr=stderr_text,
                    partial=outcome.partial,
                    extra_secrets=plan.extra_secrets,
                )
            return BinaryHostCommandResult(
                returncode=rc,
                stdout=stdout_text,
                stderr=stderr_text,
                partial=outcome.partial,
                elapsed_secs=outcome.elapsed_secs,
            )
        case TerminationReason.TIMED_OUT:
            raise AsyncBinaryHostError(
                AsyncBinaryHostErrorKind.TIMEOUT,
                plan.operation,
                "binary/host command timed out",
                stdout=stdout_text,
                stderr=stderr_text,
                partial=outcome.partial,
                extra_secrets=plan.extra_secrets,
            )
        case TerminationReason.CANCELLED:
            raise AsyncBinaryHostError(
                AsyncBinaryHostErrorKind.CANCELLED,
                plan.operation,
                "binary/host command cancelled",
                stdout=stdout_text,
                stderr=stderr_text,
                partial=outcome.partial,
                extra_secrets=plan.extra_secrets,
            )
        case TerminationReason.OUTPUT_LIMIT_EXCEEDED:
            raise AsyncBinaryHostError(
                AsyncBinaryHostErrorKind.OUTPUT_LIMIT,
                plan.operation,
                f"binary/host output limit exceeded on {outcome.exceeded_stream}",
                stdout=stdout_text,
                stderr=stderr_text,
                partial=outcome.partial,
                extra_secrets=plan.extra_secrets,
            )
        case TerminationReason.SPAWN_FAILED:
            kind = (
                AsyncBinaryHostErrorKind.UNAVAILABLE
                if outcome.missing_executable
                else AsyncBinaryHostErrorKind.EXIT_ERROR
            )
            raise AsyncBinaryHostError(
                kind,
                plan.operation,
                outcome.spawn_error or "failed to spawn executable",
                partial=outcome.partial,
                extra_secrets=plan.extra_secrets,
            )
        case _:
            assert_never(outcome.reason)


class AsyncBinaryHostClient:
    """Awaitable typed binary inspection, binutils, and closed ``sudo`` host client."""

    def __init__(
        self,
        options: AsyncBinaryHostOptions | None = None,
        *,
        transport: AsyncCommandTransport | None = None,
    ) -> None:
        self._manifest = AsyncBinaryHostManifest(options)
        self._transport: AsyncCommandTransport = transport or default_async_transport

    @property
    def manifest(self) -> AsyncBinaryHostManifest:
        return self._manifest

    async def _execute(
        self,
        request: AsyncBinaryHostRequest,
        *,
        deadline_secs: float | None = None,
        stdio_mode: StdioMode = StdioMode.CAPTURE,
        cancellation: CancellationToken | None = None,
        check: bool = False,
    ) -> BinaryHostCommandResult:
        plan = self._manifest.render(
            request,
            deadline_secs=deadline_secs,
            stdio_mode=stdio_mode,
            cancellation=cancellation,
        )
        outcome = await self._transport(plan)
        return _check_outcome(plan, outcome, check_exit=check)

    # --- Binary inspection (`readelf`, `file`) ------------------------------

    async def readelf(
        self,
        binary: Path,
        mode: ReadelfMode,
        *,
        tool: ReadelfToolPath | None = None,
        deadline_secs: float | None = None,
        cancellation: CancellationToken | None = None,
        check: bool = False,
    ) -> ReadelfOutput:
        resolved_tool = tool if tool is not None else resolve_readelf_binary()
        if resolved_tool is None:
            raise AsyncBinaryHostError(
                AsyncBinaryHostErrorKind.UNAVAILABLE,
                "readelf",
                "readelf not found on PATH",
            )
        res = await self._execute(
            ReadelfRequest(tool=resolved_tool, mode=mode, binary=binary),
            deadline_secs=deadline_secs,
            cancellation=cancellation,
            check=check,
        )
        return ReadelfOutput(
            returncode=res.returncode,
            stdout=res.stdout,
            stderr=res.stderr,
            combined=res.stdout + res.stderr,
            tool=resolved_tool.value,
            partial=res.partial,
        )

    async def readelf_versions(
        self,
        binary: Path,
        *,
        tool: ReadelfToolPath | None = None,
        deadline_secs: float | None = None,
        cancellation: CancellationToken | None = None,
    ) -> ReadelfOutput:
        return await self.readelf(
            binary,
            ReadelfMode.VERSIONS,
            tool=tool,
            deadline_secs=deadline_secs,
            cancellation=cancellation,
        )

    async def readelf_program_headers(
        self,
        binary: Path,
        *,
        tool: ReadelfToolPath | None = None,
        deadline_secs: float | None = None,
        cancellation: CancellationToken | None = None,
    ) -> ReadelfOutput:
        return await self.readelf(
            binary,
            ReadelfMode.PROGRAM_HEADERS,
            tool=tool,
            deadline_secs=deadline_secs,
            cancellation=cancellation,
        )

    async def readelf_dynamic(
        self,
        binary: Path,
        *,
        tool: ReadelfToolPath | None = None,
        deadline_secs: float | None = None,
        cancellation: CancellationToken | None = None,
    ) -> ReadelfOutput:
        return await self.readelf(
            binary,
            ReadelfMode.DYNAMIC,
            tool=tool,
            deadline_secs=deadline_secs,
            cancellation=cancellation,
        )

    async def file_metadata(
        self,
        target: Path,
        *,
        stdio_mode: StdioMode = StdioMode.CAPTURE,
        deadline_secs: float | None = None,
        cancellation: CancellationToken | None = None,
    ) -> FileMetadata:
        res = await self._execute(
            FileMetadataRequest(target=target),
            deadline_secs=deadline_secs,
            stdio_mode=stdio_mode,
            cancellation=cancellation,
            check=False,
        )
        return FileMetadata(
            returncode=res.returncode,
            description=res.stdout.strip(),
            stderr=res.stderr,
            partial=res.partial,
        )

    # --- Binutils (`objcopy`, `strip`) --------------------------------------

    async def objcopy_version(
        self,
        tool: ObjcopyToolPath,
        *,
        deadline_secs: float | None = None,
        cancellation: CancellationToken | None = None,
        check: bool = True,
    ) -> ObjcopyVersion:
        res = await self._execute(
            ObjcopyVersionRequest(tool=tool),
            deadline_secs=deadline_secs,
            cancellation=cancellation,
            check=check,
        )
        lines = [line.strip() for line in res.stdout.splitlines() if line.strip()]
        return ObjcopyVersion(
            returncode=res.returncode,
            version_line=lines[0] if lines else "",
            stdout=res.stdout,
            stderr=res.stderr,
            partial=res.partial,
        )

    async def objcopy_only_keep_debug(
        self,
        tool: ObjcopyToolPath,
        binary: Path,
        debug_dest: Path,
        *,
        deadline_secs: float | None = None,
        cancellation: CancellationToken | None = None,
        check: bool = True,
    ) -> BinaryHostCommandResult:
        return await self._execute(
            ObjcopyOnlyKeepDebugRequest(
                tool=tool, binary=binary, debug_dest=debug_dest
            ),
            deadline_secs=deadline_secs,
            cancellation=cancellation,
            check=check,
        )

    async def objcopy_add_gnu_debuglink(
        self,
        tool: ObjcopyToolPath,
        binary: Path,
        debug_dest: Path,
        *,
        deadline_secs: float | None = None,
        cancellation: CancellationToken | None = None,
        check: bool = True,
    ) -> BinaryHostCommandResult:
        return await self._execute(
            ObjcopyAddGnuDebuglinkRequest(
                tool=tool, binary=binary, debug_dest=debug_dest
            ),
            deadline_secs=deadline_secs,
            cancellation=cancellation,
            check=check,
        )

    async def strip_binary(
        self,
        tool: StripToolPath,
        binary: Path,
        mode: StripMode,
        *,
        deadline_secs: float | None = None,
        cancellation: CancellationToken | None = None,
        check: bool = True,
    ) -> BinaryHostCommandResult:
        return await self._execute(
            StripBinaryRequest(tool=tool, mode=mode, binary=binary),
            deadline_secs=deadline_secs,
            cancellation=cancellation,
            check=check,
        )

    # --- Host disk usage (`du`) & closed privileged ops (`sudo`) ------------

    async def disk_usage_summary(
        self,
        target: Path,
        *,
        stdio_mode: StdioMode = StdioMode.CAPTURE,
        deadline_secs: float | None = None,
        cancellation: CancellationToken | None = None,
        check: bool = False,
    ) -> DiskUsageSummary:
        res = await self._execute(
            DiskUsageRequest(target=target),
            deadline_secs=deadline_secs,
            stdio_mode=stdio_mode,
            cancellation=cancellation,
            check=check,
        )
        human_size: str | None = None
        first_line = res.stdout.strip().splitlines()[0] if res.stdout.strip() else ""
        if first_line:
            parts = first_line.split(None, 1)
            human_size = parts[0] if parts else None
        return DiskUsageSummary(
            target=target,
            returncode=res.returncode,
            human_size=human_size,
            raw_output=res.stdout,
            stderr=res.stderr,
            partial=res.partial,
        )

    async def sudo_chmod_device(
        self,
        device: DeviceNodePath,
        mode: OctalMode,
        *,
        deadline_secs: float | None = None,
        cancellation: CancellationToken | None = None,
        check: bool = False,
    ) -> BinaryHostCommandResult:
        return await self._execute(
            SudoChmodDeviceRequest(device=device, mode=mode),
            deadline_secs=deadline_secs,
            cancellation=cancellation,
            check=check,
        )

    async def sudo_install_dir(
        self,
        directory: SafeAbsolutePath,
        *,
        uid: int,
        gid: int,
        deadline_secs: float | None = None,
        cancellation: CancellationToken | None = None,
        check: bool = True,
    ) -> BinaryHostCommandResult:
        return await self._execute(
            SudoInstallDirRequest(directory=directory, uid=uid, gid=gid),
            deadline_secs=deadline_secs,
            cancellation=cancellation,
            check=check,
        )

    async def sudo_rm_tree_one_fs(
        self,
        directory: SafeAbsolutePath,
        *,
        stdio_mode: StdioMode = StdioMode.CAPTURE,
        deadline_secs: float | None = None,
        cancellation: CancellationToken | None = None,
        check: bool = False,
    ) -> BinaryHostCommandResult:
        return await self._execute(
            SudoRmTreeOneFsRequest(directory=directory),
            deadline_secs=deadline_secs,
            stdio_mode=stdio_mode,
            cancellation=cancellation,
            check=check,
        )

    async def sudo_rm_scratch_tree(
        self,
        directory: SafeAbsolutePath,
        *,
        deadline_secs: float | None = None,
        cancellation: CancellationToken | None = None,
        check: bool = True,
    ) -> BinaryHostCommandResult:
        return await self._execute(
            SudoRmScratchTreeRequest(directory=directory),
            deadline_secs=deadline_secs,
            cancellation=cancellation,
            check=check,
        )


__all__ = [
    "AsyncBinaryHostClient",
    "AsyncBinaryHostError",
    "AsyncBinaryHostErrorKind",
    "AsyncBinaryHostManifest",
    "AsyncBinaryHostOptions",
    "BinaryHostCommandResult",
    "DeviceNodePath",
    "DiskUsageSummary",
    "FileMetadata",
    "ObjcopyToolPath",
    "ObjcopyVersion",
    "OctalMode",
    "ReadelfMode",
    "ReadelfOutput",
    "ReadelfToolPath",
    "SafeAbsolutePath",
    "StripMode",
    "StripToolPath",
    "resolve_readelf_binary",
]
