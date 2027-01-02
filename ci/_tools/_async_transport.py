"""Async invocation plans, secret redaction, and managed async transport (soldr#5548).

Routes every typed Python async tool execution through
``soldr._async_process.execute_async`` / ``AsyncCommandStream.spawn`` so every
invocation inherits monotonic deadlines, cooperative cancellation, bounded
pipe draining, and process-group descendant cleanup.
"""

# pyright: strict, reportUnnecessaryComparison=error, reportUnnecessaryContains=error, reportMatchNotExhaustive=error

from __future__ import annotations

import asyncio
import re
import sys
import time
from collections.abc import Awaitable, Callable, Sequence
from dataclasses import dataclass, field
from enum import Enum
from pathlib import Path
from typing import Protocol

_SRC = Path(__file__).resolve().parents[2] / "src"
if str(_SRC) not in sys.path:
    sys.path.insert(0, str(_SRC))

from soldr._async_pipeline import (  # noqa: E402
    AsyncByteCountOutcome,
    AsyncPipelineOutcome,
    PipelineStage,
    count_stdout_bytes_async,
    execute_pipeline_async,
)
from soldr._async_process import (  # noqa: E402  # pylint: disable=wrong-import-position
    AsyncCommandOutcome,
    AsyncCommandPolicy,
    AsyncCommandStream,
    CancellationToken,
    CleanupState,
    EnvOverride,
    OutputLimits,
    OutputStream,
    PartialOutputStatus,
    PipeDrainState,
    StdioMode,
    StreamChunk,
    TerminationReason,
    execute_async,
)

from ._path_utils import format_git_safe_directory_path  # noqa: E402

DEFAULT_ERROR_EXCERPT_CHARS = 500

_SENSITIVE_PATTERNS: tuple[re.Pattern[str], ...] = (
    re.compile(r"\bgithub_pat_[A-Za-z0-9_]{8,}\b"),
    re.compile(r"\bgh[pousr]_[A-Za-z0-9_]{8,}\b"),
    re.compile(
        r"\bauthorization\s*[:=]\s*(?:(?:Bearer|Basic|Token)\s+)?['\"]?[^\s,'\";}]{4,}['\"]?",
        re.IGNORECASE,
    ),
    re.compile(r"\bBearer\s+[A-Za-z0-9._~+/=-]{8,}", re.IGNORECASE),
    re.compile(r"\beyJ[A-Za-z0-9_-]{8,}\.[A-Za-z0-9_-]{8,}\.[A-Za-z0-9_-]{8,}\b"),
    re.compile(
        r"\b(?:[A-Za-z0-9_]*?(?:token|secret|password|private_key|api_key|access_key|id_token))"
        r"\s*[:=]\s*['\"]?[^\s,'\";}]{1,}['\"]?",
        re.IGNORECASE,
    ),
)


class AsyncToolId(Enum):
    """Canonical registered tool identifiers for Python async tool clients."""

    GIT = "git"
    GH = "gh"
    CARGO = "cargo"
    RELEASE_PROBE = "release-probe"
    HOST_PROBE = "host-probe"
    SOLDR = "soldr"
    UV = "uv"
    MATURIN = "maturin"
    PROOFT = "prooft"
    AZ = "az"
    JSIGN = "jsign"
    DOCKER = "docker"
    DOCKER_CLI = "docker-cli"
    LLVM_NM = "llvm-nm"
    LLVM_SYMBOLIZER = "llvm-symbolizer"
    TAR = "tar"
    ZSTD = "zstd"
    READELF = "readelf"
    FILE = "file"
    OBJCOPY = "objcopy"
    STRIP = "strip"
    DU = "du"
    SUDO = "sudo"


@dataclass(frozen=True)
class AsyncInvocationPlan:
    """Pure rendered command invocation produced exclusively by a tool manifest."""

    tool: AsyncToolId
    operation: str
    argv: tuple[str, ...]
    cwd: Path | None = None
    policy: AsyncCommandPolicy = field(default_factory=AsyncCommandPolicy)
    deferred_trust_root: Path | None = None
    trust_arg_index: int | None = None
    deferred_canonical_path: Path | None = None
    canonical_arg_index: int | None = None
    stdin_bytes: bytes | None = None
    stdio_mode: StdioMode = StdioMode.CAPTURE
    stdout_path: Path | None = None
    stderr_path: Path | None = None
    extra_secrets: tuple[str, ...] = ()


