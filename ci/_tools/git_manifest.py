"""Git invocation manifest: the sole Python renderer of ``git`` argv (#5513, #5524).

No client method or caller may assemble ``git`` flags, config strings, or format
specifiers directly. Options and requests are validated immutable types rendered
exhaustively here into ``InvocationPlan``.
"""

# pyright: strict, reportUnnecessaryComparison=error, reportUnnecessaryContains=error, reportMatchNotExhaustive=error

from __future__ import annotations

import re
from dataclasses import dataclass
from enum import Enum
from pathlib import Path
from typing import assert_never

from ._transport import InvocationPlan, ToolId

_HEX_OID_RE = re.compile(r"^[0-9a-fA-F]{40}(?:[0-9a-fA-F]{24})?$")
_CONTROL_WS_RE = re.compile(r"[\x00-\x1f\x7f\s]")
_NUL_NL_RE = re.compile(r"[\x00\r\n]")


class RepositoryTrust(Enum):
    """Ownership trust policy for a repository-bound Git client (#5524)."""

    GIT_DEFAULT = "git-default"
    # Trusts ONLY the canonicalized workspace path; never emits a wildcard safe.directory.
    WORKSPACE = "workspace"


class OptionalLocks(Enum):
    """Whether read-only probes pass ``--no-optional-locks``."""

    DISABLED = "disabled"
    GIT_DEFAULT = "git-default"


class ProbeDeadline(Enum):
    """Bounded execution deadline profile for Git operations."""

    FAST = "fast"
    ATTESTATION = "attestation"
    STANDARD = "standard"
    REMOTE = "remote"
    BATCH = "batch"


class DiffFilter(Enum):
    """Typed ``--diff-filter`` values used by policy and ratchet queries."""

    ALL = "all"
    ADDED_MODIFIED = "AM"
    ADDED_MODIFIED_RENAMED = "AMR"


class LsFilesScope(Enum):
    """Typed file-listing scopes for ``git ls-files``."""

    TRACKED = "tracked"
    TRACKED_AND_UNTRACKED = "tracked-and-untracked"
    UNTRACKED_ONLY = "untracked-only"


@dataclass(frozen=True)
class CommitId:
    """Validated 40- or 64-character lowercase Git object ID."""

    value: str

    def __post_init__(self) -> None:
        raw = self.value.strip()
        if not _HEX_OID_RE.fullmatch(raw):
            raise ValueError(f"invalid Git object ID: {self.value!r}")
        object.__setattr__(self, "value", raw.lower())


@dataclass(frozen=True)
class Revision:
    """Validated Git revision expression (cannot begin with ``-``)."""

    value: str

    def __post_init__(self) -> None:
        raw = self.value
        if not raw or raw.startswith("-") or _CONTROL_WS_RE.search(raw):
            raise ValueError(f"invalid Git revision: {self.value!r}")


@dataclass(frozen=True)
class RepoRelPath:
    """Validated repository-relative path (no NUL/newlines or leading ``-``)."""

    value: str

    def __post_init__(self) -> None:
        raw = self.value
        if not raw or raw.startswith("-") or _NUL_NL_RE.search(raw):
            raise ValueError(f"invalid repository path: {self.value!r}")


@dataclass(frozen=True)
class RemoteName:
    """Validated Git remote name (e.g. ``origin``)."""

    value: str

    def __post_init__(self) -> None:
        raw = self.value
        if not raw or raw.startswith("-") or _CONTROL_WS_RE.search(raw):
            raise ValueError(f"invalid Git remote name: {self.value!r}")


@dataclass(frozen=True)
class TagName:
    """Validated Git tag name (e.g. ``v0.9.33``)."""

    value: str

    def __post_init__(self) -> None:
        raw = self.value
        if not raw or raw.startswith("-") or _CONTROL_WS_RE.search(raw):
            raise ValueError(f"invalid Git tag name: {self.value!r}")


