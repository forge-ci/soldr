"""Awaitable typed Python Git client (Pilot #1, soldr#5548).

Exposes only ``async def`` command methods (``state = await git.worktree_state()``).
Zero argv construction lives here; all invocations render through
``AsyncGitManifest`` and execute on ``AsyncCommandTransport``.
"""

# pyright: strict, reportUnnecessaryComparison=error, reportUnnecessaryContains=error, reportMatchNotExhaustive=error

from __future__ import annotations

from dataclasses import dataclass
from enum import Enum
from pathlib import Path
from typing import assert_never

from ._async_transport import (
    AsyncCommandOutcome,
    AsyncCommandTransport,
    PartialOutputStatus,
    TerminationReason,
    default_async_transport,
    redact_sensitive,
)
from .async_git_manifest import (
    AsyncDiffTarget,
    AsyncGitManifest,
    AsyncGitOptions,
    AsyncGitRequest,
    ChangedPathsRequest,
    CommitId,
    CommitMetadataRequest,
    HeadStateRequest,
    IsAncestorRequest,
    ProbeDeadline,
    RepositoryTrust,
    ResolveCommitRequest,
    Revision,
    SymbolicRefRequest,
    WorktreeStateRequest,
)
from .git import CommitMetadata, HeadState, WorktreeState


class AsyncGitErrorKind(Enum):
    """Typed failure classification for async Git operations."""

    INVALID_INPUT = "invalid-input"
    UNAVAILABLE = "unavailable"
    TIMEOUT = "timeout"
    CANCELLED = "cancelled"
    OUTPUT_LIMIT = "output-limit"
    EXIT_ERROR = "exit-error"
    MALFORMED_OUTPUT = "malformed-output"


