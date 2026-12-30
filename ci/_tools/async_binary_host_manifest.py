"""Pure manifest for native binary inspection, binutils & privileged host ops (soldr#5721).

Only this module spells ``readelf`` / ``llvm-readelf``, ``file``,
``objcopy`` / ``llvm-objcopy`` / ``rust-objcopy``, ``strip`` / ``llvm-strip``,
``du``, and strictly enumerated privileged ``sudo`` host-ops argument vectors.
Zero filesystem I/O, zero ``.resolve()``, zero ``shutil.which()``, and zero
generic ``sudo(argv)`` escape hatches.
"""

# pyright: strict, reportUnnecessaryComparison=error, reportUnnecessaryContains=error, reportMatchNotExhaustive=error

from __future__ import annotations

import re
from dataclasses import dataclass, field
from enum import Enum
from pathlib import Path, PurePosixPath
from typing import assert_never

from ._async_transport import (
    AsyncCommandPolicy,
    AsyncInvocationPlan,
    AsyncToolId,
    CancellationToken,
    OutputLimits,
    StdioMode,
)

_OCTAL_MODE_RE = re.compile(r"^0?[0-7]{3,4}$")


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


def _normalized_basename(raw: str) -> str:
    base = PurePosixPath(raw.replace("\\", "/")).name.lower()
    return base[:-4] if base.endswith(".exe") else base


_READELF_BASENAMES: frozenset[str] = frozenset({"readelf", "llvm-readelf"})
_OBJCOPY_BASENAMES: frozenset[str] = frozenset(
    {"objcopy", "llvm-objcopy", "rust-objcopy"}
)
_STRIP_BASENAMES: frozenset[str] = frozenset({"strip", "llvm-strip"})


# pyrighter: edge
# stringly: edge
def _validate_readelf_basename(raw: str) -> None:
    base = _normalized_basename(raw)
    if base not in _READELF_BASENAMES and not base.endswith("-readelf"):
        raise ValueError(f"expected readelf executable, got: {raw!r}")


# pyrighter: edge
# stringly: edge
def _validate_objcopy_basename(raw: str) -> None:
    base = _normalized_basename(raw)
    if base not in _OBJCOPY_BASENAMES and not base.endswith("-objcopy"):
        raise ValueError(f"expected objcopy executable, got: {raw!r}")


# pyrighter: edge
# stringly: edge
def _validate_strip_basename(raw: str) -> None:
    base = _normalized_basename(raw)
    if base not in _STRIP_BASENAMES and not base.endswith("-strip"):
        raise ValueError(f"expected strip executable, got: {raw!r}")


@dataclass(frozen=True)
class ReadelfToolPath:
    """Validated ``readelf`` / ``llvm-readelf`` / ``*-readelf`` executable."""

    value: str

    def __post_init__(self) -> None:
        raw = _validate_path_arg(self.value, "readelf tool")
        _validate_readelf_basename(raw)


@dataclass(frozen=True)
class ObjcopyToolPath:
    """Validated ``objcopy`` / ``llvm-objcopy`` / ``rust-objcopy`` / ``*-objcopy`` executable."""

    value: str

    def __post_init__(self) -> None:
        raw = _validate_path_arg(self.value, "objcopy tool")
        _validate_objcopy_basename(raw)


@dataclass(frozen=True)
class StripToolPath:
    """Validated ``strip`` / ``llvm-strip`` / ``*-strip`` executable."""

    value: str

    def __post_init__(self) -> None:
        raw = _validate_path_arg(self.value, "strip tool")
        _validate_strip_basename(raw)


@dataclass(frozen=True)
class SafeAbsolutePath:
    """Validated absolute non-root POSIX path safe for privileged host operations.

    Rejects relative paths, ``/``, top-level system roots (``/usr``, ``/opt``,
    ``/mnt``, ``/etc``, ``/tmp``, etc.), ``..`` traversals, and control chars.
    """

    value: str

    def __post_init__(self) -> None:
        raw = _validate_path_arg(self.value, "privileged path")
        if not raw.startswith("/"):
            raise ValueError(f"privileged path must be absolute: {raw!r}")
        parts = PurePosixPath(raw).parts
        if ".." in parts:
            raise ValueError(f"privileged path must not contain '..': {raw!r}")
        if len(parts) < 3:
            raise ValueError(
                f"privileged path must not target '/' or a top-level root: {raw!r}"
            )

    @classmethod
    def from_path(cls, path: Path) -> SafeAbsolutePath:
        return cls(str(path))


