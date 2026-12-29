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

from ._path_utils import format_git_safe_directory_path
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
    ALL_CHANGES = "ACDMRTUXB"


class GitConfigKey(Enum):
    """Typed Git config keys permitted for automated CI commits & low-mem tuning."""

    USER_NAME = "user.name"
    USER_EMAIL = "user.email"
    CORE_PACKED_GIT_WINDOW_SIZE = "core.packedGitWindowSize"
    CORE_PACKED_GIT_LIMIT = "core.packedGitLimit"
    PACK_WINDOW_MEMORY = "pack.windowMemory"
    CORE_DELTA_BASE_CACHE_LIMIT = "core.deltaBaseCacheLimit"
    GREP_THREADS = "grep.threads"
    GC_AUTO = "gc.auto"
    MAINTENANCE_AUTO = "maintenance.auto"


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
        if (
            not raw
            or raw.startswith("-")
            or _CONTROL_WS_RE.search(raw)
            or ".." in raw
            or any(ch in raw for ch in ("?", "#", "&", "\\"))
        ):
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
class RevParseAbsoluteGitDirRequest:
    """Resolve the repository's absolute ``.git`` directory."""


@dataclass(frozen=True)
class RevParseGitCommonDirRequest:
    """Resolve the repository's common ``.git`` directory shared across worktrees."""

    absolute: bool = False


@dataclass(frozen=True)
class RevParseCurrentBranchRequest:
    """Resolve current checked-out branch name via ``--abbrev-ref HEAD``."""


@dataclass(frozen=True)
class RevParseRequest:
    """Resolve a revision expression (e.g. ``HEAD``, ``HEAD^``, ``HEAD^{tree}``)."""

    rev: Revision


@dataclass(frozen=True)
class RevParseVerifyRequest:
    """Resolve a revision expression via ``rev-parse --verify <rev>``."""

    rev: Revision


@dataclass(frozen=True)
class RevParseVerifyCommitRequest:
    """Verify whether a revision resolves to a local commit object."""

    rev: Revision
    quiet: bool = True


@dataclass(frozen=True)
class CatFileCommitExistsRequest:
    """Check whether ``<rev>^{commit}`` exists in the local object store."""

    rev: Revision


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
class ArchiveTarRequest:
    """Export a commit tree as an uncompressed tar stream via ``git archive``."""

    rev: Revision


@dataclass(frozen=True)
class LogTimestampsAuthorsRequest:
    """Read commit ``%at|%ae`` lines via ``git log -n<limit>``."""

    ref: Revision
    limit: int


@dataclass(frozen=True)
class DiffCachedQuietRequest:
    """Check whether staged index changes exist via ``git diff --cached --quiet``."""


@dataclass(frozen=True)
class LsRemoteTagRequest:
    """Query a remote for a tag (both peeled ``^{}`` and direct refs)."""

    remote: RemoteName
    tag: TagName


@dataclass(frozen=True)
class LsRemoteRefRequest:
    """Query a remote or repository URL for a ref/tag with optional ``--exit-code``."""

    remote: RemoteName
    ref: RefSpec
    tags_only: bool = False
    exit_code: bool = True
    include_peeled: bool = False


@dataclass(frozen=True)
class FetchRefRequest:
    """Fetch a ref from a remote."""

    remote: RemoteName
    ref: RefSpec
    no_tags: bool = True
    quiet: bool = True
    depth: int | None = None
    filter_blob_none: bool = False
    end_of_options: bool = False


@dataclass(frozen=True)
class AmendCommitMessageRequest:
    """Amend HEAD commit message via stdin without altering the tree."""

    message: str


@dataclass(frozen=True)
class RestorePathsRequest:
    """Restore working-tree files from index via ``git restore -- <paths...>``."""

    paths: tuple[RepoRelPath, ...]


@dataclass(frozen=True)
class CheckoutBranchRequest:
    """Create or reset a local branch via ``git checkout -B <branch>``."""

    branch: RefSpec
    force_create: bool = True


@dataclass(frozen=True)
class StagePathsRequest:
    """Stage repository paths via ``git add <paths...>``."""

    paths: tuple[RepoRelPath, ...]


@dataclass(frozen=True)
class CreateCommitRequest:
    """Create a commit with ``git commit -m <message>``."""

    message: str


@dataclass(frozen=True)
class PushRefRequest:
    """Push a refspec to a remote with optional ``--force-with-lease``."""

    remote: RemoteName
    refspec: RefSpec
    force_with_lease: bool = True


@dataclass(frozen=True)
class SetConfigRequest:
    """Set a repository-local Git config key."""

    key: GitConfigKey
    value: str