class AsyncGitError(Exception):
    """Structured, redacted error raised by ``AsyncGitClient``."""

    def __init__(
        self,
        kind: AsyncGitErrorKind,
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
        super().__init__(f"git {operation} failed ({self.kind.value}: {self.detail})")


def _decode_utf8(operation: str, raw: bytes) -> str:
    try:
        return raw.decode("utf-8")
    except UnicodeDecodeError as exc:
        raise AsyncGitError(
            AsyncGitErrorKind.MALFORMED_OUTPUT,
            operation,
            f"non-UTF-8 stdout: {exc}",
        ) from exc


def _decode_commit_id(operation: str, raw: str) -> CommitId:
    try:
        return CommitId(raw.strip())
    except ValueError as exc:
        raise AsyncGitError(
            AsyncGitErrorKind.MALFORMED_OUTPUT,
            operation,
            f"expected commit OID, got {raw.strip()!r}",
        ) from exc


def _decode_nul_paths(operation: str, raw: str) -> tuple[str, ...]:
    if raw and not raw.endswith("\0"):
        raise AsyncGitError(
            AsyncGitErrorKind.MALFORMED_OUTPUT,
            operation,
            "expected NUL-terminated path list",
        )
    return tuple(item for item in raw.split("\0") if item)


def _check_transport_outcome(operation: str, outcome: AsyncCommandOutcome) -> int:
    match outcome.reason:
        case TerminationReason.COMPLETED:
            return outcome.returncode if outcome.returncode is not None else 1
        case TerminationReason.TIMED_OUT:
            raise AsyncGitError(
                AsyncGitErrorKind.TIMEOUT,
                operation,
                "git command timed out",
                partial=outcome.partial,
            )
        case TerminationReason.CANCELLED:
            raise AsyncGitError(
                AsyncGitErrorKind.CANCELLED,
                operation,
                "git command cancelled",
                partial=outcome.partial,
            )
        case TerminationReason.OUTPUT_LIMIT_EXCEEDED:
            raise AsyncGitError(
                AsyncGitErrorKind.OUTPUT_LIMIT,
                operation,
                f"git output limit exceeded on {outcome.exceeded_stream}",
                partial=outcome.partial,
            )
        case TerminationReason.SPAWN_FAILED:
            kind = (
                AsyncGitErrorKind.UNAVAILABLE
                if outcome.missing_executable
                else AsyncGitErrorKind.EXIT_ERROR
            )
            raise AsyncGitError(
                kind,
                operation,
                outcome.spawn_error or "failed to spawn git",
                partial=outcome.partial,
            )
        case _:
            assert_never(outcome.reason)


@dataclass(frozen=True)
class _CompletedRun:
    returncode: int
    outcome: AsyncCommandOutcome


class AsyncGitClient:
    """Awaitable typed Git client backed by ``AsyncGitManifest``."""

    def __init__(
        self,
        root: Path,
        options: AsyncGitOptions | None = None,
        *,
        transport: AsyncCommandTransport | None = None,
    ) -> None:
        self._manifest = AsyncGitManifest(root, options)
        self._transport: AsyncCommandTransport = transport or default_async_transport

    @classmethod
    def for_attestation(
        cls,
        root: Path,
        *,
        transport: AsyncCommandTransport | None = None,
    ) -> AsyncGitClient:
        return cls(
            root,
            AsyncGitOptions(
                trust=RepositoryTrust.WORKSPACE,
                deadline=ProbeDeadline.ATTESTATION,
            ),
            transport=transport,
        )

    @property
    def manifest(self) -> AsyncGitManifest:
        return self._manifest

    async def _run(self, request: AsyncGitRequest) -> _CompletedRun:
        plan = self._manifest.render(request)
        outcome = await self._transport(plan)
        returncode = _check_transport_outcome(plan.operation, outcome)
        return _CompletedRun(returncode=returncode, outcome=outcome)

    async def _run_text(self, request: AsyncGitRequest) -> str:
        plan = self._manifest.render(request)
        outcome = await self._transport(plan)
        returncode = _check_transport_outcome(plan.operation, outcome)
        if returncode != 0:
            err_text = outcome.stderr.decode("utf-8", errors="replace").strip()
            raise AsyncGitError(
                AsyncGitErrorKind.EXIT_ERROR,
                plan.operation,
                err_text or f"exit {returncode}",
                returncode=returncode,
                partial=outcome.partial,
            )
        return _decode_utf8(plan.operation, outcome.stdout)

    async def worktree_state(self) -> WorktreeState:
        """Return ``WorktreeState.CLEAN`` or ``WorktreeState.DIRTY``."""
        text = await self._run_text(WorktreeStateRequest())
        return WorktreeState.CLEAN if not text else WorktreeState.DIRTY

    async def head_state(self) -> HeadState:
        """Return ``HeadState.ATTACHED`` or ``HeadState.DETACHED``."""
        run = await self._run(HeadStateRequest())
        if run.returncode == 0:
            return HeadState.ATTACHED
        if run.returncode == 1:
            return HeadState.DETACHED
        err_text = run.outcome.stderr.decode("utf-8", errors="replace").strip()
        raise AsyncGitError(
            AsyncGitErrorKind.EXIT_ERROR,
            "head_state",
            err_text or f"exit {run.returncode}",
            returncode=run.returncode,
            partial=run.outcome.partial,
        )

    async def symbolic_ref(self, rev: Revision) -> str | None:
        """Resolve a symbolic ref or return ``None`` when non-symbolic / absent."""
        run = await self._run(SymbolicRefRequest(rev))
        if run.returncode == 0:
            trimmed = _decode_utf8("symbolic_ref", run.outcome.stdout).strip()
            if not trimmed:
                raise AsyncGitError(
                    AsyncGitErrorKind.MALFORMED_OUTPUT,
                    "symbolic_ref",
                    "empty symbolic-ref output",
                )
            return trimmed
        if run.returncode == 1:
            return None
        err_text = run.outcome.stderr.decode("utf-8", errors="replace").strip()
        raise AsyncGitError(
            AsyncGitErrorKind.EXIT_ERROR,
            "symbolic_ref",
            err_text or f"exit {run.returncode}",
            returncode=run.returncode,
            partial=run.outcome.partial,
        )

    async def resolve_commit(self, rev: Revision) -> CommitId:
        """Resolve ``rev`` to a validated ``CommitId``."""
        return _decode_commit_id(
            "resolve_commit", await self._run_text(ResolveCommitRequest(rev))
        )

    async def is_ancestor(self, ancestor: CommitId, descendant: CommitId) -> bool:
        """Return whether ``ancestor`` is an ancestor of ``descendant``."""
        run = await self._run(IsAncestorRequest(ancestor, descendant))
        if run.returncode == 0:
            return True
        if run.returncode == 1:
            return False
        err_text = run.outcome.stderr.decode("utf-8", errors="replace").strip()
        raise AsyncGitError(
            AsyncGitErrorKind.EXIT_ERROR,
            "is_ancestor",
            err_text or f"exit {run.returncode}",
            returncode=run.returncode,
            partial=run.outcome.partial,
        )

    async def changed_paths(
        self, base: CommitId, target: AsyncDiffTarget
    ) -> tuple[str, ...]:
        """Return changed relative paths between ``base`` and ``target``."""
        raw = await self._run_text(ChangedPathsRequest(base, target))
        return _decode_nul_paths("changed_paths", raw)

    async def commit_metadata(self, commit: CommitId) -> CommitMetadata:
        """Fetch and decode commit tree OID, parent OIDs, and raw message."""
        raw = await self._run_text(CommitMetadataRequest(commit))
        parts = raw.split("\n", 2)
        if len(parts) < 3:
            raise AsyncGitError(
                AsyncGitErrorKind.MALFORMED_OUTPUT,
                "commit_metadata",
                "missing tree/parents/body sections",
            )
        tree = _decode_commit_id("commit_metadata", parts[0])
        parents = tuple(
            _decode_commit_id("commit_metadata", token)
            for token in parts[1].split()
            if token
        )
        return CommitMetadata(tree=tree, parents=parents, message=parts[2])