@dataclass(frozen=True)
class AsyncPipelinePlan:
    """Pure rendered 2-stage pipeline produced exclusively by a tool manifest."""

    operation: str
    upstream: AsyncInvocationPlan
    downstream: AsyncInvocationPlan
    policy: AsyncCommandPolicy = field(default_factory=AsyncCommandPolicy)
    stdout_path: Path | None = None
    extra_secrets: tuple[str, ...] = ()


AsyncCommandTransport = Callable[[AsyncInvocationPlan], Awaitable[AsyncCommandOutcome]]
AsyncStreamTransport = Callable[[AsyncInvocationPlan], Awaitable[AsyncCommandStream]]
AsyncPipelineTransport = Callable[[AsyncPipelinePlan], Awaitable[AsyncPipelineOutcome]]
AsyncByteCountTransport = Callable[
    [AsyncInvocationPlan], Awaitable[AsyncByteCountOutcome]
]


def redact_sensitive(
    text: str,
    extra_secrets: Sequence[str] = (),
    *,
    max_chars: int = DEFAULT_ERROR_EXCERPT_CHARS,
) -> str:
    """Strip tokens, authorization headers, and explicit secrets; bound length.

    A long text keeps its beginning and its end: commands print the reason they
    failed last. Secrets go first, so a cut can never leave part of one.
    """
    cleaned = text
    for secret in extra_secrets:
        if secret:
            cleaned = cleaned.replace(secret, "[REDACTED]")
    for pattern in _SENSITIVE_PATTERNS:
        cleaned = pattern.sub("[REDACTED]", cleaned)
    collapsed = " ".join(cleaned.split())
    if len(collapsed) <= max_chars:
        return collapsed
    head = max_chars // 2
    tail_start = len(collapsed) - (max_chars - head)
    return (
        f"{collapsed[:head].rstrip()} ... (truncated) ... "
        f"{collapsed[tail_start:].lstrip()}"
    )


@dataclass(frozen=True)
class _ResolvedTrustPlan:
    argv: tuple[str, ...]
    early: AsyncCommandOutcome | None = None


def _early_outcome(reason: TerminationReason, started: float) -> AsyncCommandOutcome:
    return AsyncCommandOutcome(
        reason=reason,
        returncode=None,
        stdout=b"",
        stderr=b"",
        partial=PartialOutputStatus(
            stdout=PipeDrainState.PARTIAL,
            stderr=PipeDrainState.PARTIAL,
            cleanup=CleanupState.NOT_NEEDED,
        ),
        elapsed_secs=time.monotonic() - started,
    )


async def _resolve_deferred_paths(
    plan: AsyncInvocationPlan,
    started: float,
) -> _ResolvedTrustPlan:
    """Perform blocking path canonicalization inside the async execution layer."""
    needs_trust = (
        plan.deferred_trust_root is not None and plan.trust_arg_index is not None
    )
    needs_canonical = (
        plan.deferred_canonical_path is not None
        and plan.canonical_arg_index is not None
    )
    if not needs_trust and not needs_canonical:
        return _ResolvedTrustPlan(argv=plan.argv)
    if plan.policy.is_cancelled():
        return _ResolvedTrustPlan(
            argv=plan.argv,
            early=_early_outcome(TerminationReason.CANCELLED, started),
        )
    argv_list = list(plan.argv)
    if plan.deferred_trust_root is not None and plan.trust_arg_index is not None:
        remaining = max(0.0, plan.policy.deadline_secs - (time.monotonic() - started))
        try:
            resolved = await asyncio.wait_for(
                asyncio.to_thread(plan.deferred_trust_root.resolve),
                timeout=remaining,
            )
        except asyncio.TimeoutError:
            return _ResolvedTrustPlan(
                argv=plan.argv,
                early=_early_outcome(TerminationReason.TIMED_OUT, started),
            )
        argv_list[plan.trust_arg_index] = (
            f"safe.directory={format_git_safe_directory_path(resolved)}"
        )
    if (
        plan.deferred_canonical_path is not None
        and plan.canonical_arg_index is not None
    ):
        remaining = max(0.0, plan.policy.deadline_secs - (time.monotonic() - started))
        try:
            resolved_canon = await asyncio.wait_for(
                asyncio.to_thread(plan.deferred_canonical_path.resolve),
                timeout=remaining,
            )
        except asyncio.TimeoutError:
            return _ResolvedTrustPlan(
                argv=plan.argv,
                early=_early_outcome(TerminationReason.TIMED_OUT, started),
            )
        argv_list[plan.canonical_arg_index] = str(resolved_canon)
    return _ResolvedTrustPlan(argv=tuple(argv_list))