GitRequest = (
    RevParseGitDirRequest
    | RevParseAbsoluteGitDirRequest
    | RevParseGitCommonDirRequest
    | RevParseCurrentBranchRequest
    | RevParseRequest
    | RevParseVerifyRequest
    | RevParseVerifyCommitRequest
    | CatFileCommitExistsRequest
    | SymbolicRefRequest
    | MergeBaseRequest
    | IsAncestorRequest
    | ShowBlobRequest
    | CommitMetadataRequest
    | CommitMessageRequest
    | WorktreeStatusRequest
    | DiffNamesRequest
    | DiffNameStatusRequest
    | DiffCachedQuietRequest
    | LsFilesRequest
    | LsTreeRecursiveRequest
    | GrepFilesWithMatchesRequest
    | CatFileBatchRequest
    | ArchiveTarRequest
    | LogTimestampsAuthorsRequest
    | LsRemoteTagRequest
    | LsRemoteRefRequest
    | FetchRefRequest
    | AmendCommitMessageRequest
    | RestorePathsRequest
    | CheckoutBranchRequest
    | StagePathsRequest
    | CreateCommitRequest
    | PushRefRequest
    | SetConfigRequest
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
        case DiffFilter.ALL_CHANGES:
            return ("--diff-filter=ACDMRTUXB",)
        case _:
            assert_never(diff_filter)


# stringly: edge
def _git_config_key_wire(key: GitConfigKey) -> str:
    return key.value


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
    args.append("--")
    return tuple(args)


def _render_diff_name_status(req: DiffNameStatusRequest) -> tuple[str, ...]:
    args: list[str] = ["diff", "--name-status"]
    if req.detect_renames:
        args.append("-M")
    args.extend(_diff_filter_arg(req.diff_filter))
    args.extend(_diff_range_args(req.base, req.target, triple_dot=False))
    args.append("--")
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
    | RevParseAbsoluteGitDirRequest
    | RevParseGitCommonDirRequest
    | RevParseCurrentBranchRequest
    | RevParseRequest
    | RevParseVerifyRequest
    | RevParseVerifyCommitRequest
    | CatFileCommitExistsRequest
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
    | ArchiveTarRequest
    | LogTimestampsAuthorsRequest
)

_DiffOrWorktreeRequest = (
    WorktreeStatusRequest
    | DiffNamesRequest
    | DiffNameStatusRequest
    | DiffCachedQuietRequest
    | LsFilesRequest
)

_RemoteOrMutationRequest = (
    LsRemoteTagRequest
    | LsRemoteRefRequest
    | FetchRefRequest
    | AmendCommitMessageRequest
    | RestorePathsRequest
    | CheckoutBranchRequest
    | StagePathsRequest
    | CreateCommitRequest
    | PushRefRequest
    | SetConfigRequest
)


_RevParseRequest = (
    RevParseGitDirRequest
    | RevParseAbsoluteGitDirRequest
    | RevParseGitCommonDirRequest
    | RevParseCurrentBranchRequest
    | RevParseRequest
    | RevParseVerifyRequest
    | RevParseVerifyCommitRequest
)

_RefProbeRequest = (
    CatFileCommitExistsRequest
    | SymbolicRefRequest
    | MergeBaseRequest
    | IsAncestorRequest
)

_RemoteRequest = (
    LsRemoteTagRequest | LsRemoteRefRequest | FetchRefRequest | PushRefRequest
)

_MutationRequest = (
    AmendCommitMessageRequest
    | RestorePathsRequest
    | CheckoutBranchRequest
    | StagePathsRequest
    | CreateCommitRequest
    | SetConfigRequest
)


def _render_rev_parse(request: _RevParseRequest) -> _RenderedGitOp:
    match request:
        case RevParseGitDirRequest():
            return _RenderedGitOp("rev_parse_git_dir", ("rev-parse", "--git-dir"))
        case RevParseAbsoluteGitDirRequest():
            return _RenderedGitOp(
                "rev_parse_absolute_git_dir", ("rev-parse", "--absolute-git-dir")
            )
        case RevParseGitCommonDirRequest(absolute=absolute):
            args = (
                ("rev-parse", "--path-format=absolute", "--git-common-dir")
                if absolute
                else ("rev-parse", "--git-common-dir")
            )
            return _RenderedGitOp("rev_parse_git_common_dir", args)
        case RevParseCurrentBranchRequest():
            return _RenderedGitOp(
                "current_branch", ("rev-parse", "--abbrev-ref", "HEAD")
            )
        case RevParseRequest(rev=rev):
            return _RenderedGitOp(
                "rev_parse", ("rev-parse", "--verify", "--end-of-options", rev.value)
            )
        case RevParseVerifyRequest(rev=rev):
            return _RenderedGitOp(
                "rev_parse_verify",
                ("rev-parse", "--verify", "--end-of-options", rev.value),
            )
        case RevParseVerifyCommitRequest(rev=rev, quiet=quiet):
            flags = ("--verify", "--quiet") if quiet else ("--verify",)
            return _RenderedGitOp(
                "verify_commit",
                ("rev-parse", *flags, "--end-of-options", f"{rev.value}^{{commit}}"),
            )
        case _:
            assert_never(request)


