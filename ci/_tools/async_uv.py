"""Awaitable typed clients for `uv`, `uvx`, and `maturin` (soldr#5727).

Executes every rendered ``AsyncInvocationPlan`` through
``ci._tools._async_transport``. Zero raw ``uv``/``uvx``/``maturin`` argv
assembly lives outside ``async_uv_manifest.py``.
"""

# pyright: strict, reportUnnecessaryComparison=error, reportUnnecessaryContains=error, reportMatchNotExhaustive=error

from __future__ import annotations

from collections.abc import Mapping
from dataclasses import dataclass
from enum import Enum
from pathlib import Path
from typing import assert_never

import soldr._env as _env
from soldr._env import EnvMap

from ._async_transport import (
    AsyncCommandOutcome,
    AsyncCommandTransport,
    PartialOutputStatus,
    StdioMode,
    TerminationReason,
    default_async_transport,
    redact_sensitive,
)
from .async_uv_manifest import (
    AsyncMaturinManifest,
    AsyncMaturinOptions,
    AsyncUvManifest,
    AsyncUvOptions,
    MaturinBuildRequest,
    MaturinSdistRequest,
    PythonSpec,
    RequirementSpec,
    UvPipInstallRequest,
    UvPythonInstallRequest,
    UvRunPytestRequest,
    UvVenvRequest,
    UvVersionRequest,
    UvxMaturinSdistRequest,
)


class AsyncUvErrorKind(Enum):
    """Typed failure classification for async ``uv`` / ``maturin`` operations."""

    UNAVAILABLE = "unavailable"
    TIMEOUT = "timeout"
    CANCELLED = "cancelled"
    OUTPUT_LIMIT = "output-limit"
    EXIT_ERROR = "exit-error"
    MALFORMED_OUTPUT = "malformed-output"


# pyrighter: edge
def _error_kind_wire(kind: AsyncUvErrorKind) -> str:
    return kind.value


class AsyncUvError(Exception):
    """Structured, redacted error raised by ``AsyncUvClient`` / ``AsyncMaturinClient``."""

    def __init__(
        self,
        kind: AsyncUvErrorKind,
        tool_label: str,
        operation: str,
        detail: str,
        *,
        returncode: int | None = None,
        partial: PartialOutputStatus | None = None,
    ) -> None:
        self.kind = kind
        self.tool_label = tool_label
        self.operation = operation
        self.returncode = returncode
        self.partial = partial
        self.detail = redact_sensitive(detail)
        super().__init__(
            f"{tool_label} {operation} failed ({_error_kind_wire(self.kind)}: {self.detail})"
        )


@dataclass(frozen=True)
class UvVersion:
    """Decoded ``uv --version`` banner."""

    raw: str
    release: str


@dataclass(frozen=True)
class UvCommandResult:
    """Typed result of one ``uv`` / ``uvx`` / ``maturin`` command."""

    returncode: int
    stdout: str
    stderr: str
    partial: PartialOutputStatus


def parse_uv_version(raw: str) -> UvVersion:
    """Decode ``uv --version`` output into ``UvVersion``."""
    trimmed = raw.strip()
    parts = trimmed.split()
    if len(parts) < 2 or parts[0] != "uv" or not parts[1][0].isdigit():
        raise AsyncUvError(
            AsyncUvErrorKind.MALFORMED_OUTPUT,
            "uv",
            "version",
            f"unexpected uv --version banner: {trimmed!r}",
        )
    return UvVersion(raw=trimmed, release=parts[1])


