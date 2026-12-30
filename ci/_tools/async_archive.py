"""Awaitable typed Python ``tar`` & ``zstd`` archive client (soldr#5721).

Exposes exclusively ``async def`` public operations backed by
``AsyncArchiveManifest`` and ``soldr._async_process`` /
``soldr._async_pipeline``. Zero raw ``tar`` / ``zstd`` argv assembly lives
outside ``async_archive_manifest.py``.
"""

# pyright: strict, reportUnnecessaryComparison=error, reportUnnecessaryContains=error, reportMatchNotExhaustive=error

from __future__ import annotations

import shlex
import sys
from collections.abc import Sequence
from dataclasses import dataclass
from enum import Enum
from pathlib import Path
from typing import assert_never

from ._async_transport import (
    AsyncByteCountOutcome,
    AsyncByteCountTransport,
    AsyncCommandOutcome,
    AsyncCommandTransport,
    AsyncInvocationPlan,
    AsyncPipelineOutcome,
    AsyncPipelinePlan,
    AsyncPipelineTransport,
    CancellationToken,
    OutputLimits,
    PartialOutputStatus,
    PipelineStage,
    TerminationReason,
    default_async_byte_count_transport,
    default_async_pipeline_transport,
    default_async_transport,
    redact_sensitive,
)
from .async_archive_manifest import (
    DEFAULT_WINDOWS_SYSTEM_TAR,
    AsyncArchiveManifest,
    AsyncArchiveOptions,
    ExportSparseTarZstRequest,
    ExtractSparseTarZstRequest,
    ExtractTarRequest,
    ExtractTarZstStrategyRequest,
    ListTarMembersRequest,
    MeasureZstdBytesRequest,
    PackTarZstRequest,
    RecompressZstRequest,
    TarZstdExtractStrategy,
    ZstdDecompressStdoutRequest,
    ZstdDecompressToFileRequest,
)


class AsyncArchiveErrorKind(Enum):
    """Typed failure classification for async archive CLI operations."""

    UNAVAILABLE = "unavailable"
    EXIT_ERROR = "exit-error"
    TIMEOUT = "timeout"
    CANCELLED = "cancelled"
    OUTPUT_LIMIT = "output-limit"


# stringly: edge
# pyrighter: edge
def _archive_error_kind_wire(kind: AsyncArchiveErrorKind) -> str:
    return kind.value


# stringly: edge
# pyrighter: edge
def _pipeline_stage_wire(stage: PipelineStage) -> str:
    return stage.value


# stringly: edge
def _is_win32_platform(name: str) -> bool:
    return name == "win32"


class AsyncArchiveError(Exception):
    """Structured, redacted error raised by ``AsyncArchiveClient``."""

    def __init__(
        self,
        kind: AsyncArchiveErrorKind,
        operation: str,
        detail: str,
        *,
        returncode: int | None = None,
        stage: PipelineStage | None = None,
        partial: PartialOutputStatus | None = None,
        extra_secrets: Sequence[str] = (),
    ) -> None:
        self.kind = kind
        self.operation = operation
        self.returncode = returncode
        self.stage = stage
        self.partial = partial
        self.detail = redact_sensitive(detail, extra_secrets=extra_secrets)
        stage_suffix = f" [{_pipeline_stage_wire(stage)}]" if stage is not None else ""
        super().__init__(
            f"archive {operation}{stage_suffix} failed "
            f"({_archive_error_kind_wire(self.kind)}: {self.detail})"
        )


@dataclass(frozen=True)
class ArchiveCommandResult:
    """Decoded completed single-stage archive CLI result."""

    returncode: int
    stdout: bytes
    stderr: str
    partial: PartialOutputStatus
    elapsed_secs: float


@dataclass(frozen=True)
class ArchivePipelineResult:
    """Decoded completed 2-stage archive pipeline result."""

    upstream_returncode: int
    downstream_returncode: int
    upstream_stderr: str
    downstream_stderr: str
    elapsed_secs: float