async def default_async_transport(plan: AsyncInvocationPlan) -> AsyncCommandOutcome:
    """Execute ``plan`` via ``soldr._async_process.execute_async``."""
    started = time.monotonic()
    resolved = await _resolve_deferred_paths(plan, started)
    if resolved.early is not None:
        return resolved.early
    remaining = max(0.0, plan.policy.deadline_secs - (time.monotonic() - started))
    adjusted_policy = AsyncCommandPolicy(
        deadline_secs=remaining,
        cleanup_budget_secs=plan.policy.cleanup_budget_secs,
        output_limits=plan.policy.output_limits,
        cancellation=plan.policy.cancellation,
        env_overrides=plan.policy.env_overrides,
        base_env=plan.policy.base_env,
        stdin_data=plan.policy.stdin_data,
    )
    return await execute_async(
        resolved.argv,
        cwd=plan.cwd,
        policy=adjusted_policy,
        stdin_bytes=plan.stdin_bytes,
        stdio_mode=plan.stdio_mode,
        stdout_path=plan.stdout_path,
        stderr_path=plan.stderr_path,
    )


async def default_async_stream_transport(
    plan: AsyncInvocationPlan,
) -> AsyncCommandStream:
    """Spawn ``plan`` as a demand-driven ``AsyncCommandStream``."""
    started = time.monotonic()
    resolved = await _resolve_deferred_paths(plan, started)
    if resolved.early is not None:
        return AsyncCommandStream(
            None,
            plan.policy,
            started,
            started + max(0.0, plan.policy.deadline_secs),
            terminal=resolved.early,
        )
    remaining = max(0.0, plan.policy.deadline_secs - (time.monotonic() - started))
    adjusted_policy = AsyncCommandPolicy(
        deadline_secs=remaining,
        cleanup_budget_secs=plan.policy.cleanup_budget_secs,
        output_limits=plan.policy.output_limits,
        cancellation=plan.policy.cancellation,
        env_overrides=plan.policy.env_overrides,
        base_env=plan.policy.base_env,
        stdin_data=plan.policy.stdin_data,
    )
    return await AsyncCommandStream.spawn(
        resolved.argv,
        cwd=plan.cwd,
        policy=adjusted_policy,
        stdin_bytes=plan.stdin_bytes,
        stdio_mode=plan.stdio_mode,
    )


async def default_async_pipeline_transport(
    plan: AsyncPipelinePlan,
) -> AsyncPipelineOutcome:
    """Execute a 2-stage ``AsyncPipelinePlan`` via ``execute_pipeline_async``."""
    return await execute_pipeline_async(
        plan.upstream.argv,
        plan.downstream.argv,
        upstream_cwd=plan.upstream.cwd,
        downstream_cwd=plan.downstream.cwd,
        policy=plan.policy,
        stdout_path=plan.stdout_path,
    )


async def default_async_byte_count_transport(
    plan: AsyncInvocationPlan,
) -> AsyncByteCountOutcome:
    """Execute ``plan`` streaming stdout into a bounded byte counter."""
    return await count_stdout_bytes_async(
        plan.argv,
        cwd=plan.cwd,
        policy=plan.policy,
    )


class _RunnerResultLike(Protocol):
    @property
    def returncode(self) -> int: ...

    @property
    def stdout(self) -> str | bytes | None: ...

    @property
    def stderr(self) -> str | bytes | None: ...


def _coerce_stream_bytes(value: str | bytes | None) -> bytes:
    if value is None:
        return b""
    if isinstance(value, bytes):
        return value
    return value.encode("utf-8", errors="replace")