def _check_outcome(
    tool_label: str,
    operation: str,
    outcome: AsyncCommandOutcome,
    *,
    check: bool,
) -> UvCommandResult:
    match outcome.reason:
        case TerminationReason.COMPLETED:
            rc = outcome.returncode if outcome.returncode is not None else 1
            stdout = outcome.stdout.decode("utf-8", errors="replace")
            stderr = outcome.stderr.decode("utf-8", errors="replace")
            if check and rc != 0:
                detail = stderr.strip() or stdout.strip() or f"exit {rc}"
                raise AsyncUvError(
                    AsyncUvErrorKind.EXIT_ERROR,
                    tool_label,
                    operation,
                    detail,
                    returncode=rc,
                    partial=outcome.partial,
                )
            return UvCommandResult(
                returncode=rc,
                stdout=stdout,
                stderr=stderr,
                partial=outcome.partial,
            )
        case TerminationReason.TIMED_OUT:
            raise AsyncUvError(
                AsyncUvErrorKind.TIMEOUT,
                tool_label,
                operation,
                f"{tool_label} {operation} timed out",
                partial=outcome.partial,
            )
        case TerminationReason.CANCELLED:
            raise AsyncUvError(
                AsyncUvErrorKind.CANCELLED,
                tool_label,
                operation,
                f"{tool_label} {operation} cancelled",
                partial=outcome.partial,
            )
        case TerminationReason.OUTPUT_LIMIT_EXCEEDED:
            raise AsyncUvError(
                AsyncUvErrorKind.OUTPUT_LIMIT,
                tool_label,
                operation,
                f"{tool_label} {operation} exceeded output limit on {outcome.exceeded_stream}",
                partial=outcome.partial,
            )
        case TerminationReason.SPAWN_FAILED:
            kind = (
                AsyncUvErrorKind.UNAVAILABLE
                if outcome.missing_executable
                else AsyncUvErrorKind.EXIT_ERROR
            )
            raise AsyncUvError(
                kind,
                tool_label,
                operation,
                outcome.spawn_error or f"failed to spawn {tool_label}",
                partial=outcome.partial,
            )
        case _:
            assert_never(outcome.reason)


