"""Release probe invocation manifest (#5663, #5511, #5524).

Sole renderer of argv for release verification probes:
- isolated distribution version verification (``_release_probe_worker.py``)
- isolated wheel module import verification (``_release_probe_worker.py``)
- Windows PE Authenticode signature verification (``authenticode_status.ps1``)

Never assembles ``python -c`` or ``powershell -Command`` code strings.
"""

# pyright: strict, reportUnnecessaryComparison=error, reportUnnecessaryContains=error, reportMatchNotExhaustive=error

from __future__ import annotations

import re
from dataclasses import dataclass
from pathlib import Path
from typing import NoReturn

from ._transport import InvocationPlan, ToolId

_TOOLS_DIR = Path(__file__).resolve().parent
WORKER_SCRIPT: Path = _TOOLS_DIR / "_release_probe_worker.py"
AUTHENTICODE_SCRIPT: Path = _TOOLS_DIR / "authenticode_status.ps1"

_PACKAGE_NAME_RE = re.compile(r"^[A-Za-z0-9][A-Za-z0-9._-]*$")
_CONTROL_WS_RE = re.compile(r"[\x00-\x1f\x7f\s]")
_NUL_NL_RE = re.compile(r"[\x00\r\n]")


def _unreachable(value: NoReturn) -> NoReturn:
    raise AssertionError(f"unhandled release probe request: {value!r}")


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
class CheckDistVersionRequest:
    """Verify that ``package`` is installed at ``expected_version`` in ``python``."""

    python: ProbeBinaryPath
    package: PackageName
    expected_version: VersionSpec
    timeout: float = 60.0


@dataclass(frozen=True)
class CheckModuleImportRequest:
    """Verify that ``module`` imports cleanly inside an isolated ``python`` venv."""

    python: ProbeBinaryPath
    module: ModuleName
    timeout: float = 60.0


@dataclass(frozen=True)
class AuthenticodeStatusRequest:
    """Query Windows' Authenticode verdict for a PE binary via ``-File``."""

    binary: ProbeBinaryPath
    timeout: float = 60.0


ReleaseProbeRequest = (
    CheckDistVersionRequest | CheckModuleImportRequest | AuthenticodeStatusRequest
)


class ReleaseProbeManifest:
    """Pure, deterministic renderer for all release probe requests."""

    def __init__(
        self,
        *,
        worker_script: Path = WORKER_SCRIPT,
        authenticode_script: Path = AUTHENTICODE_SCRIPT,
    ) -> None:
        self._worker_script = worker_script
        self._authenticode_script = authenticode_script

    def render(self, request: ReleaseProbeRequest) -> InvocationPlan:
        match request:
            case CheckDistVersionRequest():
                return InvocationPlan(
                    tool=ToolId.RELEASE_PROBE,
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
                    timeout=request.timeout,
                )
            case CheckModuleImportRequest():
                return InvocationPlan(
                    tool=ToolId.RELEASE_PROBE,
                    operation="module-import",
                    argv=(
                        str(request.python.value),
                        "-I",
                        str(self._worker_script),
                        "module-import",
                        "--module",
                        request.module.value,
                    ),
                    timeout=request.timeout,
                )
            case AuthenticodeStatusRequest():
                return InvocationPlan(
                    tool=ToolId.RELEASE_PROBE,
                    operation="authenticode-status",
                    argv=(
                        "powershell",
                        "-NoProfile",
                        "-NonInteractive",
                        "-ExecutionPolicy",
                        "Bypass",
                        "-File",
                        str(self._authenticode_script),
                        "-LiteralPath",
                        str(request.binary.value.resolve()),
                    ),
                    timeout=request.timeout,
                )
            case _:
                _unreachable(request)