def _check_single_outcome(
    plan: AsyncInvocationPlan,
    outcome: AsyncCommandOutcome,
    *,
    check_exit: bool,
) -> int:
    match outcome.reason:
        case TerminationReason.COMPLETED:
            rc = outcome.returncode if outcome.returncode is not None else 1
            if check_exit and rc != 0:
                excerpt = (
                    (outcome.stderr or outcome.stdout)
                    .decode("utf-8", errors="replace")
                    .strip()
                )
                raise AsyncArchiveError(
                    AsyncArchiveErrorKind.EXIT_ERROR,
                    plan.operation,
                    excerpt or f"exit {rc}",
                    returncode=rc,
                    partial=outcome.partial,
                    extra_secrets=plan.extra_secrets,
                )
            return rc
        case TerminationReason.TIMED_OUT:
            raise AsyncArchiveError(
                AsyncArchiveErrorKind.TIMEOUT,
                plan.operation,
                "archive command timed out",
                partial=outcome.partial,
                extra_secrets=plan.extra_secrets,
            )
        case TerminationReason.CANCELLED:
            raise AsyncArchiveError(
                AsyncArchiveErrorKind.CANCELLED,
                plan.operation,
                "archive command cancelled",
                partial=outcome.partial,
                extra_secrets=plan.extra_secrets,
            )
        case TerminationReason.OUTPUT_LIMIT_EXCEEDED:
            raise AsyncArchiveError(
                AsyncArchiveErrorKind.OUTPUT_LIMIT,
                plan.operation,
                f"archive output limit exceeded on {outcome.exceeded_stream}",
                partial=outcome.partial,
                extra_secrets=plan.extra_secrets,
            )
        case TerminationReason.SPAWN_FAILED:
            kind = (
                AsyncArchiveErrorKind.UNAVAILABLE
                if outcome.missing_executable
                else AsyncArchiveErrorKind.EXIT_ERROR
            )
            raise AsyncArchiveError(
                kind,
                plan.operation,
                outcome.spawn_error or "failed to spawn archive executable",
                partial=outcome.partial,
                extra_secrets=plan.extra_secrets,
            )
        case _:
            assert_never(outcome.reason)


def _check_pipeline_outcome(
    plan: AsyncPipelinePlan,
    outcome: AsyncPipelineOutcome,
) -> ArchivePipelineResult:
    up_err = outcome.upstream_stderr.decode("utf-8", errors="replace").strip()
    down_err = outcome.downstream_stderr.decode("utf-8", errors="replace").strip()
    match outcome.reason:
        case TerminationReason.COMPLETED:
            up_rc = (
                outcome.upstream_returncode
                if outcome.upstream_returncode is not None
                else 1
            )
            down_rc = (
                outcome.downstream_returncode
                if outcome.downstream_returncode is not None
                else 1
            )
            if up_rc != 0:
                raise AsyncArchiveError(
                    AsyncArchiveErrorKind.EXIT_ERROR,
                    plan.operation,
                    up_err or f"upstream exited {up_rc}",
                    returncode=up_rc,
                    stage=PipelineStage.UPSTREAM,
                    partial=outcome.upstream_partial,
                    extra_secrets=plan.extra_secrets,
                )
            if down_rc != 0:
                raise AsyncArchiveError(
                    AsyncArchiveErrorKind.EXIT_ERROR,
                    plan.operation,
                    down_err or f"downstream exited {down_rc}",
                    returncode=down_rc,
                    stage=PipelineStage.DOWNSTREAM,
                    partial=outcome.downstream_partial,
                    extra_secrets=plan.extra_secrets,
                )
            return ArchivePipelineResult(
                upstream_returncode=up_rc,
                downstream_returncode=down_rc,
                upstream_stderr=up_err,
                downstream_stderr=down_err,
                elapsed_secs=outcome.elapsed_secs,
            )
        case TerminationReason.TIMED_OUT:
            raise AsyncArchiveError(
                AsyncArchiveErrorKind.TIMEOUT,
                plan.operation,
                "archive pipeline timed out",
                stage=outcome.failed_stage,
                partial=outcome.downstream_partial,
                extra_secrets=plan.extra_secrets,
            )
        case TerminationReason.CANCELLED:
            raise AsyncArchiveError(
                AsyncArchiveErrorKind.CANCELLED,
                plan.operation,
                "archive pipeline cancelled",
                stage=outcome.failed_stage,
                partial=outcome.downstream_partial,
                extra_secrets=plan.extra_secrets,
            )
        case TerminationReason.OUTPUT_LIMIT_EXCEEDED:
            raise AsyncArchiveError(
                AsyncArchiveErrorKind.OUTPUT_LIMIT,
                plan.operation,
                f"archive pipeline output limit exceeded on {outcome.exceeded_stream}",
                stage=outcome.failed_stage,
                partial=outcome.downstream_partial,
                extra_secrets=plan.extra_secrets,
            )
        case TerminationReason.SPAWN_FAILED:
            kind = (
                AsyncArchiveErrorKind.UNAVAILABLE
                if outcome.missing_executable
                else AsyncArchiveErrorKind.EXIT_ERROR
            )
            raise AsyncArchiveError(
                kind,
                plan.operation,
                outcome.spawn_error or "failed to spawn archive pipeline stage",
                stage=outcome.failed_stage,
                partial=outcome.upstream_partial,
                extra_secrets=plan.extra_secrets,
            )
        case _:
            assert_never(outcome.reason)


