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

_SRC = Path(__file__).resolve().parents[2] / "src"
if str(_SRC) not in sys.path:
    sys.path.insert(0, str(_SRC))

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
    HOST_PROBE = "host-probe"
    SOLDR = "soldr"
    DOCKER = "docker"
    DOCKER_CLI = "docker-cli"
    LLVM_NM = "llvm-nm"
    LLVM_SYMBOLIZER = "llvm-symbolizer"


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
    stdin_bytes: bytes | None = None
    stdio_mode: StdioMode = StdioMode.CAPTURE
    stdout_path: Path | None = None
    stderr_path: Path | None = None
    extra_secrets: tuple[str, ...] = ()


AsyncCommandTransport = Callable[[AsyncInvocationPlan], Awaitable[AsyncCommandOutcome]]
AsyncStreamTransport = Callable[[AsyncInvocationPlan], Awaitable[AsyncCommandStream]]


def redact_sensitive(
    text: str,
    extra_secrets: Sequence[str] = (),
    *,
    max_chars: int = DEFAULT_ERROR_EXCERPT_CHARS,
) -> str:
    """Strip tokens, authorization headers, and explicit secrets; bound length."""
    cleaned = text
    for secret in extra_secrets:
        if secret:
            cleaned = cleaned.replace(secret, "[REDACTED]")
    for pattern in _SENSITIVE_PATTERNS:
        cleaned = pattern.sub("[REDACTED]", cleaned)
    collapsed = " ".join(cleaned.split())
    if len(collapsed) > max_chars:
        return collapsed[:max_chars].rstrip() + "... (truncated)"
    return collapsed


@dataclass(frozen=True)
class _ResolvedTrustPlan:
    argv: tuple[str, ...]
    early: AsyncCommandOutcome | None = None


async def _resolve_deferred_trust(
    plan: AsyncInvocationPlan,
    started: float,
) -> _ResolvedTrustPlan:
    """Perform blocking path canonicalization inside the async execution layer."""
    if plan.deferred_trust_root is None or plan.trust_arg_index is None:
        return _ResolvedTrustPlan(argv=plan.argv)
    if plan.policy.is_cancelled():
        return _ResolvedTrustPlan(
            argv=plan.argv,
            early=AsyncCommandOutcome(
                reason=TerminationReason.CANCELLED,
                returncode=None,
                stdout=b"",
                stderr=b"",
                partial=PartialOutputStatus(
                    stdout=PipeDrainState.PARTIAL,
                    stderr=PipeDrainState.PARTIAL,
                    cleanup=CleanupState.NOT_NEEDED,
                ),
                elapsed_secs=time.monotonic() - started,
            ),
        )
    remaining = max(0.0, plan.policy.deadline_secs - (time.monotonic() - started))
    try:
        resolved = await asyncio.wait_for(
            asyncio.to_thread(plan.deferred_trust_root.resolve),
            timeout=remaining,
        )
    except asyncio.TimeoutError:
        return _ResolvedTrustPlan(
            argv=plan.argv,
            early=AsyncCommandOutcome(
                reason=TerminationReason.TIMED_OUT,
                returncode=None,
                stdout=b"",
                stderr=b"",
                partial=PartialOutputStatus(
                    stdout=PipeDrainState.PARTIAL,
                    stderr=PipeDrainState.PARTIAL,
                    cleanup=CleanupState.NOT_NEEDED,
                ),
                elapsed_secs=time.monotonic() - started,
            ),
        )
    argv_list = list(plan.argv)
    argv_list[plan.trust_arg_index] = (
        f"safe.directory={format_git_safe_directory_path(resolved)}"
    )
    return _ResolvedTrustPlan(argv=tuple(argv_list))


async def default_async_transport(plan: AsyncInvocationPlan) -> AsyncCommandOutcome:
    """Execute ``plan`` via ``soldr._async_process.execute_async``."""
    started = time.monotonic()
    resolved = await _resolve_deferred_trust(plan, started)
    if resolved.early is not None:
        return resolved.early
    remaining = max(0.0, plan.policy.deadline_secs - (time.monotonic() - started))
    adjusted_policy = AsyncCommandPolicy(
        deadline_secs=remaining,
        cleanup_budget_secs=plan.policy.cleanup_budget_secs,
        output_limits=plan.policy.output_limits,
        cancellation=plan.policy.cancellation,
        env_overrides=plan.policy.env_overrides,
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
    resolved = await _resolve_deferred_trust(plan, started)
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
    )
    return await AsyncCommandStream.spawn(
        resolved.argv,
        cwd=plan.cwd,
        policy=adjusted_policy,
        stdin_bytes=plan.stdin_bytes,
        stdio_mode=plan.stdio_mode,
    )


__all__ = [
    "AsyncCommandOutcome",
    "AsyncCommandPolicy",
    "AsyncCommandStream",
    "AsyncCommandTransport",
    "AsyncInvocationPlan",
    "AsyncStreamTransport",
    "AsyncToolId",
    "CancellationToken",
    "CleanupState",
    "EnvOverride",
    "OutputLimits",
    "OutputStream",
    "PartialOutputStatus",
    "PipeDrainState",
    "StdioMode",
    "StreamChunk",
    "TerminationReason",
    "default_async_stream_transport",
    "default_async_transport",
    "redact_sensitive",
]
