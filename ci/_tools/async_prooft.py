"""Awaitable typed client for `prooft` CLI commands (soldr#5727).

Executes every rendered ``AsyncInvocationPlan`` through
``ci._tools._async_transport``. Zero raw ``prooft`` argv assembly lives
outside ``async_prooft_manifest.py``.
"""

# pyright: strict, reportUnnecessaryComparison=error, reportUnnecessaryContains=error, reportMatchNotExhaustive=error

from __future__ import annotations

import json
from collections.abc import Mapping, Sequence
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
from .async_prooft_manifest import (
    AsyncProoftManifest,
    AsyncProoftOptions,
    ProoftCommitSha,
    ProoftEmitRequest,
    ProoftGateName,
    ProoftLaneCommand,
    ProoftRunLaneRequest,
    ProoftVerifyIdentity,
    ProoftVerifySignedRequest,
)


class AsyncProoftErrorKind(Enum):
    """Typed failure classification for async ``prooft`` operations."""

    UNAVAILABLE = "unavailable"
    TIMEOUT = "timeout"
    CANCELLED = "cancelled"
    OUTPUT_LIMIT = "output-limit"
    EXIT_ERROR = "exit-error"
    MALFORMED_OUTPUT = "malformed-output"


# pyrighter: edge
def _error_kind_wire(kind: AsyncProoftErrorKind) -> str:
    return kind.value


class AsyncProoftError(Exception):
    """Structured, redacted error raised by ``AsyncProoftClient``."""

    def __init__(
        self,
        kind: AsyncProoftErrorKind,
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
            f"prooft {operation} failed ({_error_kind_wire(self.kind)}: {self.detail})"
        )


@dataclass(frozen=True)
class ProoftCommandResult:
    """Typed result of one ``prooft`` invocation."""

    returncode: int
    stdout: str
    stderr: str
    partial: PartialOutputStatus

    @property
    def ok(self) -> bool:
        return self.returncode == 0


@dataclass(frozen=True)
class ProoftEmitBundle:
    """Decoded JSON bundle produced by ``prooft emit <sha>``."""

    sha: str
    raw_json: str
    payload: object
    partial: PartialOutputStatus


def _decode_text(raw: bytes) -> str:
    return raw.decode("utf-8", errors="replace")


def _check_outcome(
    operation: str, outcome: AsyncCommandOutcome, *, check: bool
) -> ProoftCommandResult:
    match outcome.reason:
        case TerminationReason.COMPLETED:
            rc = outcome.returncode if outcome.returncode is not None else 1
            stdout = _decode_text(outcome.stdout)
            stderr = _decode_text(outcome.stderr)
            if check and rc != 0:
                detail = stderr.strip() or stdout.strip() or f"exit {rc}"
                raise AsyncProoftError(
                    AsyncProoftErrorKind.EXIT_ERROR,
                    operation,
                    detail,
                    returncode=rc,
                    partial=outcome.partial,
                )
            return ProoftCommandResult(
                returncode=rc, stdout=stdout, stderr=stderr, partial=outcome.partial
            )
        case TerminationReason.TIMED_OUT:
            raise AsyncProoftError(
                AsyncProoftErrorKind.TIMEOUT,
                operation,
                f"prooft {operation} timed out",
                partial=outcome.partial,
            )
        case TerminationReason.CANCELLED:
            raise AsyncProoftError(
                AsyncProoftErrorKind.CANCELLED,
                operation,
                f"prooft {operation} cancelled",
                partial=outcome.partial,
            )
        case TerminationReason.OUTPUT_LIMIT_EXCEEDED:
            raise AsyncProoftError(
                AsyncProoftErrorKind.OUTPUT_LIMIT,
                operation,
                f"prooft {operation} exceeded output limit on {outcome.exceeded_stream}",
                partial=outcome.partial,
            )
        case TerminationReason.SPAWN_FAILED:
            kind = (
                AsyncProoftErrorKind.UNAVAILABLE
                if outcome.missing_executable
                else AsyncProoftErrorKind.EXIT_ERROR
            )
            raise AsyncProoftError(
                kind,
                operation,
                outcome.spawn_error or "failed to spawn prooft",
                partial=outcome.partial,
            )
        case _:
            assert_never(outcome.reason)


