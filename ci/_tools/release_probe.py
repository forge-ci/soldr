"""Typed Python release-probe client (#5663, #5511, #5524).

Executes release verification probes rendered exclusively by
``ReleaseProbeManifest`` and decodes structured responses. Contains zero raw
shell/interpreter argv assembly.
"""

# pyright: strict, reportUnnecessaryComparison=error, reportUnnecessaryContains=error, reportMatchNotExhaustive=error

from __future__ import annotations

import json
from dataclasses import dataclass
from enum import Enum
from pathlib import Path
from typing import cast

from ._transport import (
    CommandTransport,
    InvocationPlan,
    ProcessOutput,
    default_transport,
    redact_sensitive,
)
from .release_probe_manifest import (
    AuthenticodeStatusRequest,
    CheckDistVersionRequest,
    CheckModuleImportRequest,
    ModuleName,
    PackageName,
    ProbeBinaryPath,
    ReleaseProbeManifest,
    VersionSpec,
)


class ReleaseProbeErrorKind(Enum):
    """Structured failure taxonomy for release probes."""

    MISSING_EXECUTABLE = "missing-executable"
    TIMED_OUT = "timed-out"
    NON_ZERO_EXIT = "non-zero-exit"
    INVALID_OUTPUT = "invalid-output"
    VERSION_MISMATCH = "version-mismatch"
    MISSING_MODULE_FILE = "missing-module-file"


class ReleaseProbeError(RuntimeError):
    """Structured failure raised by ``ReleaseProbeClient``."""

    def __init__(
        self,
        kind: ReleaseProbeErrorKind,
        operation: str,
        detail: str,
        *,
        returncode: int | None = None,
    ) -> None:
        super().__init__(f"release-probe {operation} failed ({kind.value}): {detail}")
        self.kind = kind
        self.operation = operation
        self.detail = detail
        self.returncode = returncode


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


def _load_json_payload(operation: str, raw: str) -> object:
    trimmed = raw.strip()
    if not trimmed:
        raise ReleaseProbeError(
            ReleaseProbeErrorKind.INVALID_OUTPUT,
            operation,
            "probe produced empty stdout",
        )
    try:
        loaded: object = json.loads(trimmed)
    except json.JSONDecodeError as exc:
        raise ReleaseProbeError(
            ReleaseProbeErrorKind.INVALID_OUTPUT,
            operation,
            f"invalid JSON payload: {exc}",
        ) from exc
    if not isinstance(loaded, dict):
        raise ReleaseProbeError(
            ReleaseProbeErrorKind.INVALID_OUTPUT,
            operation,
            "expected JSON object payload",
        )
    return cast(object, loaded)


def _json_str_field(payload: object, key: str) -> str | None:
    if not isinstance(payload, dict):
        return None
    val: object = payload.get(key)  # pyright: ignore[reportUnknownMemberType,reportUnknownVariableType]
    return val if isinstance(val, str) else None


def decode_dist_version_output(
    raw: str, *, expected_package: str, expected_version: str
) -> DistVersionResult:
    """Decode and validate JSON stdout from the ``dist-version`` probe."""
    payload = _load_json_payload("dist-version", raw)
    pkg = _json_str_field(payload, "package")
    ver = _json_str_field(payload, "version")
    if pkg is None or ver is None or not ver.strip():
        raise ReleaseProbeError(
            ReleaseProbeErrorKind.INVALID_OUTPUT,
            "dist-version",
            f"missing string package/version fields in {raw.strip()!r}",
        )
    if pkg != expected_package or ver != expected_version:
        raise ReleaseProbeError(
            ReleaseProbeErrorKind.VERSION_MISMATCH,
            "dist-version",
            f"expected {expected_package}=={expected_version}, got {pkg}=={ver}",
        )
    return DistVersionResult(package=pkg, version=ver)