class AsyncUvClient:
    """Awaitable typed client for ``uv`` and ``uvx`` invocations."""

    def __init__(
        self,
        options: AsyncUvOptions | None = None,
        *,
        transport: AsyncCommandTransport | None = None,
    ) -> None:
        self._manifest = AsyncUvManifest(options)
        self._transport: AsyncCommandTransport = transport or default_async_transport

    @property
    def manifest(self) -> AsyncUvManifest:
        return self._manifest

    async def version(
        self,
        *,
        cwd: Path | None = None,
        env: Mapping[str, str] | None = None,
        deadline_secs: float = 30.0,
    ) -> UvVersion:
        """Query ``uv --version`` asynchronously."""
        base_env: EnvMap | None = _env.child_env(env) if env is not None else None
        plan = self._manifest.render(
            UvVersionRequest(deadline_secs=deadline_secs),
            cwd=cwd,
            base_env=base_env,
        )
        outcome = await self._transport(plan)
        result = _check_outcome("uv", plan.operation, outcome, check=True)
        return parse_uv_version(result.stdout)

    async def venv(
        self,
        request: UvVenvRequest,
        *,
        cwd: Path | None = None,
        env: Mapping[str, str] | None = None,
        stdio_mode: StdioMode = StdioMode.CAPTURE,
        check: bool = True,
    ) -> UvCommandResult:
        """Create a virtualenv via ``uv venv``."""
        base_env: EnvMap | None = _env.child_env(env) if env is not None else None
        plan = self._manifest.render(
            request, cwd=cwd, base_env=base_env, stdio_mode=stdio_mode
        )
        outcome = await self._transport(plan)
        return _check_outcome("uv", plan.operation, outcome, check=check)

    async def pip_install(
        self,
        request: UvPipInstallRequest,
        *,
        cwd: Path | None = None,
        env: Mapping[str, str] | None = None,
        stdio_mode: StdioMode = StdioMode.CAPTURE,
        check: bool = True,
    ) -> UvCommandResult:
        """Install packages via ``uv pip install``."""
        base_env: EnvMap | None = _env.child_env(env) if env is not None else None
        plan = self._manifest.render(
            request, cwd=cwd, base_env=base_env, stdio_mode=stdio_mode
        )
        outcome = await self._transport(plan)
        return _check_outcome("uv", plan.operation, outcome, check=check)

    async def python_install(
        self,
        version: PythonSpec,
        *,
        cwd: Path | None = None,
        env: Mapping[str, str] | None = None,
        stdio_mode: StdioMode = StdioMode.INHERIT,
        deadline_secs: float = 600.0,
        check: bool = True,
    ) -> UvCommandResult:
        """Install a managed Python interpreter via ``uv python install``."""
        base_env: EnvMap | None = _env.child_env(env) if env is not None else None
        plan = self._manifest.render(
            UvPythonInstallRequest(version=version, deadline_secs=deadline_secs),
            cwd=cwd,
            base_env=base_env,
            stdio_mode=stdio_mode,
        )
        outcome = await self._transport(plan)
        return _check_outcome("uv", plan.operation, outcome, check=check)

    async def run_pytest(
        self,
        request: UvRunPytestRequest,
        *,
        cwd: Path | None = None,
        env: Mapping[str, str] | None = None,
        stdio_mode: StdioMode = StdioMode.INHERIT,
        check: bool = True,
    ) -> UvCommandResult:
        """Run pytest via ``uv run ... python -m pytest``."""
        base_env: EnvMap | None = _env.child_env(env) if env is not None else None
        plan = self._manifest.render(
            request, cwd=cwd, base_env=base_env, stdio_mode=stdio_mode
        )
        outcome = await self._transport(plan)
        return _check_outcome("uv", plan.operation, outcome, check=check)

    async def uvx_maturin_sdist(
        self,
        *,
        from_spec: RequirementSpec,
        manifest_path: Path,
        out_dir: Path,
        cwd: Path | None = None,
        env: Mapping[str, str] | None = None,
        deadline_secs: float = 300.0,
        check: bool = True,
    ) -> UvCommandResult:
        """Build an sdist via ``uvx --from <spec> maturin sdist``."""
        base_env: EnvMap | None = _env.child_env(env) if env is not None else None
        plan = self._manifest.render(
            UvxMaturinSdistRequest(
                from_spec=from_spec,
                manifest_path=manifest_path,
                out_dir=out_dir,
                deadline_secs=deadline_secs,
            ),
            cwd=cwd,
            base_env=base_env,
        )
        outcome = await self._transport(plan)
        return _check_outcome("uvx", plan.operation, outcome, check=check)


class AsyncMaturinClient:
    """Awaitable typed client for direct ``maturin`` invocations."""

    def __init__(
        self,
        options: AsyncMaturinOptions | None = None,
        *,
        transport: AsyncCommandTransport | None = None,
    ) -> None:
        self._manifest = AsyncMaturinManifest(options)
        self._transport: AsyncCommandTransport = transport or default_async_transport

    @property
    def manifest(self) -> AsyncMaturinManifest:
        return self._manifest

    async def sdist(
        self,
        request: MaturinSdistRequest,
        *,
        cwd: Path | None = None,
        env: Mapping[str, str] | None = None,
        check: bool = True,
    ) -> UvCommandResult:
        """Build a source distribution via ``maturin sdist``."""
        base_env: EnvMap | None = _env.child_env(env) if env is not None else None
        plan = self._manifest.render(request, cwd=cwd, base_env=base_env)
        outcome = await self._transport(plan)
        return _check_outcome("maturin", plan.operation, outcome, check=check)

    async def build(
        self,
        request: MaturinBuildRequest,
        *,
        cwd: Path | None = None,
        env: Mapping[str, str] | None = None,
        stdio_mode: StdioMode = StdioMode.INHERIT,
        check: bool = True,
    ) -> UvCommandResult:
        """Build a release wheel via ``maturin build``."""
        base_env: EnvMap | None = _env.child_env(env) if env is not None else None
        plan = self._manifest.render(
            request, cwd=cwd, base_env=base_env, stdio_mode=stdio_mode
        )
        outcome = await self._transport(plan)
        return _check_outcome("maturin", plan.operation, outcome, check=check)