def _check_byte_count_outcome(
    plan: AsyncInvocationPlan,
    outcome: AsyncByteCountOutcome,
) -> int | None:
    match outcome.reason:
        case TerminationReason.COMPLETED:
            if outcome.returncode != 0:
                return None
            return outcome.stdout_bytes_counted
        case TerminationReason.TIMED_OUT:
            raise AsyncArchiveError(
                AsyncArchiveErrorKind.TIMEOUT,
                plan.operation,
                "zstd byte-count stream timed out",
                partial=outcome.partial,
            )
        case TerminationReason.CANCELLED:
            raise AsyncArchiveError(
                AsyncArchiveErrorKind.CANCELLED,
                plan.operation,
                "zstd byte-count stream cancelled",
                partial=outcome.partial,
            )
        case TerminationReason.OUTPUT_LIMIT_EXCEEDED:
            raise AsyncArchiveError(
                AsyncArchiveErrorKind.OUTPUT_LIMIT,
                plan.operation,
                f"zstd byte-count stderr limit exceeded on {outcome.exceeded_stream}",
                partial=outcome.partial,
            )
        case TerminationReason.SPAWN_FAILED:
            kind = (
                AsyncArchiveErrorKind.UNAVAILABLE
                if outcome.missing_executable
                else AsyncArchiveErrorKind.EXIT_ERROR
            )
            raise AsyncArchiveError(
                kind,
                plan.operation,
                outcome.spawn_error or "failed to spawn zstd",
                partial=outcome.partial,
            )
        case _:
            assert_never(outcome.reason)


def extraction_strategies_for_platform(
    *,
    platform: str | None = None,
    windows_system_tar: Path = DEFAULT_WINDOWS_SYSTEM_TAR,
) -> tuple[TarZstdExtractStrategy, ...]:
    """Return ordered ``TarZstdExtractStrategy`` sequence for the host platform."""
    active = platform if platform is not None else sys.platform
    strategies: list[TarZstdExtractStrategy] = []
    if _is_win32_platform(active) and windows_system_tar.is_file():
        strategies.append(TarZstdExtractStrategy.WINDOWS_SYSTEM_TAR)
    strategies.append(TarZstdExtractStrategy.TAR_FLAG_ZSTD)
    strategies.append(TarZstdExtractStrategy.TAR_USE_UNZSTD)
    return tuple(strategies)