def _render_ref_probe(request: _RefProbeRequest) -> _RenderedGitOp:
    match request:
        case CatFileCommitExistsRequest(rev=rev):
            return _RenderedGitOp(
                "cat_file_commit_exists", ("cat-file", "-e", f"{rev.value}^{{commit}}")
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


def _render_rev_or_ref(request: _RevOrRefRequest) -> _RenderedGitOp:
    if isinstance(request, _RevParseRequest):
        return _render_rev_parse(request)
    return _render_ref_probe(request)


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
                ("grep", "-l", "-z", "-E", "-e", pat, rev.value, "--", spec.value),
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
        case ArchiveTarRequest(rev=rev):
            return _RenderedGitOp(
                "archive_tar",
                ("archive", "--format=tar", rev.value),
                binary=True,
            )
        case LogTimestampsAuthorsRequest(ref=ref, limit=limit):
            return _RenderedGitOp(
                "log_timestamps_authors",
                ("log", f"-n{limit}", "--format=%at|%ae", ref.value),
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
        case DiffCachedQuietRequest():
            return _RenderedGitOp("diff_cached_quiet", ("diff", "--cached", "--quiet"))
        case LsFilesRequest():
            return _RenderedGitOp("ls_files", _render_ls_files(request))
        case _:
            assert_never(request)


def _render_ls_remote_ref(request: LsRemoteRefRequest) -> _RenderedGitOp:
    args: list[str] = ["ls-remote"]
    if request.exit_code:
        args.append("--exit-code")
    if request.tags_only:
        args.append("--tags")
    args.extend((request.remote.value, request.ref.value))
    if request.include_peeled:
        args.append(f"{request.ref.value}^{{}}")
    return _RenderedGitOp("ls_remote_ref", tuple(args))


def _render_fetch_ref(request: FetchRefRequest) -> _RenderedGitOp:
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
    return _RenderedGitOp("fetch_ref", tuple(args))


def _render_remote(request: _RemoteRequest) -> _RenderedGitOp:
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
        case LsRemoteRefRequest():
            return _render_ls_remote_ref(request)
        case FetchRefRequest():
            return _render_fetch_ref(request)
        case PushRefRequest(
            remote=remote, refspec=refspec, force_with_lease=force_with_lease
        ):
            args = ["push"]
            if force_with_lease:
                args.append("--force-with-lease")
            args.extend((remote.value, refspec.value))
            return _RenderedGitOp("push_ref", tuple(args))
        case _:
            assert_never(request)


def _render_mutation(request: _MutationRequest) -> _RenderedGitOp:
    match request:
        case AmendCommitMessageRequest(message=msg):
            return _RenderedGitOp(
                "amend_commit_message",
                ("commit", "--amend", "--quiet", "-F", "-"),
                stdin_data=msg,
            )
        case RestorePathsRequest(paths=paths):
            return _RenderedGitOp(
                "restore_paths",
                ("restore", "--", *(p.value for p in paths)),
            )
        case CheckoutBranchRequest(branch=branch, force_create=force_create):
            flag = "-B" if force_create else "-b"
            return _RenderedGitOp("checkout_branch", ("checkout", flag, branch.value))
        case StagePathsRequest(paths=paths):
            return _RenderedGitOp(
                "stage_paths", ("add", "--", *(p.value for p in paths))
            )
        case CreateCommitRequest(message=message):
            return _RenderedGitOp("create_commit", ("commit", "-m", message))
        case SetConfigRequest(key=key, value=value):
            return _RenderedGitOp(
                "set_config", ("config", "--", _git_config_key_wire(key), value)
            )
        case _:
            assert_never(request)


def _render_remote_or_mutation(request: _RemoteOrMutationRequest) -> _RenderedGitOp:
    if isinstance(request, _RemoteRequest):
        return _render_remote(request)
    return _render_mutation(request)


def _render_operation(request: GitRequest) -> _RenderedGitOp:
    if isinstance(request, _RevOrRefRequest):
        return _render_rev_or_ref(request)
    if isinstance(request, _ContentRequest):
        return _render_content(request)
    if isinstance(request, _DiffOrWorktreeRequest):
        return _render_diff_or_worktree(request)
    return _render_remote_or_mutation(request)


class GitManifest:
    """Compiled, exhaustive Git invocation manifest bound to one repository root.

    Pure and side-effect-free: canonicalization for ``RepositoryTrust.WORKSPACE``
    is declared via ``deferred_trust_root`` and executed inside transport.
    """

    def __init__(self, root: Path, options: GitOptions | None = None) -> None:
        self._root = root
        self._options = options or GitOptions()

    @property
    def root(self) -> Path:
        return self._root

    @property
    def options(self) -> GitOptions:
        return self._options

    def render(self, request: GitRequest) -> InvocationPlan:
        """Pure mapping from a typed ``GitRequest`` to an ``InvocationPlan``."""
        prefix: list[str] = ["git"]
        deferred_trust_root: Path | None = None
        trust_arg_index: int | None = None
        if self._options.pass_dash_c:
            prefix.extend(("-C", str(self._root)))
        if self._options.trust is RepositoryTrust.WORKSPACE:
            prefix.append("-c")
            trust_arg_index = len(prefix)
            prefix.append(
                f"safe.directory={format_git_safe_directory_path(self._root)}"
            )
            deferred_trust_root = self._root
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
            deferred_trust_root=deferred_trust_root,
            trust_arg_index=trust_arg_index,
        )
