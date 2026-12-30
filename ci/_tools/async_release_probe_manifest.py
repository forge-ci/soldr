"""Pure async release-probe invocation manifest (soldr#5723, #5663, #5548).

Sole renderer of argv for release verification probes:
- isolated distribution version verification (``_release_probe_worker.py``)
- isolated wheel module import verification (``_release_probe_worker.py``)
- Windows PE Authenticode signature verification (``authenticode_status.ps1``)

Performs zero filesystem ``.resolve()`` calls and zero subprocess I/O; binary
canonicalization for Authenticode probes is deferred via
``deferred_canonical_path`` into ``_async_transport.py``.
"""

# pyright: strict, reportUnnecessaryComparison=error, reportUnnecessaryContains=error, reportMatchNotExhaustive=error

from __future__ import annotations

import re
from dataclasses import dataclass, field
from pathlib import Path
from typing import assert_never

from soldr._env import EnvMap

from ._async_transport import (
    AsyncCommandPolicy,
    AsyncInvocationPlan,
    AsyncToolId,
    CancellationToken,
    OutputLimits,
    StdioMode,
)

_TOOLS_DIR = Path(__file__).parent
WORKER_SCRIPT: Path = _TOOLS_DIR / "_release_probe_worker.py"
AUTHENTICODE_SCRIPT: Path = _TOOLS_DIR / "authenticode_status.ps1"

_PACKAGE_NAME_RE = re.compile(r"^[A-Za-z0-9][A-Za-z0-9._-]*$")
_CONTROL_WS_RE = re.compile(r"[\x00-\x1f\x7f\s]")
_NUL_NL_RE = re.compile(r"[\x00\r\n]")


@dataclass(frozen=True)
class PackageName:
    """Validated PyPI distribution name (PEP 508 identifier grammar)."""

    value: str

    def __post_init__(self) -> None:
        if not _PACKAGE_NAME_RE.fullmatch(self.value):
            raise ValueError(f"invalid Python distribution name: {self.value!r}")


@dataclass(frozen=True)
class VersionSpec:
    """Validated expected distribution version string."""

    value: str

    def __post_init__(self) -> None:
        if (
            not self.value
            or self.value.startswith("-")
            or _CONTROL_WS_RE.search(self.value)
        ):
            raise ValueError(f"invalid distribution version: {self.value!r}")


@dataclass(frozen=True)
class ModuleName:
    """Validated dotted Python import path (e.g. ``soldr``)."""

    value: str

    def __post_init__(self) -> None:
        parts = self.value.split(".")
        if not self.value or not all(part.isidentifier() for part in parts):
            raise ValueError(f"invalid Python module name: {self.value!r}")


@dataclass(frozen=True)
class ProbeBinaryPath:
    """Validated filesystem path to a binary or Python interpreter."""

    value: Path

    def __post_init__(self) -> None:
        text = str(self.value)
        if text.strip() in {"", "."} or _NUL_NL_RE.search(text):
            raise ValueError(f"invalid probe path: {self.value!r}")


@dataclass(frozen=True)
class AsyncReleaseProbeOptions:
    """Immutable execution policy defaults for ``AsyncReleaseProbeManifest``."""

    output_limits: OutputLimits = field(default_factory=OutputLimits)
    cancellation: CancellationToken | None = None
    base_env: EnvMap | None = None


@dataclass(frozen=True)
class CheckDistVersionRequest:
    """Verify that ``package`` is installed at ``expected_version`` in ``python``."""

    python: ProbeBinaryPath
    package: PackageName
    expected_version: VersionSpec
    timeout: float = 60.0
    stdio_mode: StdioMode = StdioMode.CAPTURE

    def __post_init__(self) -> None:
        if self.timeout <= 0:
            raise ValueError(f"timeout must be positive, got {self.timeout!r}")


@dataclass(frozen=True)
class CheckModuleImportRequest:
    """Verify that ``module`` imports cleanly inside an isolated ``python`` venv."""

    python: ProbeBinaryPath
    module: ModuleName
    timeout: float = 60.0

    def __post_init__(self) -> None:
        if self.timeout <= 0:
            raise ValueError(f"timeout must be positive, got {self.timeout!r}")


@dataclass(frozen=True)
class AuthenticodeStatusRequest:
    """Query Windows' Authenticode verdict for a PE binary via ``-File``."""

    binary: ProbeBinaryPath
    timeout: float = 60.0

    def __post_init__(self) -> None:
        if self.timeout <= 0:
            raise ValueError(f"timeout must be positive, got {self.timeout!r}")


ReleaseProbeRequest = (
    CheckDistVersionRequest | CheckModuleImportRequest | AuthenticodeStatusRequest
)


class AsyncReleaseProbeManifest:
    """Pure, deterministic renderer for all async release probe requests."""

    def __init__(
        self,
        *,
        worker_script: Path = WORKER_SCRIPT,
        authenticode_script: Path = AUTHENTICODE_SCRIPT,
        options: AsyncReleaseProbeOptions | None = None,
    ) -> None:
        self._worker_script = worker_script
        self._authenticode_script = authenticode_script
        self._options = options or AsyncReleaseProbeOptions()

    @property
    def options(self) -> AsyncReleaseProbeOptions:
        return self._options

    def _policy(self, timeout: float) -> AsyncCommandPolicy:
        return AsyncCommandPolicy(
            deadline_secs=timeout,
            output_limits=self._options.output_limits,
            cancellation=self._options.cancellation,
            base_env=self._options.base_env,
        )

    def render(self, request: ReleaseProbeRequest) -> AsyncInvocationPlan:
        """Purely render ``request`` into an ``AsyncInvocationPlan`` with zero I/O."""
        match request:
            case CheckDistVersionRequest():
                return AsyncInvocationPlan(
                    tool=AsyncToolId.RELEASE_PROBE,
                    operation="dist-version",
                    argv=(
                        str(request.python.value),
                        "-I",
                        str(self._worker_script),
                        "dist-version",
                        "--package",
                        request.package.value,
                        "--expected",
                        request.expected_version.value,
                    ),
                    policy=self._policy(request.timeout),
                    stdio_mode=request.stdio_mode,
                )
            case CheckModuleImportRequest():
                return AsyncInvocationPlan(
                    tool=AsyncToolId.RELEASE_PROBE,
                    operation="module-import",
                    argv=(
                        str(request.python.value),
                        "-I",
                        str(self._worker_script),
                        "module-import",
                        "--module",
                        request.module.value,
                    ),
                    policy=self._policy(request.timeout),
                )
            case AuthenticodeStatusRequest():
                argv = (
                    "powershell",
                    "-NoProfile",
                    "-NonInteractive",
                    "-ExecutionPolicy",
                    "Bypass",
                    "-File",
                    str(self._authenticode_script),
                    "-LiteralPath",
                    str(request.binary.value),
                )
                return AsyncInvocationPlan(
                    tool=AsyncToolId.RELEASE_PROBE,
                    operation="authenticode-status",
                    argv=argv,
                    policy=self._policy(request.timeout),
                    deferred_canonical_path=request.binary.value,
                    canonical_arg_index=len(argv) - 1,
                )
            case _:
                assert_never(request)


__all__ = [
    "AUTHENTICODE_SCRIPT",
    "WORKER_SCRIPT",
    "AsyncReleaseProbeManifest",
    "AsyncReleaseProbeOptions",
    "AuthenticodeStatusRequest",
    "CheckDistVersionRequest",
    "CheckModuleImportRequest",
    "ModuleName",
    "PackageName",
    "ProbeBinaryPath",
    "ReleaseProbeRequest",
    "VersionSpec",
]
