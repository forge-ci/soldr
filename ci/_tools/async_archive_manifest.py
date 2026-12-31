"""Pure, side-effect-free ``tar`` & ``zstd`` archive invocation manifest (soldr#5721).

Only this module spells ``tar``, ``tar.exe``, ``zstd``, and ``sudo tar --sparse``
argument vectors. Rendering performs zero filesystem or subprocess I/O (no
``.resolve()``, no ``shutil.which``) and produces deterministic
``AsyncInvocationPlan`` / ``AsyncPipelinePlan`` records.
"""

# pyright: strict, reportUnnecessaryComparison=error, reportUnnecessaryContains=error, reportMatchNotExhaustive=error

from __future__ import annotations

from dataclasses import dataclass, field
from enum import Enum
from pathlib import Path, PurePosixPath
from typing import assert_never

from ._async_transport import (
    AsyncCommandPolicy,
    AsyncInvocationPlan,
    AsyncPipelinePlan,
    AsyncToolId,
    CancellationToken,
    OutputLimits,
    StdioMode,
)

DEFAULT_WINDOWS_SYSTEM_TAR = Path(r"C:\Windows\System32\tar.exe")


@dataclass(frozen=True)
class ZstdLimits:
    min_level: int = 1
    max_level: int = 22
    min_long_window_log: int = 10
    max_long_window_log: int = 31


ZSTD_LIMITS = ZstdLimits()


def _reject_control_chars(value: str, label: str) -> None:
    if "\x00" in value or "\n" in value or "\r" in value:
        raise ValueError(f"{label} must not contain NUL or newline characters")


def _reject_flag_prefix(value: str, label: str) -> None:
    if value.startswith("-"):
        raise ValueError(f"{label} must not start with '-': {value!r}")


def _validate_path_arg(path: Path | str, label: str) -> str:
    raw = str(path)
    if not raw:
        raise ValueError(f"{label} must be non-empty")
    _reject_control_chars(raw, label)
    _reject_flag_prefix(raw, label)
    return raw


def _validate_absolute_nonroot_posix_path(path: Path | str, label: str) -> str:
    raw = _validate_path_arg(path, label)
    if not raw.startswith("/"):
        raise ValueError(f"{label} must be an absolute POSIX path: {raw!r}")
    parts = PurePosixPath(raw).parts
    if ".." in parts:
        raise ValueError(f"{label} must not contain '..' traversal: {raw!r}")
    if len(parts) < 3:
        raise ValueError(
            f"{label} must not target '/' or a top-level root directory: {raw!r}"
        )
    return raw


def _validate_zstd_level(level: int) -> int:
    if not (ZSTD_LIMITS.min_level <= level <= ZSTD_LIMITS.max_level):
        raise ValueError(
            f"zstd compression level must be in {ZSTD_LIMITS.min_level}..{ZSTD_LIMITS.max_level}, "
            f"got {level!r}"
        )
    return level


def _validate_long_window_log(window_log: int) -> int:
    if window_log != 0 and not (
        ZSTD_LIMITS.min_long_window_log <= window_log <= ZSTD_LIMITS.max_long_window_log
    ):
        raise ValueError(
            f"zstd long_window_log must be 0 or in "
            f"{ZSTD_LIMITS.min_long_window_log}..{ZSTD_LIMITS.max_long_window_log}, got {window_log!r}"
        )
    return window_log


def _validate_exclude_pattern(pattern: str) -> str:
    if not pattern:
        raise ValueError("tar exclude pattern must be non-empty")
    _reject_control_chars(pattern, "tar exclude pattern")
    _reject_flag_prefix(pattern, "tar exclude pattern")
    return pattern


# stringly: edge
def _validate_windows_tar_basename(raw: str) -> None:
    base = PurePosixPath(raw.replace("\\", "/")).name.lower()
    if base != "tar.exe":
        raise ValueError(f"expected Windows tar.exe path, got: {raw!r}")