def decode_module_import_output(
    raw: str, *, expected_module: str
) -> ModuleImportResult:
    """Decode and validate JSON stdout from the ``module-import`` probe."""
    payload = _load_json_payload("module-import", raw)
    mod = _json_str_field(payload, "module")
    file_path = _json_str_field(payload, "file")
    if mod is None or mod != expected_module:
        raise ReleaseProbeError(
            ReleaseProbeErrorKind.INVALID_OUTPUT,
            "module-import",
            f"expected module {expected_module!r}, got {mod!r}",
        )
    if file_path is None or not file_path.strip():
        raise ReleaseProbeError(
            ReleaseProbeErrorKind.MISSING_MODULE_FILE,
            "module-import",
            f"installed module {expected_module!r} did not expose __file__",
        )
    return ModuleImportResult(module=mod, file_path=file_path.strip())


def decode_authenticode_output(raw: str) -> AuthenticodeResult:
    """Decode ``Get-AuthenticodeSignature`` status text into a typed verdict."""
    status = raw.strip()
    if not status:
        raise ReleaseProbeError(
            ReleaseProbeErrorKind.INVALID_OUTPUT,
            "authenticode-status",
            "Authenticode probe produced empty stdout",
        )
    verdict = _parse_authenticode_verdict(status)
    return AuthenticodeResult(verdict=verdict, raw_label=status)


class ReleaseProbeClient:
    """Typed client for release-artifact verification probes."""

    def __init__(
        self,
        *,
        manifest: ReleaseProbeManifest | None = None,
        transport: CommandTransport | None = None,
    ) -> None:
        self._manifest = manifest or ReleaseProbeManifest()
        self._transport = transport or default_transport

    def _execute(self, plan: InvocationPlan) -> ProcessOutput:
        out = self._transport(plan)
        if out.missing_executable:
            raise ReleaseProbeError(
                ReleaseProbeErrorKind.MISSING_EXECUTABLE,
                plan.operation,
                redact_sensitive(out.stderr or f"{plan.argv[0]} not found"),
                returncode=out.returncode,
            )
        if out.timed_out:
            raise ReleaseProbeError(
                ReleaseProbeErrorKind.TIMED_OUT,
                plan.operation,
                redact_sensitive(out.stderr or "timed out"),
                returncode=out.returncode,
            )
        if out.returncode != 0:
            detail = redact_sensitive(out.stderr or out.stdout or "non-zero exit")
            raise ReleaseProbeError(
                ReleaseProbeErrorKind.NON_ZERO_EXIT,
                plan.operation,
                detail,
                returncode=out.returncode,
            )
        return out

    def check_dist_version(
        self,
        python: Path,
        package: str,
        expected_version: str,
        *,
        inherited_output: bool = False,
    ) -> DistVersionResult:
        """Verify ``package==expected_version`` inside the target ``python``."""
        req = CheckDistVersionRequest(
            python=ProbeBinaryPath(python),
            package=PackageName(package),
            expected_version=VersionSpec(expected_version),
        )
        out = self._execute(self._manifest.render(req))
        if inherited_output and not out.stdout.strip():
            return DistVersionResult(
                package=req.package.value,
                version=req.expected_version.value,
            )
        return decode_dist_version_output(
            out.stdout,
            expected_package=req.package.value,
            expected_version=req.expected_version.value,
        )

    def check_module_import(
        self,
        python: Path,
        module: str,
    ) -> ModuleImportResult:
        """Verify ``module`` imports cleanly inside the target ``python``."""
        req = CheckModuleImportRequest(
            python=ProbeBinaryPath(python),
            module=ModuleName(module),
        )
        out = self._execute(self._manifest.render(req))
        return decode_module_import_output(
            out.stdout,
            expected_module=req.module.value,
        )

    def authenticode_status(self, binary: Path) -> AuthenticodeResult:
        """Query Windows Authenticode signature status for ``binary``."""
        req = AuthenticodeStatusRequest(binary=ProbeBinaryPath(binary.resolve()))
        out = self._execute(self._manifest.render(req))
        return decode_authenticode_output(out.stdout)