def parse_prooft_emit_json(sha: str, result: ProoftCommandResult) -> ProoftEmitBundle:
    """Parse JSON stdout from ``prooft emit <sha>`` into a ``ProoftEmitBundle``."""
    try:
        payload: object = json.loads(result.stdout)
    except json.JSONDecodeError as exc:
        raise AsyncProoftError(
            AsyncProoftErrorKind.MALFORMED_OUTPUT,
            "emit",
            f"invalid JSON output from prooft emit: {exc.msg}",
            returncode=result.returncode,
            partial=result.partial,
        ) from exc
    return ProoftEmitBundle(
        sha=sha,
        raw_json=result.stdout,
        payload=payload,
        partial=result.partial,
    )


class AsyncProoftClient:
    """Awaitable typed client for ``prooft`` CLI invocations."""

    def __init__(
        self,
        options: AsyncProoftOptions | None = None,
        *,
        transport: AsyncCommandTransport | None = None,
    ) -> None:
        self._manifest = AsyncProoftManifest(options)
        self._transport: AsyncCommandTransport = transport or default_async_transport

    @property
    def manifest(self) -> AsyncProoftManifest:
        return self._manifest

    async def verify_signed(
        self,
        attestation_path: Path,
        bundle_path: Path,
        *,
        identity: ProoftVerifyIdentity,
        checks: Sequence[ProoftGateName] = (),
        cwd: Path | None = None,
        env: Mapping[str, str] | None = None,
        deadline_secs: float = 120.0,
    ) -> ProoftCommandResult:
        """Verify a Sigstore-signed Prooft attestation bundle."""
        base_env: EnvMap | None = _env.child_env(env) if env is not None else None
        plan = self._manifest.render(
            ProoftVerifySignedRequest(
                attestation_path=attestation_path,
                bundle_path=bundle_path,
                identity=identity,
                checks=tuple(checks),
                deadline_secs=deadline_secs,
            ),
            cwd=cwd,
            base_env=base_env,
        )
        outcome = await self._transport(plan)
        return _check_outcome(plan.operation, outcome, check=True)

    async def emit_raw(
        self,
        sha: ProoftCommitSha,
        *,
        cwd: Path | None = None,
        env: Mapping[str, str] | None = None,
        deadline_secs: float = 30.0,
    ) -> ProoftCommandResult:
        """Run ``prooft emit <sha>`` and return its raw ``ProoftCommandResult``."""
        base_env: EnvMap | None = _env.child_env(env) if env is not None else None
        plan = self._manifest.render(
            ProoftEmitRequest(sha=sha, deadline_secs=deadline_secs),
            cwd=cwd,
            base_env=base_env,
        )
        outcome = await self._transport(plan)
        return _check_outcome(plan.operation, outcome, check=False)

    async def emit(
        self,
        sha: ProoftCommitSha,
        *,
        cwd: Path | None = None,
        env: Mapping[str, str] | None = None,
        deadline_secs: float = 30.0,
    ) -> ProoftEmitBundle:
        """Run ``prooft emit <sha>`` and decode its JSON bundle."""
        base_env: EnvMap | None = _env.child_env(env) if env is not None else None
        plan = self._manifest.render(
            ProoftEmitRequest(sha=sha, deadline_secs=deadline_secs),
            cwd=cwd,
            base_env=base_env,
        )
        outcome = await self._transport(plan)
        result = _check_outcome(plan.operation, outcome, check=True)
        return parse_prooft_emit_json(sha.value, result)

    async def run_lane(
        self,
        command: ProoftLaneCommand,
        *,
        cwd: Path | None = None,
        env: Mapping[str, str] | None = None,
        stdio_mode: StdioMode = StdioMode.INHERIT,
        deadline_secs: float = 3600.0,
        check: bool = False,
    ) -> ProoftCommandResult:
        """Run one attestation lane via ``prooft run <lane> -- <argv...>``."""
        base_env: EnvMap | None = _env.child_env(env) if env is not None else None
        plan = self._manifest.render(
            ProoftRunLaneRequest(
                command=command,
                deadline_secs=deadline_secs,
                stdio_mode=stdio_mode,
            ),
            cwd=cwd,
            base_env=base_env,
        )
        outcome = await self._transport(plan)
        return _check_outcome(plan.operation, outcome, check=check)