class TarZstdExtractStrategy(Enum):
    """Explicit strategy ordering for extracting ``.tar.zst`` archives."""

    WINDOWS_SYSTEM_TAR = "windows-system-tar"
    TAR_FLAG_ZSTD = "tar-flag-zstd"
    TAR_USE_UNZSTD = "tar-use-unzstd"


@dataclass(frozen=True)
class AsyncArchiveOptions:
    """Immutable defaults for ``AsyncArchiveManifest`` / ``AsyncArchiveClient``."""

    tar_program: str = "tar"
    zstd_program: str = "zstd"
    sudo_program: str = "sudo"
    deadline_secs: float = 300.0
    cleanup_budget_secs: float = 2.0
    output_limits: OutputLimits = field(default_factory=OutputLimits)
    cancellation: CancellationToken | None = None

    def __post_init__(self) -> None:
        if self.deadline_secs <= 0:
            raise ValueError(
                f"deadline_secs must be positive, got {self.deadline_secs!r}"
            )
        _validate_path_arg(self.tar_program, "tar program")
        _validate_path_arg(self.zstd_program, "zstd program")
        _validate_path_arg(self.sudo_program, "sudo program")


# --- Typed Archive Requests -------------------------------------------------


@dataclass(frozen=True)
class PackTarZstRequest:
    """Stream ``tar -cf - -C <stage_dir> . | zstd -<level> -T0 -f -q -o <output>``."""

    stage_dir: Path
    output: Path
    zstd_level: int = 9

    def __post_init__(self) -> None:
        _validate_path_arg(self.stage_dir, "stage_dir")
        _validate_path_arg(self.output, "output")
        _validate_zstd_level(self.zstd_level)


@dataclass(frozen=True)
class ExtractTarZstStrategyRequest:
    """Extract ``archive`` into ``dest`` using one explicit ``TarZstdExtractStrategy``."""

    archive: Path
    dest: Path
    strategy: TarZstdExtractStrategy
    windows_system_tar: Path = DEFAULT_WINDOWS_SYSTEM_TAR

    def __post_init__(self) -> None:
        _validate_path_arg(self.archive, "archive")
        _validate_path_arg(self.dest, "dest")
        if self.strategy is TarZstdExtractStrategy.WINDOWS_SYSTEM_TAR:
            raw = _validate_path_arg(self.windows_system_tar, "windows_system_tar")
            _validate_windows_tar_basename(raw)


@dataclass(frozen=True)
class ExtractTarRequest:
    """Extract an archive via ``tar -xf <archive> -C <dest>``."""

    archive: Path
    dest: Path

    def __post_init__(self) -> None:
        _validate_path_arg(self.archive, "archive")
        _validate_path_arg(self.dest, "dest")


@dataclass(frozen=True)
class ListTarMembersRequest:
    """List archive members via ``tar --list --file <archive>``."""

    archive: Path

    def __post_init__(self) -> None:
        _validate_path_arg(self.archive, "archive")


@dataclass(frozen=True)
class ZstdDecompressToFileRequest:
    """Decompress ``archive`` to ``output`` via ``zstd -d -f -q -o <output> <archive>``."""

    archive: Path
    output: Path

    def __post_init__(self) -> None:
        _validate_path_arg(self.archive, "archive")
        _validate_path_arg(self.output, "output")


@dataclass(frozen=True)
class ZstdDecompressStdoutRequest:
    """Decompress ``archive`` to stdout via ``zstd -d -c <archive>``."""

    archive: Path
    quiet: bool = False

    def __post_init__(self) -> None:
        _validate_path_arg(self.archive, "archive")


@dataclass(frozen=True)
class RecompressZstRequest:
    """Stream ``zstd -d -c <archive> | zstd -<lvl> [--long=<N>] -T0 -f -q -o <output>``."""

    archive: Path
    output: Path
    zstd_level: int = 9
    long_window_log: int = 27

    def __post_init__(self) -> None:
        _validate_path_arg(self.archive, "archive")
        _validate_path_arg(self.output, "output")
        _validate_zstd_level(self.zstd_level)
        _validate_long_window_log(self.long_window_log)