def _outcome_from_runner_result(
    res: _RunnerResultLike, elapsed_secs: float
) -> AsyncCommandOutcome:
    return AsyncCommandOutcome(
        reason=TerminationReason.COMPLETED,
        returncode=res.returncode,
        stdout=_coerce_stream_bytes(res.stdout),
        stderr=_coerce_stream_bytes(res.stderr),
        partial=PartialOutputStatus(
            stdout=PipeDrainState.COMPLETE,
            stderr=PipeDrainState.COMPLETE,
            cleanup=CleanupState.NOT_NEEDED,
        ),
        elapsed_secs=elapsed_secs,
    )


def _outcome_from_runner_exception(
    exc: BaseException, elapsed_secs: float
) -> AsyncCommandOutcome:
    if isinstance(exc, TimeoutError) or type(exc).__name__ == "TimeoutExpired":
        return AsyncCommandOutcome(
            reason=TerminationReason.TIMED_OUT,
            returncode=None,
            stdout=b"",
            stderr=str(exc).encode("utf-8", errors="replace"),
            partial=PartialOutputStatus(
                stdout=PipeDrainState.PARTIAL,
                stderr=PipeDrainState.PARTIAL,
                cleanup=CleanupState.NOT_NEEDED,
            ),
            elapsed_secs=elapsed_secs,
        )
    if isinstance(exc, OSError):
        return AsyncCommandOutcome(
            reason=TerminationReason.SPAWN_FAILED,
            spawn_error=str(exc),
            missing_executable=isinstance(exc, FileNotFoundError),
            returncode=None,
            stdout=b"",
            stderr=str(exc).encode("utf-8", errors="replace"),
            partial=PartialOutputStatus(
                stdout=PipeDrainState.PARTIAL,
                stderr=PipeDrainState.PARTIAL,
                cleanup=CleanupState.NOT_NEEDED,
            ),
            elapsed_secs=elapsed_secs,
        )
    raise exc


def async_transport_from_timed_runner(
    runner: Callable[[Sequence[str], float], _RunnerResultLike],
    *,
    default_timeout: float = 30.0,
) -> AsyncCommandTransport:
    """Adapt an injected ``(argv, timeout) -> result`` test runner to async transport."""

    async def _transport(plan: AsyncInvocationPlan) -> AsyncCommandOutcome:
        started = time.monotonic()
        timeout = (
            plan.policy.deadline_secs
            if plan.policy.deadline_secs > 0
            else default_timeout
        )
        try:
            res = runner(plan.argv, timeout)
        except Exception as exc:
            return _outcome_from_runner_exception(exc, time.monotonic() - started)
        return _outcome_from_runner_result(res, time.monotonic() - started)

    return _transport


def async_transport_from_completed_process_runner(
    runner: Callable[[Sequence[str]], _RunnerResultLike],
) -> AsyncCommandTransport:
    """Adapt an injected ``(argv) -> result`` test runner to async transport."""

    async def _transport(plan: AsyncInvocationPlan) -> AsyncCommandOutcome:
        started = time.monotonic()
        try:
            res = runner(plan.argv)
        except Exception as exc:
            return _outcome_from_runner_exception(exc, time.monotonic() - started)
        return _outcome_from_runner_result(res, time.monotonic() - started)

    return _transport


__all__ = [
    "AsyncByteCountOutcome",
    "AsyncByteCountTransport",
    "AsyncCommandOutcome",
    "AsyncCommandPolicy",
    "AsyncCommandStream",
    "AsyncCommandTransport",
    "AsyncInvocationPlan",
    "AsyncPipelineOutcome",
    "AsyncPipelinePlan",
    "AsyncPipelineTransport",
    "AsyncStreamTransport",
    "AsyncToolId",
    "CancellationToken",
    "CleanupState",
    "EnvOverride",
    "OutputLimits",
    "OutputStream",
    "PartialOutputStatus",
    "PipeDrainState",
    "PipelineStage",
    "StdioMode",
    "StreamChunk",
    "TerminationReason",
    "async_transport_from_completed_process_runner",
    "async_transport_from_timed_runner",
    "default_async_byte_count_transport",
    "default_async_pipeline_transport",
    "default_async_stream_transport",
    "default_async_transport",
    "redact_sensitive",
]
