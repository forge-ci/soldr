"""Pure, side-effect-free Git invocation manifest for ``AsyncGitClient`` (soldr#5548).

Only this module spells ``git`` flags and subcommands. Path canonicalization
for ``RepositoryTrust.WORKSPACE`` is declared via ``deferred_trust_root`` and
resolved inside the async execution layer, never inside ``render``.
"""

# pyright: strict, reportUnnecessaryComparison=error, reportUnnecessaryContains=error, reportMatchNotExhaustive=error

from __future__ import annotations

import re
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
    ArchiveTarRequest,
    CatFileCommitExistsRequest,
    CommitId,
    DiffFilter,
    DiffHead,
    DiffRevision,
    DiffWorktree,
    FetchRefRequest,
    LogTimestampsAuthorsRequest,
    LsRemoteRefRequest,
    MergeBaseRequest,
    OptionalLocks,
    ProbeDeadline,
    RepositoryTrust,
    RestorePathsRequest,
    Revision,
    RevParseAbsoluteGitDirRequest,
    RevParseGitCommonDirRequest,
    RevParseGitDirRequest,
    RevParseRequest,
    ShowBlobRequest,
)

_NUL_NL_RE = re.compile(r"[\x00\r\n]")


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

    base: CommitId | Revision
    target: AsyncDiffTarget
    triple_dot: bool = False
    diff_filter: DiffFilter = DiffFilter.ALL


@dataclass(frozen=True)
class CommitMetadataRequest:
    """Fetch ``%T%n%P%n%B`` metadata for a commit OID."""

    commit: CommitId


@dataclass(frozen=True)
class CloneUrl:
    """Validated Git clone source URL or local repository path."""

    value: str

    def __post_init__(self) -> None:
        raw = self.value
        if not raw or raw.startswith("-") or _NUL_NL_RE.search(raw):
            raise ValueError(f"invalid Git clone source: {self.value!r}")


def _validate_fs_path(path: Path, label: str) -> None:
    raw = str(path)
    if not raw or raw.startswith("-") or _NUL_NL_RE.search(raw):
        raise ValueError(f"invalid {label}: {path!r}")


@dataclass(frozen=True)
class CloneRequest:
    """Clone ``source`` into ``dest`` via ``git clone``."""

    source: CloneUrl
    dest: Path
    depth: int | None = None
    quiet: bool = False

    def __post_init__(self) -> None:
        _validate_fs_path(self.dest, "clone destination")
        if self.depth is not None and (isinstance(self.depth, bool) or self.depth <= 0):
            raise ValueError(f"clone depth must be positive, got {self.depth!r}")


@dataclass(frozen=True)
class WorktreeAddRequest:
    """Create a linked worktree via ``git worktree add``."""

    path: Path
    ref: Revision | None = None
    detach: bool = False

    def __post_init__(self) -> None:
        _validate_fs_path(self.path, "worktree path")


@dataclass(frozen=True)
class WorktreeRemoveRequest:
    """Remove a linked worktree via ``git worktree remove``."""

    path: Path
    force: bool = False

    def __post_init__(self) -> None:
        _validate_fs_path(self.path, "worktree path")


