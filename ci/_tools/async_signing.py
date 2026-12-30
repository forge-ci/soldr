"""Awaitable typed client for Azure Artifact Signing (`az` + `jsign`, soldr#5727).

Executes every rendered ``AsyncInvocationPlan`` through
``ci._tools._async_transport`` with mandatory secret redaction so ``az account
get-access-token`` output NEVER leaks into error messages or logs, even on
partial, malformed, or non-zero exits.
"""

# pyright: strict, reportUnnecessaryComparison=error, reportUnnecessaryContains=error, reportMatchNotExhaustive=error

from __future__ import annotations

from collections.abc import Mapping
from dataclasses import dataclass
from enum import Enum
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
from .async_signing_manifest import (
    AsyncSigningManifest,
    AsyncSigningOptions,
    AzAccessTokenRequest,
    JsignSignRequest,
    SigningResourceUrl,
)


class AsyncSigningErrorKind(Enum):
    """Typed failure classification for async signing operations."""

    UNAVAILABLE = "unavailable"
    TIMEOUT = "timeout"
    CANCELLED = "cancelled"
    OUTPUT_LIMIT = "output-limit"
    EXIT_ERROR = "exit-error"
    MALFORMED_OUTPUT = "malformed-output"


# pyrighter: edge
def _error_kind_wire(kind: AsyncSigningErrorKind) -> str:
    return kind.value


class AsyncSigningError(Exception):
    """Structured, secret-redacted error raised by ``AsyncSigningClient``."""

    def __init__(
        self,
        kind: AsyncSigningErrorKind,
        operation: str,
        detail: str,
        *,
        returncode: int | None = None,
        partial: PartialOutputStatus | None = None,
        extra_secrets: tuple[str, ...] = (),
    ) -> None:
        self.kind = kind
        self.operation = operation
        self.returncode = returncode
        self.partial = partial
        self.detail = redact_sensitive(detail, extra_secrets=extra_secrets)
        super().__init__(
            f"signing {operation} failed ({_error_kind_wire(self.kind)}: {self.detail})"
        )


@dataclass(frozen=True)
class AzureAccessToken:
    """Opaque bearer token wrapper whose repr/str never reveals the secret."""

    _value: str

    def secret_value(self) -> str:
        """Return the raw token string for injection into an isolated child env."""
        return self._value

    def __repr__(self) -> str:
        return "AzureAccessToken([REDACTED])"

    def __str__(self) -> str:
        return "[REDACTED]"


@dataclass(frozen=True)
class JsignSignResult:
    """Typed outcome of a successful ``jsign`` invocation."""

    returncode: int
    stdout: str
    stderr: str
    partial: PartialOutputStatus


def _redact_token_fragments(text: str, raw_stdout: bytes) -> str:
    """Scrub any token-shaped or raw stdout fragments before surfacing errors."""
    stdout_text = raw_stdout.decode("utf-8", errors="replace").strip()
    secrets: list[str] = []
    if stdout_text:
        secrets.append(stdout_text)
        for piece in stdout_text.split():
            if len(piece) >= 6:
                secrets.append(piece)
    return redact_sensitive(text, extra_secrets=tuple(secrets))


def decode_az_access_token(outcome: AsyncCommandOutcome) -> AzureAccessToken:
    """Decode ``az account get-access-token`` stdout without ever leaking token bytes."""
    match outcome.reason:
        case TerminationReason.COMPLETED:
            rc = outcome.returncode if outcome.returncode is not None else 1
            if rc != 0:
                raw_err = outcome.stderr.decode("utf-8", errors="replace").strip()
                safe_err = _redact_token_fragments(
                    raw_err or f"exit {rc}", outcome.stdout
                )
                raise AsyncSigningError(
                    AsyncSigningErrorKind.EXIT_ERROR,
                    "get-access-token",
                    safe_err,
                    returncode=rc,
                    partial=outcome.partial,
                )
        case TerminationReason.TIMED_OUT:
            raise AsyncSigningError(
                AsyncSigningErrorKind.TIMEOUT,
                "get-access-token",
                "az account get-access-token timed out",
                partial=outcome.partial,
            )
        case TerminationReason.CANCELLED:
            raise AsyncSigningError(
                AsyncSigningErrorKind.CANCELLED,
                "get-access-token",
                "az account get-access-token cancelled",
                partial=outcome.partial,
            )
        case TerminationReason.OUTPUT_LIMIT_EXCEEDED:
            raise AsyncSigningError(
                AsyncSigningErrorKind.OUTPUT_LIMIT,
                "get-access-token",
                "az account get-access-token exceeded output limit",
                partial=outcome.partial,
            )
        case TerminationReason.SPAWN_FAILED:
            kind = (
                AsyncSigningErrorKind.UNAVAILABLE
                if outcome.missing_executable
                else AsyncSigningErrorKind.EXIT_ERROR
            )
            raise AsyncSigningError(
                kind,
                "get-access-token",
                _redact_token_fragments(
                    outcome.spawn_error or "failed to spawn az", outcome.stdout
                ),
                partial=outcome.partial,
            )
        case _:
            assert_never(outcome.reason)

    try:
        decoded = outcome.stdout.decode("utf-8")
    except UnicodeDecodeError as exc:
        raise AsyncSigningError(
            AsyncSigningErrorKind.MALFORMED_OUTPUT,
            "get-access-token",
            "az returned non-UTF-8 access token output (content redacted)",
            partial=outcome.partial,
        ) from exc

    token = decoded.strip()
    if not token:
        raise AsyncSigningError(
            AsyncSigningErrorKind.MALFORMED_OUTPUT,
            "get-access-token",
            "az returned an empty code-signing access token",
            partial=outcome.partial,
        )
    if any(ch.isspace() for ch in token):
        raise AsyncSigningError(
            AsyncSigningErrorKind.MALFORMED_OUTPUT,
            "get-access-token",
            "az returned a malformed multi-token response (content redacted)",
            partial=outcome.partial,
        )
    return AzureAccessToken(_value=token)