@dataclass(frozen=True)
class DeviceNodePath:
    """Validated Linux device node path under ``/dev/`` (e.g. ``/dev/kvm``)."""

    value: str

    def __post_init__(self) -> None:
        raw = _validate_path_arg(self.value, "device node path")
        if any(ch.isspace() for ch in raw):
            raise ValueError(f"device node path must not contain whitespace: {raw!r}")
        if not raw.startswith("/dev/"):
            raise ValueError(f"device node path must be under /dev/: {raw!r}")
        parts = PurePosixPath(raw).parts
        if ".." in parts or len(parts) < 3:
            raise ValueError(f"invalid device node path: {raw!r}")


@dataclass(frozen=True)
class OctalMode:
    """Validated POSIX octal mode such as ``0666``."""

    value: str

    def __post_init__(self) -> None:
        _reject_control_chars(self.value, "octal mode")
        if not _OCTAL_MODE_RE.match(self.value):
            raise ValueError(f"invalid octal mode: {self.value!r}")


class ReadelfMode(Enum):
    """Sealed ``readelf`` inspection flag selector."""

    VERSIONS = "-V"
    PROGRAM_HEADERS = "-l"
    DYNAMIC = "-d"


class StripMode(Enum):
    """Sealed ``strip`` flag selector."""

    STRIP_DEBUG = "--strip-debug"
    LOCAL_SYMBOLS = "-x"


# stringly: edge
# pyrighter: edge
def _readelf_mode_wire(mode: ReadelfMode) -> str:
    return mode.value


# stringly: edge
# pyrighter: edge
def _strip_mode_wire(mode: StripMode) -> str:
    return mode.value


@dataclass(frozen=True)
class AsyncBinaryHostOptions:
    """Immutable options for ``AsyncBinaryHostManifest`` / ``AsyncBinaryHostClient``."""

    file_program: str = "file"
    du_program: str = "du"
    sudo_program: str = "sudo"
    deadline_secs: float = 120.0
    cleanup_budget_secs: float = 2.0
    output_limits: OutputLimits = field(default_factory=OutputLimits)
    cancellation: CancellationToken | None = None

    def __post_init__(self) -> None:
        if self.deadline_secs <= 0:
            raise ValueError(
                f"deadline_secs must be positive, got {self.deadline_secs!r}"
            )
        _validate_path_arg(self.file_program, "file program")
        _validate_path_arg(self.du_program, "du program")
        _validate_path_arg(self.sudo_program, "sudo program")


# --- Typed Requests ---------------------------------------------------------


@dataclass(frozen=True)
class ReadelfRequest:
    """Run ``<readelf> <-V|-l|-d> <binary>``."""

    tool: ReadelfToolPath
    mode: ReadelfMode
    binary: Path

    def __post_init__(self) -> None:
        _validate_path_arg(self.binary, "ELF binary path")


@dataclass(frozen=True)
class FileMetadataRequest:
    """Run ``file <target>``."""

    target: Path

    def __post_init__(self) -> None:
        _validate_path_arg(self.target, "file target path")


@dataclass(frozen=True)
class ObjcopyVersionRequest:
    """Run ``<objcopy> --version``."""

    tool: ObjcopyToolPath


@dataclass(frozen=True)
class ObjcopyOnlyKeepDebugRequest:
    """Run ``<objcopy> --only-keep-debug <binary> <debug_dest>``."""

    tool: ObjcopyToolPath
    binary: Path
    debug_dest: Path

    def __post_init__(self) -> None:
        _validate_path_arg(self.binary, "binary path")
        _validate_path_arg(self.debug_dest, "debug_dest path")


@dataclass(frozen=True)
class ObjcopyAddGnuDebuglinkRequest:
    """Run ``<objcopy> --add-gnu-debuglink=<debug_dest> <binary>``."""

    tool: ObjcopyToolPath
    binary: Path
    debug_dest: Path

    def __post_init__(self) -> None:
        _validate_path_arg(self.binary, "binary path")
        _validate_path_arg(self.debug_dest, "debug_dest path")