@dataclass(frozen=True)
class MeasureZstdBytesRequest:
    """Stream ``zstd -q -T0 -<level> -c <source>`` to count compressed bytes."""

    source: Path
    zstd_level: int = 3

    def __post_init__(self) -> None:
        _validate_path_arg(self.source, "source")
        _validate_zstd_level(self.zstd_level)


@dataclass(frozen=True)
class ExportSparseTarZstRequest:
    """Stream ``[sudo] tar --sparse [--exclude=...] -C <source_dir> -cf - . | zstd -q -T0 -<lvl> -c``."""

    source_dir: Path
    output: Path
    excludes: tuple[str, ...] = ("*.iso", "./tmp")
    zstd_level: int = 3
    elevate_tar: bool = False

    def __post_init__(self) -> None:
        if self.elevate_tar:
            _validate_absolute_nonroot_posix_path(
                self.source_dir, "elevated sparse tar source_dir"
            )
        else:
            _validate_path_arg(self.source_dir, "source_dir")
        _validate_path_arg(self.output, "output")
        _validate_zstd_level(self.zstd_level)
        for pattern in self.excludes:
            _validate_exclude_pattern(pattern)


@dataclass(frozen=True)
class ExtractSparseTarZstRequest:
    """Stream ``zstd -q -d -c <archive> | tar --sparse -xf - -C <dest_dir>``."""

    archive: Path
    dest_dir: Path

    def __post_init__(self) -> None:
        _validate_path_arg(self.archive, "archive")
        _validate_path_arg(self.dest_dir, "dest_dir")


SingleArchiveRequest = (
    ExtractTarZstStrategyRequest
    | ExtractTarRequest
    | ListTarMembersRequest
    | ZstdDecompressToFileRequest
    | ZstdDecompressStdoutRequest
    | MeasureZstdBytesRequest
)

PipelineArchiveRequest = (
    PackTarZstRequest
    | RecompressZstRequest
    | ExportSparseTarZstRequest
    | ExtractSparseTarZstRequest
)