def _check_jsign_outcome(
    outcome: AsyncCommandOutcome, *, extra_secrets: tuple[str, ...]
) -> JsignSignResult:
    match outcome.reason:
        case TerminationReason.COMPLETED:
            rc = outcome.returncode if outcome.returncode is not None else 1
            stdout = redact_sensitive(
                outcome.stdout.decode("utf-8", errors="replace"),
                extra_secrets=extra_secrets,
                max_chars=16384,
            )
            stderr = redact_sensitive(
                outcome.stderr.decode("utf-8", errors="replace"),
                extra_secrets=extra_secrets,
                max_chars=16384,
            )
            if rc != 0:
                detail = stderr.strip() or stdout.strip() or f"exit {rc}"
                raise AsyncSigningError(
                    AsyncSigningErrorKind.EXIT_ERROR,
                    "sign",
                    detail,
                    returncode=rc,
                    partial=outcome.partial,
                    extra_secrets=extra_secrets,
                )
            return JsignSignResult(
                returncode=rc,
                stdout=stdout,
                stderr=stderr,
                partial=outcome.partial,
            )
        case TerminationReason.TIMED_OUT:
            raise AsyncSigningError(
                AsyncSigningErrorKind.TIMEOUT,
                "sign",
                "jsign timed out",
                partial=outcome.partial,
                extra_secrets=extra_secrets,
            )
        case TerminationReason.CANCELLED:
            raise AsyncSigningError(
                AsyncSigningErrorKind.CANCELLED,
                "sign",
                "jsign cancelled",
                partial=outcome.partial,
                extra_secrets=extra_secrets,
            )
        case TerminationReason.OUTPUT_LIMIT_EXCEEDED:
            raise AsyncSigningError(
                AsyncSigningErrorKind.OUTPUT_LIMIT,
                "sign",
                f"jsign exceeded output limit on {outcome.exceeded_stream}",
                partial=outcome.partial,
                extra_secrets=extra_secrets,
            )
        case TerminationReason.SPAWN_FAILED:
            kind = (
                AsyncSigningErrorKind.UNAVAILABLE
                if outcome.missing_executable
                else AsyncSigningErrorKind.EXIT_ERROR
            )
            raise AsyncSigningError(
                kind,
                "sign",
                outcome.spawn_error or "failed to spawn java/jsign",
                partial=outcome.partial,
                extra_secrets=extra_secrets,
            )
        case _:
            assert_never(outcome.reason)


class AsyncSigningClient:
    """Awaitable typed client for Azure Artifact Signing (`az` + `jsign`)."""

    def __init__(
        self,
        options: AsyncSigningOptions | None = None,
        *,
        transport: AsyncCommandTransport | None = None,
    ) -> None:
        self._manifest = AsyncSigningManifest(options)
        self._transport: AsyncCommandTransport = transport or default_async_transport

    @property
    def manifest(self) -> AsyncSigningManifest:
        return self._manifest

    async def get_access_token(
        self,
        *,
        resource: SigningResourceUrl | None = None,
        deadline_secs: float = 60.0,
        env: Mapping[str, str] | None = None,
    ) -> AzureAccessToken:
        """Mint an Artifact Signing bearer token via ``az account get-access-token``."""
        req = AzAccessTokenRequest(
            resource=resource or SigningResourceUrl(),
            deadline_secs=deadline_secs,
        )
        base_env: EnvMap | None = _env.child_env(env) if env is not None else None
        plan = self._manifest.render(req, base_env=base_env)
        outcome = await self._transport(plan)
        return decode_az_access_token(outcome)

    async def sign_files(
        self,
        request: JsignSignRequest,
        *,
        token: AzureAccessToken | str,
        env: Mapping[str, str] | None = None,
        stdio_mode: StdioMode = StdioMode.CAPTURE,
    ) -> JsignSignResult:
        """Sign PE files via ``java -jar <jsign.jar>``, passing the token only via env."""
        raw_token = (
            token.secret_value() if isinstance(token, AzureAccessToken) else token
        )
        if not raw_token or not raw_token.strip():
            raise ValueError("signing token must not be empty")
        child = _env.child_env(env) if env is not None else _env.snapshot()
        child[request.token_env.value] = raw_token
        secrets = (raw_token,)
        plan = self._manifest.render(
            request,
            base_env=child,
            stdio_mode=stdio_mode,
            extra_secrets=secrets,
        )
        outcome = await self._transport(plan)
        return _check_jsign_outcome(outcome, extra_secrets=secrets)
