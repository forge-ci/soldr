"""Awaitable typed Python release-probe client (soldr#5723, #5663, #5548).

Executes release verification probes rendered exclusively by
``AsyncReleaseProbeManifest`` through ``AsyncCommandTransport``
(``soldr._async_process.execute_async``) and decodes structured responses.
"""

# pyright: strict, reportUnnecessaryComparison=error, reportUnnecessaryContains=error, reportMatchNotExhaustive=error

from __future__ import annotations

import json
from dataclasses import dataclass
from enum import Enum
from pathlib import Path
from typing import assert_never, cast

from ._async_transport import (
    AsyncCommandOutcome,
    AsyncCommandTransport,
    AsyncInvocationPlan,
    PartialOutputStatus,
    StdioMode,
    TerminationReason,
    default_async_transport,
    redact_sensitive,
)
from .async_release_probe_manifest import (
    AsyncReleaseProbeManifest,
    AsyncReleaseProbeOptions,
    AuthenticodeStatusRequest,
    CheckDistVersionRequest,
    CheckModuleImportRequest,
    ModuleName,
    PackageName,
    ProbeBinaryPath,
    VersionSpec,
)


class AsyncReleaseProbeErrorKind(Enum):
    """Structured failure taxonomy for async release probes."""

    MISSING_EXECUTABLE = "missing-executable"
    TIMED_OUT = "timed-out"
    CANCELLED = "cancelled"
    OUTPUT_LIMIT = "output-limit"
    NON_ZERO_EXIT = "non-zero-exit"
    INVALID_OUTPUT = "invalid-output"
    VERSION_MISMATCH = "version-mismatch"
    MISSING_MODULE_FILE = "missing-module-file"


# pyrighter: edge
def _probe_error_kind_wire(kind: AsyncReleaseProbeErrorKind) -> str:
    return kind.value


class AsyncReleaseProbeError(RuntimeError):
    """Structured, redacted failure raised by ``AsyncReleaseProbeClient``."""

    def __init__(
        self,
        kind: AsyncReleaseProbeErrorKind,
        operation: str,
        detail: str,
        *,
        returncode: int | None = None,
        partial: PartialOutputStatus | None = None,
    ) -> None:
        self.kind = kind
        self.operation = operation
        self.detail = redact_sensitive(detail)
        self.returncode = returncode
        self.partial = partial
        super().__init__(
            f"release-probe {operation} failed "
            f"({_probe_error_kind_wire(self.kind)}): {self.detail}"
        )


class AuthenticodeVerdict(Enum):
    """Typed Windows Authenticode signature verification status."""

    VALID = "Valid"
    NOT_SIGNED = "NotSigned"
    HASH_MISMATCH = "HashMismatch"
    NOT_TRUSTED = "NotTrusted"
    UNKNOWN_ERROR = "UnknownError"
    OTHER = "Other"


# stringly: edge
def _parse_authenticode_verdict(status: str) -> AuthenticodeVerdict:
    try:
        parsed = AuthenticodeVerdict(status)
    except ValueError:
        return AuthenticodeVerdict.OTHER
    if parsed is AuthenticodeVerdict.OTHER:
        return AuthenticodeVerdict.OTHER
    return parsed


@dataclass(frozen=True)
class DistVersionResult:
    """Decoded installed distribution version from ``dist-version`` probe."""

    package: str
    version: str


@dataclass(frozen=True)
class ModuleImportResult:
    """Decoded module import location from ``module-import`` probe."""

    module: str
    file_path: str


@dataclass(frozen=True)
class AuthenticodeResult:
    """Decoded Windows Authenticode verification verdict."""

    verdict: AuthenticodeVerdict
    raw_label: str

    @property
    def is_valid(self) -> bool:
        return self.verdict is AuthenticodeVerdict.VALID


@dataclass(frozen=True)
class _DecodedJsonPair:
    first: str | None
    second: str | None