class AsyncArchiveManifest:
    """Pure renderer translating typed archive requests into invocation/pipeline plans."""

    def __init__(self, options: AsyncArchiveOptions | None = None) -> None:
        self._options = options or AsyncArchiveOptions()

    @property
    def options(self) -> AsyncArchiveOptions:
        return self._options

    def _policy(
        self,
        *,
        deadline_secs: float | None = None,
        output_limits: OutputLimits | None = None,
        cancellation: CancellationToken | None = None,
    ) -> AsyncCommandPolicy:
        effective_deadline = (
            deadline_secs if deadline_secs is not None else self._options.deadline_secs
        )
        if effective_deadline <= 0:
            raise ValueError(
                f"deadline_secs must be positive, got {effective_deadline!r}"
            )
        return AsyncCommandPolicy(
            deadline_secs=effective_deadline,
            cleanup_budget_secs=self._options.cleanup_budget_secs,
            output_limits=output_limits or self._options.output_limits,
            cancellation=(
                cancellation if cancellation is not None else self._options.cancellation
            ),
        )

    def render_single(
        self,
        request: SingleArchiveRequest,
        *,
        deadline_secs: float | None = None,
        output_limits: OutputLimits | None = None,
        cancellation: CancellationToken | None = None,
        stdio_mode: StdioMode = StdioMode.CAPTURE,
    ) -> AsyncInvocationPlan:
        policy = self._policy(
            deadline_secs=deadline_secs,
            output_limits=output_limits,
            cancellation=cancellation,
        )
        tar = self._options.tar_program
        zstd = self._options.zstd_program
        match request:
            case ExtractTarZstStrategyRequest(
                archive=archive,
                dest=dest,
                strategy=strategy,
                windows_system_tar=win_tar,
            ):
                match strategy:
                    case TarZstdExtractStrategy.WINDOWS_SYSTEM_TAR:
                        argv = (str(win_tar), "-xf", str(archive), "-C", str(dest))
                    case TarZstdExtractStrategy.TAR_FLAG_ZSTD:
                        argv = (tar, "--zstd", "-xf", str(archive), "-C", str(dest))
                    case TarZstdExtractStrategy.TAR_USE_UNZSTD:
                        argv = (
                            tar,
                            "--use-compress-program=unzstd",
                            "-xf",
                            str(archive),
                            "-C",
                            str(dest),
                        )
                    case _:
                        assert_never(strategy)
                return AsyncInvocationPlan(
                    tool=AsyncToolId.TAR,
                    operation="extract_tar_zst",
                    argv=argv,
                    policy=policy,
                    stdio_mode=stdio_mode,
                )
            case ExtractTarRequest(archive=archive, dest=dest):
                return AsyncInvocationPlan(
                    tool=AsyncToolId.TAR,
                    operation="extract_tar",
                    argv=(tar, "-xf", str(archive), "-C", str(dest)),
                    policy=policy,
                    stdio_mode=stdio_mode,
                )
            case ListTarMembersRequest(archive=archive):
                return AsyncInvocationPlan(
                    tool=AsyncToolId.TAR,
                    operation="list_tar_members",
                    argv=(tar, "--list", "--file", str(archive)),
                    policy=policy,
                    stdio_mode=stdio_mode,
                )
            case ZstdDecompressToFileRequest(archive=archive, output=output):
                return AsyncInvocationPlan(
                    tool=AsyncToolId.ZSTD,
                    operation="zstd_decompress_file",
                    argv=(zstd, "-d", "-f", "-q", "-o", str(output), str(archive)),
                    policy=policy,
                    stdio_mode=stdio_mode,
                )
            case ZstdDecompressStdoutRequest(archive=archive, quiet=quiet):
                argv_z: tuple[str, ...] = (
                    (zstd, "-q", "-d", "-c", str(archive))
                    if quiet
                    else (zstd, "-d", "-c", str(archive))
                )
                return AsyncInvocationPlan(
                    tool=AsyncToolId.ZSTD,
                    operation="zstd_decompress_stdout",
                    argv=argv_z,
                    policy=policy,
                    stdio_mode=stdio_mode,
                )
            case MeasureZstdBytesRequest(source=source, zstd_level=level):
                return AsyncInvocationPlan(
                    tool=AsyncToolId.ZSTD,
                    operation="measure_zstd_bytes",
                    argv=(zstd, "-q", "-T0", f"-{level}", "-c", str(source)),
                    policy=policy,
                    stdio_mode=StdioMode.CAPTURE,
                )
            case _:
                assert_never(request)

    def render_pipeline(
        self,
        request: PipelineArchiveRequest,
        *,
        deadline_secs: float | None = None,
        output_limits: OutputLimits | None = None,
        cancellation: CancellationToken | None = None,
    ) -> AsyncPipelinePlan:
        policy = self._policy(
            deadline_secs=deadline_secs,
            output_limits=output_limits,
            cancellation=cancellation,
        )
        tar = self._options.tar_program
        zstd = self._options.zstd_program
        sudo = self._options.sudo_program
        match request:
            case PackTarZstRequest(
                stage_dir=stage_dir, output=output, zstd_level=level
            ):
                upstream = AsyncInvocationPlan(
                    tool=AsyncToolId.TAR,
                    operation="pack_tar_stage",
                    argv=(tar, "-cf", "-", "-C", str(stage_dir), "."),
                    policy=policy,
                )
                downstream = AsyncInvocationPlan(
                    tool=AsyncToolId.ZSTD,
                    operation="pack_zstd_stage",
                    argv=(zstd, f"-{level}", "-T0", "-f", "-q", "-o", str(output)),
                    policy=policy,
                )
                return AsyncPipelinePlan(
                    operation="pack_tar_zst",
                    upstream=upstream,
                    downstream=downstream,
                    policy=policy,
                )
            case RecompressZstRequest(
                archive=archive,
                output=output,
                zstd_level=level,
                long_window_log=window_log,
            ):
                enc_argv: list[str] = [zstd, f"-{level}"]
                if window_log > 0:
                    enc_argv.append(f"--long={window_log}")
                enc_argv.extend(["-T0", "-f", "-q", "-o", str(output)])
                upstream = AsyncInvocationPlan(
                    tool=AsyncToolId.ZSTD,
                    operation="recompress_decode_stage",
                    argv=(zstd, "-d", "-c", str(archive)),
                    policy=policy,
                )
                downstream = AsyncInvocationPlan(
                    tool=AsyncToolId.ZSTD,
                    operation="recompress_encode_stage",
                    argv=tuple(enc_argv),
                    policy=policy,
                )
                return AsyncPipelinePlan(
                    operation="recompress_zst",
                    upstream=upstream,
                    downstream=downstream,
                    policy=policy,
                )
            case ExportSparseTarZstRequest(
                source_dir=source_dir,
                output=output,
                excludes=excludes,
                zstd_level=level,
                elevate_tar=elevate,
            ):
                tar_argv: list[str] = [sudo, tar] if elevate else [tar]
                tar_argv.append("--sparse")
                for pattern in excludes:
                    tar_argv.append(f"--exclude={pattern}")
                tar_argv.extend(["-C", str(source_dir), "-cf", "-", "."])
                upstream = AsyncInvocationPlan(
                    tool=AsyncToolId.SUDO if elevate else AsyncToolId.TAR,
                    operation="export_sparse_tar_stage",
                    argv=tuple(tar_argv),
                    policy=policy,
                )
                downstream = AsyncInvocationPlan(
                    tool=AsyncToolId.ZSTD,
                    operation="export_sparse_zstd_stage",
                    argv=(zstd, "-q", "-T0", f"-{level}", "-c"),
                    policy=policy,
                )
                return AsyncPipelinePlan(
                    operation="export_sparse_tar_zst",
                    upstream=upstream,
                    downstream=downstream,
                    policy=policy,
                    stdout_path=output,
                )
            case ExtractSparseTarZstRequest(archive=archive, dest_dir=dest_dir):
                upstream = AsyncInvocationPlan(
                    tool=AsyncToolId.ZSTD,
                    operation="extract_sparse_zstd_stage",
                    argv=(zstd, "-q", "-d", "-c", str(archive)),
                    policy=policy,
                )
                downstream = AsyncInvocationPlan(
                    tool=AsyncToolId.TAR,
                    operation="extract_sparse_tar_stage",
                    argv=(tar, "--sparse", "-xf", "-", "-C", str(dest_dir)),
                    policy=policy,
                )
                return AsyncPipelinePlan(
                    operation="extract_sparse_tar_zst",
                    upstream=upstream,
                    downstream=downstream,
                    policy=policy,
                )
            case _:
                assert_never(request)


__all__ = [
    "DEFAULT_WINDOWS_SYSTEM_TAR",
    "ZSTD_LIMITS",
    "AsyncArchiveManifest",
    "AsyncArchiveOptions",
    "ExportSparseTarZstRequest",
    "ExtractSparseTarZstRequest",
    "ExtractTarRequest",
    "ExtractTarZstStrategyRequest",
    "ListTarMembersRequest",
    "MeasureZstdBytesRequest",
    "PackTarZstRequest",
    "PipelineArchiveRequest",
    "RecompressZstRequest",
    "SingleArchiveRequest",
    "TarZstdExtractStrategy",
    "ZstdDecompressStdoutRequest",
    "ZstdDecompressToFileRequest",
    "ZstdLimits",
]