@dataclass(frozen=True)
class RefSpec:
    """Validated Git branch or ref name for fetch operations."""

    value: str

    def __post_init__(self) -> None:
        raw = self.value
        if not raw or raw.startswith("-") or _CONTROL_WS_RE.search(raw):
            raise ValueError(f"invalid Git ref: {self.value!r}")


@dataclass(frozen=True)
class PathGlob:
    """Validated pathspec glob passed after ``--``."""

    value: str

    def __post_init__(self) -> None:
        raw = self.value
        if not raw or raw.startswith("-") or _NUL_NL_RE.search(raw):
            raise ValueError(f"invalid Git pathspec: {self.value!r}")


@dataclass(frozen=True)
class GitOptions:
    """Immutable construction options for a repository-bound Git client."""

    trust: RepositoryTrust = RepositoryTrust.GIT_DEFAULT
    locks: OptionalLocks = OptionalLocks.DISABLED
    deadline: ProbeDeadline = ProbeDeadline.STANDARD
    pass_dash_c: bool = False


@dataclass(frozen=True)
class DiffHead:
    """Diff target representing ``HEAD``."""


@dataclass(frozen=True)
class DiffWorktree:
    """Diff target representing the working tree."""


@dataclass(frozen=True)
class DiffRevision:
    """Diff target representing an explicit revision."""

    rev: Revision


DiffTarget = DiffHead | DiffWorktree | DiffRevision


@dataclass(frozen=True)
class RevParseGitDirRequest:
    """Resolve the repository's real ``.git`` directory (worktree-aware)."""


@dataclass(frozen=True)
class RevParseCurrentBranchRequest:
    """Resolve current checked-out branch name via ``--abbrev-ref HEAD``."""


@dataclass(frozen=True)
class RevParseRequest:
    """Resolve a revision expression (e.g. ``HEAD``, ``HEAD^``, ``HEAD^{tree}``)."""

    rev: Revision


@dataclass(frozen=True)
class RevParseVerifyCommitRequest:
    """Verify whether a revision resolves to a local commit object."""

    rev: Revision
    quiet: bool = True


@dataclass(frozen=True)
class SymbolicRefRequest:
    """Resolve a symbolic ref (e.g. ``HEAD`` or ``refs/remotes/origin/HEAD``)."""

    rev: Revision


@dataclass(frozen=True)
class MergeBaseRequest:
    """Compute merge base of two revisions."""

    left: Revision
    right: Revision


@dataclass(frozen=True)
class IsAncestorRequest:
    """Check whether ``ancestor`` is an ancestor of ``descendant``."""

    ancestor: Revision
    descendant: Revision


@dataclass(frozen=True)
class ShowBlobRequest:
    """Read a file blob at ``rev:path``."""

    rev: Revision
    path: RepoRelPath
    binary: bool = False


@dataclass(frozen=True)
class CommitMetadataRequest:
    """Read tree OID, parent OIDs, and commit message for ``rev``."""

    rev: Revision


@dataclass(frozen=True)
class CommitMessageRequest:
    """Read raw commit message body for ``rev``."""

    rev: Revision


@dataclass(frozen=True)
class WorktreeStatusRequest:
    """Read porcelain status of the working tree."""


@dataclass(frozen=True)
class DiffNamesRequest:
    """List changed paths between ``base`` and ``target``."""

    base: Revision
    target: DiffTarget
    triple_dot: bool = False
    nul_terminated: bool = True
    no_renames: bool = True
    diff_filter: DiffFilter = DiffFilter.ALL


@dataclass(frozen=True)
class DiffNameStatusRequest:
    """List changed paths with status codes (including rename source paths)."""

    base: Revision
    target: DiffTarget
    detect_renames: bool = True
    diff_filter: DiffFilter = DiffFilter.ADDED_MODIFIED_RENAMED


@dataclass(frozen=True)
class LsFilesRequest:
    """List tracked and/or untracked files in the repository."""

    scope: LsFilesScope = LsFilesScope.TRACKED
    nul_terminated: bool = True
    pathspec: RepoRelPath | None = None


