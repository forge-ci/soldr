"""Pure, side-effect-free Git invocation manifest for ``AsyncGitClient`` (soldr#5548).

Only this module spells ``git`` flags and subcommands. Path canonicalization
for ``RepositoryTrust.WORKSPACE`` is declared via ``deferred_trust_root`` and
resolved inside the async execution layer, never inside ``render``.
"""

# pyright: strict, reportUnnecessaryComparison=error, reportUnnecessaryContains=error, reportMatchNotExhaustive=error

from __future__ import annotations

from dataclasses import dataclass, field
from pathlib import Path
from typing import assert_never

from ._async_transport import (
    AsyncCommandPolicy,
    AsyncInvocationPlan,
    AsyncToolId,
    CancellationToken,
    OutputLimits,
)
from .git_manifest import (
    CommitId,
    DiffHead,
    DiffRevision,
    DiffWorktree,
    OptionalLocks,
    ProbeDeadline,
    RepositoryTrust,
    Revision,
)


def _deadline_seconds(deadline: ProbeDeadline) -> float:
    match deadline:
        case ProbeDeadline.FAST:
            return 5.0
        case ProbeDeadline.ATTESTATION:
            return 10.0
        case ProbeDeadline.STANDARD:
            return 30.0
        case ProbeDeadline.REMOTE:
            return 120.0
        case ProbeDeadline.BATCH:
            return 300.0
        case _:
            assert_never(deadline)


@dataclass(frozen=True)
class AsyncGitOptions:
    """Immutable options for ``AsyncGitClient`` / ``AsyncGitManifest``."""

    trust: RepositoryTrust = RepositoryTrust.GIT_DEFAULT
    locks: OptionalLocks = OptionalLocks.DISABLED
    deadline: ProbeDeadline = ProbeDeadline.STANDARD
    program: str = "git"
    output_limits: OutputLimits = field(default_factory=OutputLimits)
    cancellation: CancellationToken | None = None


@dataclass(frozen=True)
class DiffCommit:
    """Diff target referencing an explicit commit OID."""

    commit: CommitId


AsyncDiffTarget = DiffHead | DiffWorktree | DiffCommit | DiffRevision


@dataclass(frozen=True)
class WorktreeStateRequest:
    """Query ``git status --porcelain``."""


@dataclass(frozen=True)
class HeadStateRequest:
    """Query ``git symbolic-ref --quiet HEAD``."""


@dataclass(frozen=True)
class SymbolicRefRequest:
    """Resolve an arbitrary symbolic reference."""

    revision: Revision


@dataclass(frozen=True)
class ResolveCommitRequest:
    """Resolve a revision expression to a commit OID."""

    revision: Revision


@dataclass(frozen=True)
class IsAncestorRequest:
    """Check whether ``ancestor`` is an ancestor of ``descendant``."""

    ancestor: CommitId
    descendant: CommitId


@dataclass(frozen=True)
class ChangedPathsRequest:
    """List changed paths between ``base`` and ``target`` with ``-z --no-renames``."""

    base: CommitId
    target: AsyncDiffTarget


@dataclass(frozen=True)
class CommitMetadataRequest:
    """Fetch ``%T%n%P%n%B`` metadata for a commit OID."""

    commit: CommitId


AsyncGitRequest = (
    WorktreeStateRequest
    | HeadStateRequest
    | SymbolicRefRequest
    | ResolveCommitRequest
    | IsAncestorRequest
    | ChangedPathsRequest
    | CommitMetadataRequest
)


class AsyncGitManifest:
    """Pure renderer translating typed Git requests into ``AsyncInvocationPlan``."""

    def __init__(self, root: Path, options: AsyncGitOptions | None = None) -> None:
        self._root = root
        self._options = options or AsyncGitOptions()

    @property
    def root(self) -> Path:
        return self._root

    @property
    def options(self) -> AsyncGitOptions:
        return self._options

    def render(self, request: AsyncGitRequest) -> AsyncInvocationPlan:
        """Purely render ``request`` with zero filesystem or subprocess I/O."""
        argv: list[str] = [self._options.program]
        deferred_trust_root: Path | None = None
        trust_arg_index: int | None = None

        if self._options.trust is RepositoryTrust.WORKSPACE:
            argv.append("-c")
            trust_arg_index = len(argv)
            argv.append(f"safe.directory={self._root}")
            deferred_trust_root = self._root

        if self._options.locks is OptionalLocks.DISABLED:
            argv.append("--no-optional-locks")

        rendered = _render_request_tail(request)
        argv.extend(rendered.tail)

        policy = AsyncCommandPolicy(
            deadline_secs=_deadline_seconds(self._options.deadline),
            output_limits=self._options.output_limits,
            cancellation=self._options.cancellation,
        )
        return AsyncInvocationPlan(
            tool=AsyncToolId.GIT,
            operation=rendered.operation,
            argv=tuple(argv),
            cwd=self._root,
            policy=policy,
            deferred_trust_root=deferred_trust_root,
            trust_arg_index=trust_arg_index,
        )


@dataclass(frozen=True)
class _RenderedTail:
    operation: str
    tail: tuple[str, ...]


def _render_changed_paths_tail(
    base: CommitId, target: AsyncDiffTarget
) -> tuple[str, ...]:
    prefix = ("diff", "--name-only", "-z", "--no-renames", base.value)
    match target:
        case DiffHead():
            return (*prefix, "HEAD", "--")
        case DiffWorktree():
            return (*prefix, "--")
        case DiffCommit(commit=commit):
            return (*prefix, commit.value, "--")
        case DiffRevision(rev=rev):
            return (*prefix, rev.value, "--")
        case _:
            assert_never(target)


def _render_request_tail(request: AsyncGitRequest) -> _RenderedTail:
    match request:
        case WorktreeStateRequest():
            return _RenderedTail("worktree_state", ("status", "--porcelain"))
        case HeadStateRequest():
            return _RenderedTail("head_state", ("symbolic-ref", "--quiet", "HEAD"))
        case SymbolicRefRequest(revision=rev):
            return _RenderedTail("symbolic_ref", ("symbolic-ref", "--quiet", rev.value))
        case ResolveCommitRequest(revision=rev):
            return _RenderedTail(
                "resolve_commit",
                (
                    "rev-parse",
                    "--verify",
                    "--end-of-options",
                    f"{rev.value}^{{commit}}",
                ),
            )
        case IsAncestorRequest(ancestor=anc, descendant=desc):
            return _RenderedTail(
                "is_ancestor",
                ("merge-base", "--is-ancestor", anc.value, desc.value),
            )
        case ChangedPathsRequest(base=base, target=target):
            return _RenderedTail(
                "changed_paths", _render_changed_paths_tail(base, target)
            )
        case CommitMetadataRequest(commit=commit):
            return _RenderedTail(
                "commit_metadata",
                ("show", "-s", "--format=%T%n%P%n%B", commit.value, "--"),
            )
        case _:
            assert_never(request)