AsyncGitRequest = (
    WorktreeStateRequest
    | HeadStateRequest
    | SymbolicRefRequest
    | ResolveCommitRequest
    | IsAncestorRequest
    | ChangedPathsRequest
    | CommitMetadataRequest
    | RevParseRequest
    | RevParseGitDirRequest
    | RevParseGitCommonDirRequest
    | RevParseAbsoluteGitDirRequest
    | MergeBaseRequest
    | ShowBlobRequest
    | CatFileCommitExistsRequest
    | ArchiveTarRequest
    | LogTimestampsAuthorsRequest
    | FetchRefRequest
    | LsRemoteRefRequest
    | RestorePathsRequest
    | CloneRequest
    | WorktreeAddRequest
    | WorktreeRemoveRequest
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


# stringly: edge
def _diff_filter_tail(diff_filter: DiffFilter) -> tuple[str, ...]:
    match diff_filter:
        case DiffFilter.ALL:
            return ()
        case DiffFilter.ADDED_MODIFIED:
            return ("--diff-filter=AM",)
        case DiffFilter.ADDED_MODIFIED_RENAMED:
            return ("--diff-filter=AMR",)
        case DiffFilter.ALL_CHANGES:
            return ("--diff-filter=ACDMRTUXB",)
        case _:
            assert_never(diff_filter)


def _render_changed_paths_tail(req: ChangedPathsRequest) -> tuple[str, ...]:
    prefix = (
        "diff",
        "--name-only",
        "-z",
        "--no-renames",
        *_diff_filter_tail(req.diff_filter),
    )
    match req.target:
        case DiffHead():
            if req.triple_dot:
                return (*prefix, f"{req.base.value}...HEAD", "--")
            return (*prefix, req.base.value, "HEAD", "--")
        case DiffWorktree():
            return (*prefix, req.base.value, "--")
        case DiffCommit(commit=commit):
            if req.triple_dot:
                return (*prefix, f"{req.base.value}...{commit.value}", "--")
            return (*prefix, req.base.value, commit.value, "--")
        case DiffRevision(rev=rev):
            if req.triple_dot:
                return (*prefix, f"{req.base.value}...{rev.value}", "--")
            return (*prefix, req.base.value, rev.value, "--")
        case _:
            assert_never(req.target)


def _render_fetch_tail(request: FetchRefRequest) -> tuple[str, ...]:
    args: list[str] = ["fetch"]
    if request.no_tags:
        args.append("--no-tags")
    if request.quiet:
        args.append("--quiet")
    if request.depth is not None:
        args.append(f"--depth={request.depth}")
    if request.filter_blob_none:
        args.append("--filter=blob:none")
    if request.end_of_options:
        args.append("--")
    args.extend((request.remote.value, request.ref.value))
    return tuple(args)


def _render_ls_remote_tail(request: LsRemoteRefRequest) -> tuple[str, ...]:
    args: list[str] = ["ls-remote"]
    if request.exit_code:
        args.append("--exit-code")
    if request.tags_only:
        args.append("--tags")
    args.extend((request.remote.value, request.ref.value))
    if request.include_peeled:
        args.append(f"{request.ref.value}^{{}}")
    return tuple(args)


_CoreAsyncRequest = (
    WorktreeStateRequest
    | HeadStateRequest
    | SymbolicRefRequest
    | ResolveCommitRequest
    | IsAncestorRequest
    | ChangedPathsRequest
    | CommitMetadataRequest
)

_ExtendedAsyncReadRequest = (
    RevParseRequest
    | RevParseGitDirRequest
    | RevParseGitCommonDirRequest
    | RevParseAbsoluteGitDirRequest
    | MergeBaseRequest
    | ShowBlobRequest
    | CatFileCommitExistsRequest
    | ArchiveTarRequest
    | LogTimestampsAuthorsRequest
)

_ExtendedAsyncOpRequest = (
    FetchRefRequest
    | LsRemoteRefRequest
    | RestorePathsRequest
    | CloneRequest
    | WorktreeAddRequest
    | WorktreeRemoveRequest
)


def _render_core_tail(request: _CoreAsyncRequest) -> _RenderedTail:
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
        case ChangedPathsRequest():
            return _RenderedTail("changed_paths", _render_changed_paths_tail(request))
        case CommitMetadataRequest(commit=commit):
            return _RenderedTail(
                "commit_metadata",
                ("show", "-s", "--format=%T%n%P%n%B", commit.value, "--"),
            )
        case _:
            assert_never(request)


def _render_extended_read_tail(request: _ExtendedAsyncReadRequest) -> _RenderedTail:
    match request:
        case RevParseRequest(rev=rev):
            return _RenderedTail("rev_parse", ("rev-parse", rev.value))
        case RevParseGitDirRequest():
            return _RenderedTail("rev_parse_git_dir", ("rev-parse", "--git-dir"))
        case RevParseGitCommonDirRequest(absolute=absolute):
            args = (
                ("rev-parse", "--path-format=absolute", "--git-common-dir")
                if absolute
                else ("rev-parse", "--git-common-dir")
            )
            return _RenderedTail("rev_parse_git_common_dir", args)
        case RevParseAbsoluteGitDirRequest():
            return _RenderedTail(
                "rev_parse_absolute_git_dir", ("rev-parse", "--absolute-git-dir")
            )
        case MergeBaseRequest(left=left, right=right):
            return _RenderedTail("merge_base", ("merge-base", left.value, right.value))
        case ShowBlobRequest(rev=rev, path=path):
            return _RenderedTail("show_blob", ("show", f"{rev.value}:{path.value}"))
        case CatFileCommitExistsRequest(rev=rev):
            return _RenderedTail(
                "cat_file_commit_exists", ("cat-file", "-e", f"{rev.value}^{{commit}}")
            )
        case ArchiveTarRequest(rev=rev):
            return _RenderedTail("archive_tar", ("archive", "--format=tar", rev.value))
        case LogTimestampsAuthorsRequest(ref=ref, limit=limit):
            return _RenderedTail(
                "log_timestamps_authors",
                ("log", f"-n{limit}", "--format=%at|%ae", ref.value),
            )
        case _:
            assert_never(request)


def _render_clone_tail(request: CloneRequest) -> tuple[str, ...]:
    args: list[str] = ["clone"]
    if request.quiet:
        args.append("--quiet")
    if request.depth is not None:
        args.extend(("--depth", str(request.depth)))
    args.extend(("--", request.source.value, str(request.dest)))
    return tuple(args)


def _render_worktree_add_tail(request: WorktreeAddRequest) -> tuple[str, ...]:
    args: list[str] = ["worktree", "add"]
    if request.detach:
        args.append("--detach")
    args.append(str(request.path))
    if request.ref is not None:
        args.append(request.ref.value)
    return tuple(args)


def _render_worktree_remove_tail(request: WorktreeRemoveRequest) -> tuple[str, ...]:
    args: list[str] = ["worktree", "remove"]
    if request.force:
        args.append("--force")
    args.append(str(request.path))
    return tuple(args)


def _render_extended_op_tail(request: _ExtendedAsyncOpRequest) -> _RenderedTail:
    match request:
        case FetchRefRequest():
            return _RenderedTail("fetch_ref", _render_fetch_tail(request))
        case LsRemoteRefRequest():
            return _RenderedTail("ls_remote_ref", _render_ls_remote_tail(request))
        case RestorePathsRequest(paths=paths):
            return _RenderedTail(
                "restore_paths", ("restore", "--", *(p.value for p in paths))
            )
        case CloneRequest():
            return _RenderedTail("clone", _render_clone_tail(request))
        case WorktreeAddRequest():
            return _RenderedTail("worktree_add", _render_worktree_add_tail(request))
        case WorktreeRemoveRequest():
            return _RenderedTail(
                "worktree_remove", _render_worktree_remove_tail(request)
            )
        case _:
            assert_never(request)


def _render_request_tail(request: AsyncGitRequest) -> _RenderedTail:
    if isinstance(request, _CoreAsyncRequest):
        return _render_core_tail(request)
    if isinstance(request, _ExtendedAsyncReadRequest):
        return _render_extended_read_tail(request)
    return _render_extended_op_tail(request)