@dataclass(frozen=True)
class LsTreeRecursiveRequest:
    """List recursive tree entries at ``rev``."""

    rev: Revision


@dataclass(frozen=True)
class GrepFilesWithMatchesRequest:
    """List files matching an extended regex at ``rev`` under ``pathspec``."""

    pattern: str
    rev: Revision
    pathspec: PathGlob


@dataclass(frozen=True)
class CatFileBatchRequest:
    """Read multiple Git objects in one ``git cat-file --batch`` invocation."""

    oids: tuple[CommitId, ...]


@dataclass(frozen=True)
class LsRemoteTagRequest:
    """Query a remote for a tag (both peeled ``^{}`` and direct refs)."""

    remote: RemoteName
    tag: TagName


@dataclass(frozen=True)
class FetchRefRequest:
    """Fetch a ref from a remote."""

    remote: RemoteName
    ref: RefSpec
    no_tags: bool = True
    quiet: bool = True


@dataclass(frozen=True)
class AmendCommitMessageRequest:
    """Amend HEAD commit message via stdin without altering the tree."""

    message: str


GitRequest = (
    RevParseGitDirRequest
    | RevParseCurrentBranchRequest
    | RevParseRequest
    | RevParseVerifyCommitRequest
    | SymbolicRefRequest
    | MergeBaseRequest
    | IsAncestorRequest
    | ShowBlobRequest
    | CommitMetadataRequest
    | CommitMessageRequest
    | WorktreeStatusRequest
    | DiffNamesRequest
    | DiffNameStatusRequest
    | LsFilesRequest
    | LsTreeRecursiveRequest
    | GrepFilesWithMatchesRequest
    | CatFileBatchRequest
    | LsRemoteTagRequest
    | FetchRefRequest
    | AmendCommitMessageRequest
)


def _deadline_seconds(deadline: ProbeDeadline) -> float:
    match deadline:
        case ProbeDeadline.FAST:
            return 2.0
        case ProbeDeadline.ATTESTATION:
            return 10.0
        case ProbeDeadline.STANDARD:
            return 15.0
        case ProbeDeadline.REMOTE:
            return 30.0
        case ProbeDeadline.BATCH:
            return 60.0
        case _:
            assert_never(deadline)


# stringly: edge
def _diff_filter_arg(diff_filter: DiffFilter) -> tuple[str, ...]:
    match diff_filter:
        case DiffFilter.ALL:
            return ()
        case DiffFilter.ADDED_MODIFIED:
            return ("--diff-filter=AM",)
        case DiffFilter.ADDED_MODIFIED_RENAMED:
            return ("--diff-filter=AMR",)
        case _:
            assert_never(diff_filter)


def _diff_range_args(
    base: Revision, target: DiffTarget, *, triple_dot: bool
) -> tuple[str, ...]:
    match target:
        case DiffHead():
            if triple_dot:
                return (f"{base.value}...HEAD",)
            return (base.value, "HEAD")
        case DiffWorktree():
            return (base.value,)
        case DiffRevision(rev=rev):
            if triple_dot:
                return (f"{base.value}...{rev.value}",)
            return (base.value, rev.value)
        case _:
            assert_never(target)


def _render_diff_names(req: DiffNamesRequest) -> tuple[str, ...]:
    args: list[str] = ["diff", "--name-only"]
    if req.nul_terminated:
        args.append("-z")
    if req.no_renames:
        args.append("--no-renames")
    args.extend(_diff_filter_arg(req.diff_filter))
    args.extend(_diff_range_args(req.base, req.target, triple_dot=req.triple_dot))
    if req.nul_terminated:
        args.append("--")
    return tuple(args)


def _render_diff_name_status(req: DiffNameStatusRequest) -> tuple[str, ...]:
    args: list[str] = ["diff", "--name-status"]
    if req.detect_renames:
        args.append("-M")
    args.extend(_diff_filter_arg(req.diff_filter))
    args.extend(_diff_range_args(req.base, req.target, triple_dot=False))
    return tuple(args)