# pyrighter: edge
def _parse_json_str_pair(
    operation: str, raw: str, first_key: str, second_key: str
) -> _DecodedJsonPair:
    trimmed = raw.strip()
    if not trimmed:
        raise AsyncReleaseProbeError(
            AsyncReleaseProbeErrorKind.INVALID_OUTPUT,
            operation,
            "probe produced empty stdout",
        )
    try:
        loaded: object = json.loads(trimmed)
    except json.JSONDecodeError as exc:
        raise AsyncReleaseProbeError(
            AsyncReleaseProbeErrorKind.INVALID_OUTPUT,
            operation,
            f"invalid JSON payload: {exc}",
        ) from exc
    if not isinstance(loaded, dict):
        raise AsyncReleaseProbeError(
            AsyncReleaseProbeErrorKind.INVALID_OUTPUT,
            operation,
            "expected JSON object payload",
        )
    mapping = cast(dict[str, object], loaded)
    first_val = mapping.get(first_key)
    second_val = mapping.get(second_key)
    return _DecodedJsonPair(
        first=first_val if isinstance(first_val, str) else None,
        second=second_val if isinstance(second_val, str) else None,
    )


def decode_dist_version_output(
    raw: str, *, expected_package: str, expected_version: str
) -> DistVersionResult:
    """Decode and validate JSON stdout from the ``dist-version`` probe."""
    pair = _parse_json_str_pair("dist-version", raw, "package", "version")
    pkg, ver = pair.first, pair.second
    if pkg is None or ver is None or not ver.strip():
        raise AsyncReleaseProbeError(
            AsyncReleaseProbeErrorKind.INVALID_OUTPUT,
            "dist-version",
            f"missing string package/version fields in {raw.strip()!r}",
        )
    if pkg != expected_package or ver != expected_version:
        raise AsyncReleaseProbeError(
            AsyncReleaseProbeErrorKind.VERSION_MISMATCH,
            "dist-version",
            f"expected {expected_package}=={expected_version}, got {pkg}=={ver}",
        )
    return DistVersionResult(package=pkg, version=ver)


def decode_module_import_output(
    raw: str, *, expected_module: str
) -> ModuleImportResult:
    """Decode and validate JSON stdout from the ``module-import`` probe."""
    pair = _parse_json_str_pair("module-import", raw, "module", "file")
    mod, file_path = pair.first, pair.second
    if mod is None or mod != expected_module:
        raise AsyncReleaseProbeError(
            AsyncReleaseProbeErrorKind.INVALID_OUTPUT,
            "module-import",
            f"expected module {expected_module!r}, got {mod!r}",
        )
    if file_path is None or not file_path.strip():
        raise AsyncReleaseProbeError(
            AsyncReleaseProbeErrorKind.MISSING_MODULE_FILE,
            "module-import",
            f"installed module {expected_module!r} did not expose __file__",
        )
    return ModuleImportResult(module=mod, file_path=file_path.strip())


def decode_authenticode_output(raw: str) -> AuthenticodeResult:
    """Decode ``Get-AuthenticodeSignature`` status text into a typed verdict."""
    status = raw.strip()
    if not status:
        raise AsyncReleaseProbeError(
            AsyncReleaseProbeErrorKind.INVALID_OUTPUT,
            "authenticode-status",
            "Authenticode probe produced empty stdout",
        )
    verdict = _parse_authenticode_verdict(status)
    return AuthenticodeResult(verdict=verdict, raw_label=status)


def _decode_utf8(operation: str, raw: bytes) -> str:
    try:
        return raw.decode("utf-8")
    except UnicodeDecodeError as exc:
        raise AsyncReleaseProbeError(
            AsyncReleaseProbeErrorKind.INVALID_OUTPUT,
            operation,
            f"non-UTF-8 stdout: {exc}",
        ) from exc