@dataclass(frozen=True)
class StripBinaryRequest:
    """Run ``<strip> <--strip-debug|-x> <binary>``."""

    tool: StripToolPath
    mode: StripMode
    binary: Path

    def __post_init__(self) -> None:
        _validate_path_arg(self.binary, "binary path")


@dataclass(frozen=True)
class DiskUsageRequest:
    """Run ``du -sh <target>``."""

    target: Path

    def __post_init__(self) -> None:
        _validate_path_arg(self.target, "du target path")


@dataclass(frozen=True)
class SudoChmodDeviceRequest:
    """Run ``sudo chmod <mode> <device>``."""

    device: DeviceNodePath
    mode: OctalMode


@dataclass(frozen=True)
class SudoInstallDirRequest:
    """Run ``sudo install -d -o <uid> -g <gid> <directory>``."""

    directory: SafeAbsolutePath
    uid: int
    gid: int

    def __post_init__(self) -> None:
        if self.uid < 0 or self.gid < 0:
            raise ValueError(
                f"uid and gid must be non-negative, got uid={self.uid}, gid={self.gid}"
            )


@dataclass(frozen=True)
class SudoRmTreeOneFsRequest:
    """Run ``sudo rm -rf --one-file-system -- <directory>``."""

    directory: SafeAbsolutePath


@dataclass(frozen=True)
class SudoRmScratchTreeRequest:
    """Run ``sudo rm -rf -- <directory>``."""

    directory: SafeAbsolutePath


AsyncBinaryHostRequest = (
    ReadelfRequest
    | FileMetadataRequest
    | ObjcopyVersionRequest
    | ObjcopyOnlyKeepDebugRequest
    | ObjcopyAddGnuDebuglinkRequest
    | StripBinaryRequest
    | DiskUsageRequest
    | SudoChmodDeviceRequest
    | SudoInstallDirRequest
    | SudoRmTreeOneFsRequest
    | SudoRmScratchTreeRequest
)


@dataclass(frozen=True)
class _RenderedBinaryHostOp:
    tool: AsyncToolId
    operation: str
    argv: tuple[str, ...]


_BinaryInspectRequest = (
    ReadelfRequest
    | FileMetadataRequest
    | ObjcopyVersionRequest
    | ObjcopyOnlyKeepDebugRequest
    | ObjcopyAddGnuDebuglinkRequest
    | StripBinaryRequest
)

_HostOpRequest = (
    DiskUsageRequest
    | SudoChmodDeviceRequest
    | SudoInstallDirRequest
    | SudoRmTreeOneFsRequest
    | SudoRmScratchTreeRequest
)


def _render_binary_op(
    options: AsyncBinaryHostOptions, request: _BinaryInspectRequest
) -> _RenderedBinaryHostOp:
    match request:
        case ReadelfRequest(tool=tool, mode=mode, binary=binary):
            return _RenderedBinaryHostOp(
                AsyncToolId.READELF,
                "readelf",
                (tool.value, _readelf_mode_wire(mode), str(binary)),
            )
        case FileMetadataRequest(target=target):
            return _RenderedBinaryHostOp(
                AsyncToolId.FILE,
                "file_metadata",
                (options.file_program, str(target)),
            )
        case ObjcopyVersionRequest(tool=tool):
            return _RenderedBinaryHostOp(
                AsyncToolId.OBJCOPY,
                "objcopy_version",
                (tool.value, "--version"),
            )
        case ObjcopyOnlyKeepDebugRequest(
            tool=tool, binary=binary, debug_dest=debug_dest
        ):
            return _RenderedBinaryHostOp(
                AsyncToolId.OBJCOPY,
                "objcopy_only_keep_debug",
                (tool.value, "--only-keep-debug", str(binary), str(debug_dest)),
            )
        case ObjcopyAddGnuDebuglinkRequest(
            tool=tool, binary=binary, debug_dest=debug_dest
        ):
            return _RenderedBinaryHostOp(
                AsyncToolId.OBJCOPY,
                "objcopy_add_gnu_debuglink",
                (tool.value, f"--add-gnu-debuglink={debug_dest}", str(binary)),
            )
        case StripBinaryRequest(tool=tool, mode=mode, binary=binary):
            return _RenderedBinaryHostOp(
                AsyncToolId.STRIP,
                "strip_binary",
                (tool.value, _strip_mode_wire(mode), str(binary)),
            )
        case _:
            assert_never(request)