def _render_ls_files(req: LsFilesRequest) -> tuple[str, ...]:
    args: list[str] = ["ls-files"]
    if req.nul_terminated:
        args.append("-z")
    match req.scope:
        case LsFilesScope.TRACKED:
            pass
        case LsFilesScope.TRACKED_AND_UNTRACKED:
            args.extend(("--cached", "--others", "--exclude-standard"))
        case LsFilesScope.UNTRACKED_ONLY:
            args.extend(("--others", "--exclude-standard"))
        case _:
            assert_never(req.scope)
    if req.pathspec is not None:
        args.extend(("--", req.pathspec.value))
    return tuple(args)


@dataclass(frozen=True)
class _RenderedGitOp:
    """Internal rendered Git operation before prefix assembly."""

    operation: str
    args: tuple[str, ...]
    binary: bool = False
    stdin_data: bytes | str | None = None


_RevOrRefRequest = (
    RevParseGitDirRequest
    | RevParseCurrentBranchRequest
    | RevParseRequest
    | RevParseVerifyCommitRequest
    | SymbolicRefRequest
    | MergeBaseRequest
    | IsAncestorRequest
)

_ContentRequest = (
    ShowBlobRequest
    | CommitMetadataRequest
    | CommitMessageRequest
    | LsTreeRecursiveRequest
    | GrepFilesWithMatchesRequest
    | CatFileBatchRequest
)

_DiffOrWorktreeRequest = (
    WorktreeStatusRequest | DiffNamesRequest | DiffNameStatusRequest | LsFilesRequest
)

_RemoteOrMutationRequest = (
    LsRemoteTagRequest | FetchRefRequest | AmendCommitMessageRequest
)


def _render_rev_or_ref(request: _RevOrRefRequest) -> _RenderedGitOp:
    match request:
        case RevParseGitDirRequest():
            return _RenderedGitOp("rev_parse_git_dir", ("rev-parse", "--git-dir"))
        case RevParseCurrentBranchRequest():
            return _RenderedGitOp(
                "current_branch", ("rev-parse", "--abbrev-ref", "HEAD")
            )
        case RevParseRequest(rev=rev):
            return _RenderedGitOp("rev_parse", ("rev-parse", rev.value))
        case RevParseVerifyCommitRequest(rev=rev, quiet=quiet):
            flags = ("--verify", "--quiet") if quiet else ("--verify",)
            return _RenderedGitOp(
                "verify_commit", ("rev-parse", *flags, f"{rev.value}^{{commit}}")
            )
        case SymbolicRefRequest(rev=rev):
            return _RenderedGitOp(
                "symbolic_ref", ("symbolic-ref", "--quiet", rev.value)
            )
        case MergeBaseRequest(left=left, right=right):
            return _RenderedGitOp("merge_base", ("merge-base", left.value, right.value))
        case IsAncestorRequest(ancestor=anc, descendant=desc):
            return _RenderedGitOp(
                "is_ancestor", ("merge-base", "--is-ancestor", anc.value, desc.value)
            )
        case _:
            assert_never(request)


def _render_content(request: _ContentRequest) -> _RenderedGitOp:
    match request:
        case ShowBlobRequest(rev=rev, path=path, binary=binary):
            return _RenderedGitOp(
                "show_blob", ("show", f"{rev.value}:{path.value}"), binary=binary
            )
        case CommitMetadataRequest(rev=rev):
            return _RenderedGitOp(
                "commit_metadata",
                ("show", "-s", "--format=%T%n%P%n%B", rev.value, "--"),
            )
        case CommitMessageRequest(rev=rev):
            return _RenderedGitOp(
                "commit_message", ("log", "-1", "--format=%B", rev.value)
            )
        case LsTreeRecursiveRequest(rev=rev):
            return _RenderedGitOp("ls_tree", ("ls-tree", "-r", rev.value))
        case GrepFilesWithMatchesRequest(pattern=pat, rev=rev, pathspec=spec):
            return _RenderedGitOp(
                "grep_files",
                ("grep", "-l", "-z", "-E", pat, rev.value, "--", spec.value),
                binary=True,
            )
        case CatFileBatchRequest(oids=oids):
            payload = "".join(f"{oid.value}\n" for oid in oids).encode("ascii")
            return _RenderedGitOp(
                "cat_file_batch",
                ("cat-file", "--batch"),
                binary=True,
                stdin_data=payload,
            )
        case _:
            assert_never(request)