def _check_transport_outcome(
    plan: AsyncInvocationPlan, outcome: AsyncCommandOutcome
) -> str:
    match outcome.reason:
        case TerminationReason.COMPLETED:
            returncode = outcome.returncode if outcome.returncode is not None else 1
            if returncode != 0:
                stderr = outcome.stderr.decode("utf-8", errors="replace").strip()
                stdout = outcome.stdout.decode("utf-8", errors="replace").strip()
                detail = stderr or stdout or f"non-zero exit ({returncode})"
                raise AsyncReleaseProbeError(
                    AsyncReleaseProbeErrorKind.NON_ZERO_EXIT,
                    plan.operation,
                    detail,
                    returncode=returncode,
                    partial=outcome.partial,
                )
            return _decode_utf8(plan.operation, outcome.stdout)
        case TerminationReason.TIMED_OUT:
            raise AsyncReleaseProbeError(
                AsyncReleaseProbeErrorKind.TIMED_OUT,
                plan.operation,
                "release probe timed out",
                partial=outcome.partial,
            )
        case TerminationReason.CANCELLED:
            raise AsyncReleaseProbeError(
                AsyncReleaseProbeErrorKind.CANCELLED,
                plan.operation,
                "release probe cancelled",
                partial=outcome.partial,
            )
        case TerminationReason.OUTPUT_LIMIT_EXCEEDED:
            raise AsyncReleaseProbeError(
                AsyncReleaseProbeErrorKind.OUTPUT_LIMIT,
                plan.operation,
                f"release probe output limit exceeded on {outcome.exceeded_stream}",
                partial=outcome.partial,
            )
        case TerminationReason.SPAWN_FAILED:
            kind = (
                AsyncReleaseProbeErrorKind.MISSING_EXECUTABLE
                if outcome.missing_executable
                else AsyncReleaseProbeErrorKind.NON_ZERO_EXIT
            )
            fallback = f"{plan.argv[0]} not found" if plan.argv else "spawn failed"
            raise AsyncReleaseProbeError(
                kind,
                plan.operation,
                outcome.spawn_error or fallback,
                partial=outcome.partial,
            )
        case _:
            assert_never(outcome.reason)


class AsyncReleaseProbeClient:
    """Awaitable typed client for release-artifact verification probes."""

    def __init__(
        self,
        *,
        manifest: AsyncReleaseProbeManifest | None = None,
        options: AsyncReleaseProbeOptions | None = None,
        transport: AsyncCommandTransport | None = None,
    ) -> None:
        self._manifest = manifest or AsyncReleaseProbeManifest(options=options)
        self._transport: AsyncCommandTransport = transport or default_async_transport

    @property
    def manifest(self) -> AsyncReleaseProbeManifest:
        return self._manifest

    async def _execute(self, plan: AsyncInvocationPlan) -> str:
        outcome = await self._transport(plan)
        return _check_transport_outcome(plan, outcome)

    async def check_dist_version(
        self,
        python: Path,
        package: str,
        expected_version: str,
        *,
        inherited_output: bool = False,
        timeout: float = 60.0,
    ) -> DistVersionResult:
        """Verify ``package==expected_version`` inside the target ``python``."""
        req = CheckDistVersionRequest(
            python=ProbeBinaryPath(python),
            package=PackageName(package),
            expected_version=VersionSpec(expected_version),
            timeout=timeout,
            stdio_mode=StdioMode.INHERIT if inherited_output else StdioMode.CAPTURE,
        )
        stdout = await self._execute(self._manifest.render(req))
        if inherited_output and not stdout.strip():
            return DistVersionResult(
                package=req.package.value,
                version=req.expected_version.value,
            )
        return decode_dist_version_output(
            stdout,
            expected_package=req.package.value,
            expected_version=req.expected_version.value,
        )

    async def check_module_import(
        self,
        python: Path,
        module: str,
        *,
        timeout: float = 60.0,
    ) -> ModuleImportResult:
        """Verify ``module`` imports cleanly inside the target ``python``."""
        req = CheckModuleImportRequest(
            python=ProbeBinaryPath(python),
            module=ModuleName(module),
            timeout=timeout,
        )
        stdout = await self._execute(self._manifest.render(req))
        return decode_module_import_output(
            stdout,
            expected_module=req.module.value,
        )

    async def authenticode_status(
        self,
        binary: Path,
        *,
        timeout: float = 60.0,
    ) -> AuthenticodeResult:
        """Query Windows Authenticode signature status for ``binary``."""
        req = AuthenticodeStatusRequest(
            binary=ProbeBinaryPath(binary),
            timeout=timeout,
        )
        stdout = await self._execute(self._manifest.render(req))
        return decode_authenticode_output(stdout)


__all__ = [
    "AsyncReleaseProbeClient",
    "AsyncReleaseProbeError",
    "AsyncReleaseProbeErrorKind",
    "AuthenticodeResult",
    "AuthenticodeVerdict",
    "DistVersionResult",
    "ModuleImportResult",
    "decode_authenticode_output",
    "decode_dist_version_output",
    "decode_module_import_output",
]