def _render_host_op(
    options: AsyncBinaryHostOptions, request: _HostOpRequest
) -> _RenderedBinaryHostOp:
    sudo = options.sudo_program
    match request:
        case DiskUsageRequest(target=target):
            return _RenderedBinaryHostOp(
                AsyncToolId.DU,
                "disk_usage",
                (options.du_program, "-sh", str(target)),
            )
        case SudoChmodDeviceRequest(device=device, mode=mode):
            return _RenderedBinaryHostOp(
                AsyncToolId.SUDO,
                "sudo_chmod_device",
                (sudo, "chmod", mode.value, device.value),
            )
        case SudoInstallDirRequest(directory=directory, uid=uid, gid=gid):
            return _RenderedBinaryHostOp(
                AsyncToolId.SUDO,
                "sudo_install_dir",
                (
                    sudo,
                    "install",
                    "-d",
                    "-o",
                    str(uid),
                    "-g",
                    str(gid),
                    directory.value,
                ),
            )
        case SudoRmTreeOneFsRequest(directory=directory):
            return _RenderedBinaryHostOp(
                AsyncToolId.SUDO,
                "sudo_rm_tree_one_fs",
                (sudo, "rm", "-rf", "--one-file-system", "--", directory.value),
            )
        case SudoRmScratchTreeRequest(directory=directory):
            return _RenderedBinaryHostOp(
                AsyncToolId.SUDO,
                "sudo_rm_scratch_tree",
                (sudo, "rm", "-rf", "--", directory.value),
            )
        case _:
            assert_never(request)


class AsyncBinaryHostManifest:
    """Pure renderer for binary inspection, binutils, and closed ``sudo`` host ops."""

    def __init__(self, options: AsyncBinaryHostOptions | None = None) -> None:
        self._options = options or AsyncBinaryHostOptions()

    @property
    def options(self) -> AsyncBinaryHostOptions:
        return self._options

    def render(
        self,
        request: AsyncBinaryHostRequest,
        *,
        deadline_secs: float | None = None,
        stdio_mode: StdioMode = StdioMode.CAPTURE,
        cancellation: CancellationToken | None = None,
    ) -> AsyncInvocationPlan:
        effective_deadline = (
            deadline_secs if deadline_secs is not None else self._options.deadline_secs
        )
        if effective_deadline <= 0:
            raise ValueError(
                f"deadline_secs must be positive, got {effective_deadline!r}"
            )
        policy = AsyncCommandPolicy(
            deadline_secs=effective_deadline,
            cleanup_budget_secs=self._options.cleanup_budget_secs,
            output_limits=self._options.output_limits,
            cancellation=(
                cancellation if cancellation is not None else self._options.cancellation
            ),
        )
        if isinstance(
            request,
            (
                ReadelfRequest,
                FileMetadataRequest,
                ObjcopyVersionRequest,
                ObjcopyOnlyKeepDebugRequest,
                ObjcopyAddGnuDebuglinkRequest,
                StripBinaryRequest,
            ),
        ):
            rendered = _render_binary_op(self._options, request)
        else:
            rendered = _render_host_op(self._options, request)
        return AsyncInvocationPlan(
            tool=rendered.tool,
            operation=rendered.operation,
            argv=rendered.argv,
            policy=policy,
            stdio_mode=stdio_mode,
        )


__all__ = [
    "AsyncBinaryHostManifest",
    "AsyncBinaryHostOptions",
    "AsyncBinaryHostRequest",
    "DeviceNodePath",
    "DiskUsageRequest",
    "FileMetadataRequest",
    "ObjcopyAddGnuDebuglinkRequest",
    "ObjcopyOnlyKeepDebugRequest",
    "ObjcopyToolPath",
    "ObjcopyVersionRequest",
    "OctalMode",
    "ReadelfMode",
    "ReadelfRequest",
    "ReadelfToolPath",
    "SafeAbsolutePath",
    "StripBinaryRequest",
    "StripMode",
    "StripToolPath",
    "SudoChmodDeviceRequest",
    "SudoInstallDirRequest",
    "SudoRmScratchTreeRequest",
    "SudoRmTreeOneFsRequest",
]