def _render_diff_or_worktree(request: _DiffOrWorktreeRequest) -> _RenderedGitOp:
    match request:
        case WorktreeStatusRequest():
            return _RenderedGitOp("worktree_status", ("status", "--porcelain"))
        case DiffNamesRequest():
            return _RenderedGitOp("diff_names", _render_diff_names(request))
        case DiffNameStatusRequest():
            return _RenderedGitOp("diff_name_status", _render_diff_name_status(request))
        case LsFilesRequest():
            return _RenderedGitOp("ls_files", _render_ls_files(request))
        case _:
            assert_never(request)


def _render_remote_or_mutation(request: _RemoteOrMutationRequest) -> _RenderedGitOp:
    match request:
        case LsRemoteTagRequest(remote=remote, tag=tag):
            return _RenderedGitOp(
                "ls_remote_tag",
                (
                    "ls-remote",
                    "--tags",
                    remote.value,
                    f"refs/tags/{tag.value}^{{}}",
                    f"refs/tags/{tag.value}",
                ),
            )
        case FetchRefRequest(remote=remote, ref=ref, no_tags=no_tags, quiet=quiet):
            args: list[str] = ["fetch"]
            if no_tags:
                args.append("--no-tags")
            if quiet:
                args.append("--quiet")
            args.extend((remote.value, ref.value))
            return _RenderedGitOp("fetch_ref", tuple(args))
        case AmendCommitMessageRequest(message=msg):
            return _RenderedGitOp(
                "amend_commit_message",
                ("commit", "--amend", "--quiet", "-F", "-"),
                stdin_data=msg,
            )
        case _:
            assert_never(request)


def _render_operation(request: GitRequest) -> _RenderedGitOp:
    if isinstance(request, _RevOrRefRequest):
        return _render_rev_or_ref(request)
    if isinstance(request, _ContentRequest):
        return _render_content(request)
    if isinstance(request, _DiffOrWorktreeRequest):
        return _render_diff_or_worktree(request)
    return _render_remote_or_mutation(request)


class GitManifest:
    """Compiled, exhaustive Git invocation manifest bound to one repository root."""

    def __init__(self, root: Path, options: GitOptions | None = None) -> None:
        self._root = root
        self._options = options or GitOptions()
        self._trusted_workspace: Path | None = (
            root.resolve() if self._options.trust is RepositoryTrust.WORKSPACE else None
        )

    @property
    def root(self) -> Path:
        return self._root

    @property
    def options(self) -> GitOptions:
        return self._options

    def render(self, request: GitRequest) -> InvocationPlan:
        """Pure mapping from a typed ``GitRequest`` to an ``InvocationPlan``."""
        prefix: list[str] = ["git"]
        if self._options.pass_dash_c:
            prefix.extend(("-C", str(self._root)))
        if self._trusted_workspace is not None:
            prefix.extend(("-c", f"safe.directory={self._trusted_workspace}"))
        if self._options.locks is OptionalLocks.DISABLED:
            prefix.append("--no-optional-locks")
        rendered = _render_operation(request)
        return InvocationPlan(
            tool=ToolId.GIT,
            operation=rendered.operation,
            argv=(*prefix, *rendered.args),
            cwd=None if self._options.pass_dash_c else self._root,
            timeout=_deadline_seconds(self._options.deadline),
            binary_stdout=rendered.binary,
            stdin_data=rendered.stdin_data,
        )