class AsyncArchiveClient:
    """Awaitable typed ``tar`` & ``zstd`` archive client (soldr#5721)."""

    def __init__(
        self,
        options: AsyncArchiveOptions | None = None,
        *,
        transport: AsyncCommandTransport | None = None,
        pipeline_transport: AsyncPipelineTransport | None = None,
        byte_count_transport: AsyncByteCountTransport | None = None,
    ) -> None:
        self._manifest = AsyncArchiveManifest(options)
        self._transport: AsyncCommandTransport = transport or default_async_transport
        self._pipeline_transport: AsyncPipelineTransport = (
            pipeline_transport or default_async_pipeline_transport
        )
        self._byte_count_transport: AsyncByteCountTransport = (
            byte_count_transport or default_async_byte_count_transport
        )

    @property
    def manifest(self) -> AsyncArchiveManifest:
        return self._manifest

    async def pack_tar_zst(
        self,
        stage_dir: Path,
        output: Path,
        *,
        zstd_level: int = 9,
        deadline_secs: float | None = None,
        cancellation: CancellationToken | None = None,
    ) -> ArchivePipelineResult:
        plan = self._manifest.render_pipeline(
            PackTarZstRequest(
                stage_dir=stage_dir, output=output, zstd_level=zstd_level
            ),
            deadline_secs=deadline_secs,
            cancellation=cancellation,
        )
        outcome = await self._pipeline_transport(plan)
        return _check_pipeline_outcome(plan, outcome)

    async def unpack_tar_zst(
        self,
        archive: Path,
        dest: Path,
        *,
        platform: str | None = None,
        windows_system_tar: Path = DEFAULT_WINDOWS_SYSTEM_TAR,
        deadline_secs: float | None = None,
        cancellation: CancellationToken | None = None,
    ) -> None:
        """Extract ``archive`` using the portable platform fallback chain."""
        errors: list[str] = []
        strategies = extraction_strategies_for_platform(
            platform=platform, windows_system_tar=windows_system_tar
        )
        for strategy in strategies:
            plan = self._manifest.render_single(
                ExtractTarZstStrategyRequest(
                    archive=archive,
                    dest=dest,
                    strategy=strategy,
                    windows_system_tar=windows_system_tar,
                ),
                deadline_secs=deadline_secs,
                cancellation=cancellation,
            )
            outcome = await self._transport(plan)
            if (
                outcome.reason is TerminationReason.COMPLETED
                and outcome.returncode == 0
            ):
                return
            if outcome.reason in (
                TerminationReason.TIMED_OUT,
                TerminationReason.CANCELLED,
            ):
                _check_single_outcome(plan, outcome, check_exit=True)
            if outcome.reason is TerminationReason.SPAWN_FAILED:
                errors.append(f"{plan.argv[0]}: {outcome.spawn_error or 'spawn error'}")
            else:
                errors.append(f"{shlex.join(plan.argv)} -> exit {outcome.returncode}")

        intermediate = archive.with_name(archive.name + ".tar")
        try:
            zstd_plan = self._manifest.render_single(
                ZstdDecompressToFileRequest(archive=archive, output=intermediate),
                deadline_secs=deadline_secs,
                cancellation=cancellation,
            )
            zstd_outcome = await self._transport(zstd_plan)
            if (
                zstd_outcome.reason is not TerminationReason.COMPLETED
                or zstd_outcome.returncode != 0
            ):
                errors.append(
                    f"zstd -d -> {zstd_outcome.spawn_error or f'exit {zstd_outcome.returncode}'}"
                )
                raise AsyncArchiveError(
                    AsyncArchiveErrorKind.EXIT_ERROR,
                    "unpack_tar_zst",
                    f"failed to unpack {archive}: {'; '.join(errors)}",
                    returncode=zstd_outcome.returncode,
                    partial=zstd_outcome.partial,
                )
            tar_plan = self._manifest.render_single(
                ExtractTarRequest(archive=intermediate, dest=dest),
                deadline_secs=deadline_secs,
                cancellation=cancellation,
            )
            tar_outcome = await self._transport(tar_plan)
            if (
                tar_outcome.reason is not TerminationReason.COMPLETED
                or tar_outcome.returncode != 0
            ):
                errors.append(
                    f"tar -xf -> {tar_outcome.spawn_error or f'exit {tar_outcome.returncode}'}"
                )
                raise AsyncArchiveError(
                    AsyncArchiveErrorKind.EXIT_ERROR,
                    "unpack_tar_zst",
                    f"failed to unpack {archive}: {'; '.join(errors)}",
                    returncode=tar_outcome.returncode,
                    partial=tar_outcome.partial,
                )
        finally:
            intermediate.unlink(missing_ok=True)

    async def extract_tar(
        self,
        archive: Path,
        dest: Path,
        *,
        deadline_secs: float | None = None,
        cancellation: CancellationToken | None = None,
    ) -> ArchiveCommandResult:
        plan = self._manifest.render_single(
            ExtractTarRequest(archive=archive, dest=dest),
            deadline_secs=deadline_secs,
            cancellation=cancellation,
        )
        outcome = await self._transport(plan)
        rc = _check_single_outcome(plan, outcome, check_exit=True)
        return ArchiveCommandResult(
            returncode=rc,
            stdout=outcome.stdout,
            stderr=outcome.stderr.decode("utf-8", errors="replace"),
            partial=outcome.partial,
            elapsed_secs=outcome.elapsed_secs,
        )

    async def list_tar_members(
        self,
        archive: Path,
        *,
        deadline_secs: float | None = None,
        cancellation: CancellationToken | None = None,
    ) -> tuple[str, ...]:
        plan = self._manifest.render_single(
            ListTarMembersRequest(archive=archive),
            deadline_secs=deadline_secs,
            cancellation=cancellation,
        )
        outcome = await self._transport(plan)
        _check_single_outcome(plan, outcome, check_exit=True)
        return tuple(outcome.stdout.decode("utf-8", errors="replace").splitlines())

    async def decompress_zstd_bytes(
        self,
        archive: Path,
        *,
        max_bytes: int | None = None,
        quiet: bool = False,
        deadline_secs: float | None = None,
        cancellation: CancellationToken | None = None,
    ) -> bytes:
        limits = (
            OutputLimits(max_stdout_bytes=max_bytes) if max_bytes is not None else None
        )
        plan = self._manifest.render_single(
            ZstdDecompressStdoutRequest(archive=archive, quiet=quiet),
            deadline_secs=deadline_secs,
            output_limits=limits,
            cancellation=cancellation,
        )
        outcome = await self._transport(plan)
        _check_single_outcome(plan, outcome, check_exit=True)
        return outcome.stdout

    async def recompress_zst(
        self,
        archive: Path,
        output: Path,
        *,
        zstd_level: int = 9,
        long_window_log: int = 27,
        deadline_secs: float | None = None,
        cancellation: CancellationToken | None = None,
    ) -> ArchivePipelineResult:
        plan = self._manifest.render_pipeline(
            RecompressZstRequest(
                archive=archive,
                output=output,
                zstd_level=zstd_level,
                long_window_log=long_window_log,
            ),
            deadline_secs=deadline_secs,
            cancellation=cancellation,
        )
        outcome = await self._pipeline_transport(plan)
        return _check_pipeline_outcome(plan, outcome)

    async def measure_zstd_compressed_bytes(
        self,
        source: Path,
        *,
        zstd_level: int = 3,
        deadline_secs: float | None = None,
        cancellation: CancellationToken | None = None,
    ) -> int | None:
        plan = self._manifest.render_single(
            MeasureZstdBytesRequest(source=source, zstd_level=zstd_level),
            deadline_secs=deadline_secs,
            cancellation=cancellation,
        )
        outcome = await self._byte_count_transport(plan)
        return _check_byte_count_outcome(plan, outcome)

    async def export_sparse_tar_zst(
        self,
        source_dir: Path,
        output: Path,
        *,
        excludes: Sequence[str] = ("*.iso", "./tmp"),
        zstd_level: int = 3,
        elevate_tar: bool = False,
        deadline_secs: float | None = None,
        cancellation: CancellationToken | None = None,
    ) -> ArchivePipelineResult:
        plan = self._manifest.render_pipeline(
            ExportSparseTarZstRequest(
                source_dir=source_dir,
                output=output,
                excludes=tuple(excludes),
                zstd_level=zstd_level,
                elevate_tar=elevate_tar,
            ),
            deadline_secs=deadline_secs,
            cancellation=cancellation,
        )
        outcome = await self._pipeline_transport(plan)
        return _check_pipeline_outcome(plan, outcome)

    async def extract_sparse_tar_zst(
        self,
        archive: Path,
        dest_dir: Path,
        *,
        deadline_secs: float | None = None,
        cancellation: CancellationToken | None = None,
    ) -> ArchivePipelineResult:
        plan = self._manifest.render_pipeline(
            ExtractSparseTarZstRequest(archive=archive, dest_dir=dest_dir),
            deadline_secs=deadline_secs,
            cancellation=cancellation,
        )
        outcome = await self._pipeline_transport(plan)
        return _check_pipeline_outcome(plan, outcome)


__all__ = [
    "ArchiveCommandResult",
    "ArchivePipelineResult",
    "AsyncArchiveClient",
    "AsyncArchiveError",
    "AsyncArchiveErrorKind",
    "AsyncArchiveManifest",
    "AsyncArchiveOptions",
    "TarZstdExtractStrategy",
    "extraction_strategies_for_platform",
]
