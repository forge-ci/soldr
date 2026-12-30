"""Pure, side-effect-free Git invocation manifest for async Git clients (soldr#5548, #5723).

Only this module spells ``git`` flags and subcommands. Path canonicalization
for ``RepositoryTrust.WORKSPACE`` is declared via ``deferred_trust_root`` and
resolved inside the async execution layer, never inside ``render``.
"""

# pyright: strict, reportUnnecessaryComparison=error, reportUnnecessaryContains=error, reportMatchNotExhaustive=error

from __future__ import annotations

from dataclasses import dataclass
from pathlib import Path
from typing import assert_never

from soldr._async_process import EnvOverride
from soldr._env import EnvKey

from ._async_transport import (
    AsyncCommandPolicy,
    AsyncInvocationPlan,
    AsyncToolId,
)
from ._path_utils import format_git_safe_directory_path
from .async_git_types import (
    AmendCommitMessageRequest,
    ArchiveTarRequest,
    AsyncDiffTarget,
    AsyncGitOptions,
    CatFileBatchCheckObjectsRequest,
    CatFileBatchRequest,
    CatFileCommitExistsRequest,
    ChangedPathsRequest,
    CheckoutBranchRequest,
    CloneRequest,
    CloneUrl,
    CommitId,
    CommitMessageRequest,
    CommitMetadataRequest,
    CreateCommitRequest,
    DiffCachedQuietRequest,
    DiffCommit,
    DiffFilter,
    DiffHead,
    DiffNamesRequest,
    DiffNameStatusRequest,
    DiffRevision,
    DiffTarget,
    DiffWorktree,
    FetchOidsStdinRequest,
    FetchRefRequest,
    GitConfigKey,
    GrepFilesWithMatchesRequest,
    HeadStateRequest,
    InitRepoRequest,
    IsAncestorRequest,
    LogTimestampsAuthorsRequest,
    LsFilesRequest,
    LsFilesScope,
    LsRemoteRefRequest,
    LsRemoteTagRequest,
    LsTreeRecursiveRequest,
    MergeBaseRequest,
    OptionalLocks,
    PathGlob,
    ProbeDeadline,
    PushBranchRequest,
    PushRefRequest,
    RefSpec,
    RemoteAddRequest,
    RemoteGetUrlRequest,
    RemoteName,
    RepoRelPath,
    RepositoryTrust,
    ResolveCommitRequest,
    RestorePathsRequest,
    Revision,
    RevParseAbsoluteGitDirRequest,
    RevParseCurrentBranchRequest,
    RevParseGitCommonDirRequest,
    RevParseGitDirRequest,
    RevParseRequest,
    RevParseVerifyCommitRequest,
    RevParseVerifyRequest,
    SetConfigRequest,
    ShowBlobRequest,
    StageAllRequest,
    StagePathsRequest,
    SymbolicRefRequest,
    TagName,
    WorktreeAddRequest,
    WorktreeRemoveRequest,
    WorktreeStateRequest,
    WorktreeStatusRequest,
)


# stringly: edge
def _config_key_wire(key: GitConfigKey) -> str:
    return key.value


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


AsyncGitRequest = (
    WorktreeStateRequest
    | HeadStateRequest
    | SymbolicRefRequest
    | ResolveCommitRequest
    | IsAncestorRequest
    | ChangedPathsRequest
    | CommitMetadataRequest
    | CommitMessageRequest
    | RevParseRequest
    | RevParseVerifyRequest
    | RevParseVerifyCommitRequest
    | RevParseCurrentBranchRequest
    | RevParseGitDirRequest
    | RevParseGitCommonDirRequest
    | RevParseAbsoluteGitDirRequest
    | MergeBaseRequest
    | ShowBlobRequest
    | CatFileCommitExistsRequest
    | DiffNamesRequest
    | DiffNameStatusRequest
    | LsFilesRequest
    | GrepFilesWithMatchesRequest
    | CatFileBatchRequest
    | ArchiveTarRequest
    | LogTimestampsAuthorsRequest
    | LsTreeRecursiveRequest
    | DiffCachedQuietRequest
    | CatFileBatchCheckObjectsRequest
    | FetchRefRequest
    | FetchOidsStdinRequest
    | LsRemoteTagRequest
    | LsRemoteRefRequest
    | CloneRequest
    | RemoteGetUrlRequest
    | RemoteAddRequest
    | PushRefRequest
    | PushBranchRequest
    | AmendCommitMessageRequest
    | RestorePathsRequest
    | WorktreeAddRequest
    | WorktreeRemoveRequest
    | SetConfigRequest
    | InitRepoRequest
    | CheckoutBranchRequest
    | StagePathsRequest
    | StageAllRequest
    | CreateCommitRequest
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

        if self._options.pass_dash_c:
            argv.extend(("-C", str(self._root)))

        if self._options.trust is RepositoryTrust.WORKSPACE:
            argv.append("-c")
            trust_arg_index = len(argv)
            argv.append(f"safe.directory={format_git_safe_directory_path(self._root)}")
            deferred_trust_root = self._root

        if self._options.locks is OptionalLocks.DISABLED:
            argv.append("--no-optional-locks")

        rendered = _render_request_tail(request)
        argv.extend(rendered.tail)

        policy = AsyncCommandPolicy(
            deadline_secs=_deadline_seconds(self._options.deadline),
            output_limits=self._options.output_limits,
            cancellation=self._options.cancellation,
            env_overrides=rendered.env_overrides,
            stdin_data=rendered.stdin_data,
        )
        return AsyncInvocationPlan(
            tool=AsyncToolId.GIT,
            operation=rendered.operation,
            argv=tuple(argv),
            cwd=None if self._options.pass_dash_c else self._root,
            policy=policy,
            deferred_trust_root=deferred_trust_root,
            trust_arg_index=trust_arg_index,
        )


@dataclass(frozen=True)
class _RenderedTail:
    operation: str
    tail: tuple[str, ...]
    stdin_data: bytes | None = None
    env_overrides: tuple[EnvOverride, ...] = ()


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


def _diff_range_args(
    base: CommitId | Revision, target: AsyncDiffTarget, *, triple_dot: bool
) -> tuple[str, ...]:
    match target:
        case DiffHead():
            if triple_dot:
                return (f"{base.value}...HEAD",)
            return (base.value, "HEAD")
        case DiffWorktree():
            return (base.value,)
        case DiffCommit(commit=commit):
            if triple_dot:
                return (f"{base.value}...{commit.value}",)
            return (base.value, commit.value)
        case DiffRevision(rev=rev):
            if triple_dot:
                return (f"{base.value}...{rev.value}",)
            return (base.value, rev.value)
        case _:
            assert_never(target)


def _render_changed_paths_tail(req: ChangedPathsRequest) -> tuple[str, ...]:
    return (
        "diff",
        "--name-only",
        "-z",
        "--no-renames",
        *_diff_filter_tail(req.diff_filter),
        *_diff_range_args(req.base, req.target, triple_dot=req.triple_dot),
        "--",
    )


def _render_diff_names_tail(req: DiffNamesRequest) -> tuple[str, ...]:
    args: list[str] = ["diff", "--name-only"]
    if req.nul_terminated:
        args.append("-z")
    if req.no_renames:
        args.append("--no-renames")
    args.extend(_diff_filter_tail(req.diff_filter))
    args.extend(_diff_range_args(req.base, req.target, triple_dot=req.triple_dot))
    args.append("--")
    return tuple(args)


def _render_diff_name_status_tail(req: DiffNameStatusRequest) -> tuple[str, ...]:
    args: list[str] = ["diff", "--name-status"]
    if req.detect_renames:
        args.append("-M")
    args.extend(_diff_filter_tail(req.diff_filter))
    args.extend(_diff_range_args(req.base, req.target, triple_dot=False))
    args.append("--")
    return tuple(args)


def _render_ls_files_tail(req: LsFilesRequest) -> tuple[str, ...]:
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
    | CommitMessageRequest
)

_ProbeReadRequest = (
    RevParseRequest
    | RevParseVerifyRequest
    | RevParseVerifyCommitRequest
    | RevParseCurrentBranchRequest
    | RevParseGitDirRequest
    | RevParseGitCommonDirRequest
    | RevParseAbsoluteGitDirRequest
    | MergeBaseRequest
    | ShowBlobRequest
    | CatFileCommitExistsRequest
)

_TreeReadRequest = (
    DiffNamesRequest
    | DiffNameStatusRequest
    | LsFilesRequest
    | GrepFilesWithMatchesRequest
    | CatFileBatchRequest
    | ArchiveTarRequest
    | LogTimestampsAuthorsRequest
    | LsTreeRecursiveRequest
    | DiffCachedQuietRequest
    | CatFileBatchCheckObjectsRequest
    | RemoteGetUrlRequest
)

_RemoteOpRequest = (
    FetchRefRequest
    | FetchOidsStdinRequest
    | LsRemoteTagRequest
    | LsRemoteRefRequest
    | CloneRequest
    | RemoteAddRequest
    | PushRefRequest
    | PushBranchRequest
)

_LocalMutationRequest = (
    AmendCommitMessageRequest
    | RestorePathsRequest
    | WorktreeAddRequest
    | WorktreeRemoveRequest
    | SetConfigRequest
    | InitRepoRequest
    | CheckoutBranchRequest
    | StagePathsRequest
    | StageAllRequest
    | CreateCommitRequest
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
        case CommitMessageRequest(rev=rev):
            return _RenderedTail(
                "commit_message", ("log", "-1", "--format=%B", rev.value)
            )
        case _:
            assert_never(request)


def _render_rev_parse_tail(request: _ProbeReadRequest) -> _RenderedTail | None:
    match request:
        case RevParseRequest(rev=rev):
            return _RenderedTail(
                "rev_parse", ("rev-parse", "--verify", "--end-of-options", rev.value)
            )
        case RevParseVerifyRequest(rev=rev):
            return _RenderedTail(
                "rev_parse_verify",
                ("rev-parse", "--verify", "--end-of-options", rev.value),
            )
        case RevParseVerifyCommitRequest(rev=rev, quiet=quiet):
            flags = ("--verify", "--quiet") if quiet else ("--verify",)
            return _RenderedTail(
                "verify_commit",
                ("rev-parse", *flags, "--end-of-options", f"{rev.value}^{{commit}}"),
            )
        case RevParseCurrentBranchRequest():
            return _RenderedTail(
                "current_branch", ("rev-parse", "--abbrev-ref", "HEAD")
            )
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
        case _:
            return None


def _render_probe_read_tail(request: _ProbeReadRequest) -> _RenderedTail:
    rev_parse = _render_rev_parse_tail(request)
    if rev_parse is not None:
        return rev_parse
    match request:
        case MergeBaseRequest(left=left, right=right):
            return _RenderedTail("merge_base", ("merge-base", left.value, right.value))
        case ShowBlobRequest(rev=rev, path=path):
            return _RenderedTail("show_blob", ("show", f"{rev.value}:{path.value}"))
        case CatFileCommitExistsRequest(rev=rev):
            return _RenderedTail(
                "cat_file_commit_exists", ("cat-file", "-e", f"{rev.value}^{{commit}}")
            )
        case _:
            raise AssertionError(f"unexpected probe request: {request!r}")


def _render_diff_and_files_tail(request: _TreeReadRequest) -> _RenderedTail | None:
    match request:
        case DiffNamesRequest():
            return _RenderedTail("diff_names", _render_diff_names_tail(request))
        case DiffNameStatusRequest():
            return _RenderedTail(
                "diff_name_status", _render_diff_name_status_tail(request)
            )
        case LsFilesRequest():
            return _RenderedTail("ls_files", _render_ls_files_tail(request))
        case GrepFilesWithMatchesRequest(pattern=pat, rev=rev, pathspec=spec):
            return _RenderedTail(
                "grep_files",
                ("grep", "-l", "-z", "-E", "-e", pat, rev.value, "--", spec.value),
            )
        case DiffCachedQuietRequest():
            return _RenderedTail("diff_cached_quiet", ("diff", "--cached", "--quiet"))
        case _:
            return None


def _render_tree_read_tail(request: _TreeReadRequest) -> _RenderedTail:
    diff_tail = _render_diff_and_files_tail(request)
    if diff_tail is not None:
        return diff_tail
    match request:
        case CatFileBatchRequest(oids=oids):
            payload = "".join(f"{oid.value}\n" for oid in oids).encode("ascii")
            return _RenderedTail(
                "cat_file_batch", ("cat-file", "--batch"), stdin_data=payload
            )
        case ArchiveTarRequest(rev=rev):
            return _RenderedTail("archive_tar", ("archive", "--format=tar", rev.value))
        case LogTimestampsAuthorsRequest(ref=ref, limit=limit):
            return _RenderedTail(
                "log_timestamps_authors",
                ("log", f"-n{limit}", "--format=%at|%ae", ref.value),
            )
        case LsTreeRecursiveRequest(rev=rev):
            return _RenderedTail("ls_tree_recursive", ("ls-tree", "-r", rev.value))
        case CatFileBatchCheckObjectsRequest(oids=oids, no_lazy_fetch=no_lazy_fetch):
            prefix: tuple[str, ...] = ("--no-lazy-fetch",) if no_lazy_fetch else ()
            payload = "".join(f"{oid.value}\n" for oid in oids).encode("utf-8")
            return _RenderedTail(
                "cat_file_batch_check_objects",
                (*prefix, "cat-file", "--batch-check=%(objectname) %(objecttype)"),
                stdin_data=payload,
            )
        case RemoteGetUrlRequest(remote=remote):
            return _RenderedTail("remote_get_url", ("remote", "get-url", remote.value))
        case _:
            raise AssertionError(f"unexpected tree read request: {request!r}")


def _render_clone_tail(request: CloneRequest) -> _RenderedTail:
    args: list[str] = ["clone"]
    if request.quiet:
        args.append("--quiet")
    if request.depth is not None:
        args.extend(("--depth", str(request.depth)))
    if request.branch is not None:
        args.extend(("--branch", request.branch.value))
    args.extend(("--", request.source.value, str(request.dest)))
    env_overrides = (
        (EnvOverride(EnvKey.GIT_CONFIG_GLOBAL, str(request.git_config_global)),)
        if request.git_config_global is not None
        else ()
    )
    return _RenderedTail("clone", tuple(args), env_overrides=env_overrides)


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


def _render_push_branch_tail(request: PushBranchRequest) -> _RenderedTail:
    args: list[str] = ["push"]
    if request.force:
        args.append("--force")
    args.extend(("--", request.remote.value, request.branch.value))
    env_overrides = (
        (EnvOverride(EnvKey.GIT_CONFIG_GLOBAL, str(request.git_config_global)),)
        if request.git_config_global is not None
        else ()
    )
    return _RenderedTail("push_branch", tuple(args), env_overrides=env_overrides)


def _render_remote_op_tail(request: _RemoteOpRequest) -> _RenderedTail:
    match request:
        case FetchRefRequest():
            return _RenderedTail("fetch_ref", _render_fetch_tail(request))
        case FetchOidsStdinRequest(remote=remote, oids=oids):
            payload = "".join(f"{oid.value}\n" for oid in oids).encode("utf-8")
            return _RenderedTail(
                "fetch_oids_stdin",
                (
                    "-c",
                    "fetch.negotiationAlgorithm=noop",
                    "fetch",
                    remote.value,
                    "--quiet",
                    "--no-tags",
                    "--no-write-fetch-head",
                    "--recurse-submodules=no",
                    "--no-auto-maintenance",
                    "--filter=blob:none",
                    "--stdin",
                ),
                stdin_data=payload,
            )
        case LsRemoteTagRequest(remote=remote, tag=tag):
            return _RenderedTail(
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
            return _RenderedTail("ls_remote_ref", _render_ls_remote_tail(request))
        case CloneRequest():
            return _render_clone_tail(request)
        case RemoteAddRequest(remote=remote, url=url):
            return _RenderedTail("remote_add", ("remote", "add", remote.value, url))
        case PushRefRequest(
            remote=remote, refspec=refspec, force_with_lease=force_with_lease
        ):
            args = ["push"]
            if force_with_lease:
                args.append("--force-with-lease")
            args.extend((remote.value, refspec.value))
            return _RenderedTail("push_ref", tuple(args))
        case PushBranchRequest():
            return _render_push_branch_tail(request)
        case _:
            assert_never(request)


def _render_repo_setup_mutation_tail(
    request: _LocalMutationRequest,
) -> _RenderedTail | None:
    match request:
        case WorktreeAddRequest():
            return _RenderedTail("worktree_add", _render_worktree_add_tail(request))
        case WorktreeRemoveRequest():
            return _RenderedTail(
                "worktree_remove", _render_worktree_remove_tail(request)
            )
        case SetConfigRequest(key=key, value=value, local=local):
            flags = ("--local", "--") if local else ("--",)
            return _RenderedTail(
                "set_config", ("config", *flags, _config_key_wire(key), value)
            )
        case InitRepoRequest():
            return _RenderedTail("init_repo", ("init",))
        case CheckoutBranchRequest(branch=branch, force_create=force_create):
            flag = "-B" if force_create else "-b"
            return _RenderedTail("checkout_branch", ("checkout", flag, branch.value))
        case _:
            return None


def _render_local_mutation_tail(request: _LocalMutationRequest) -> _RenderedTail:
    setup = _render_repo_setup_mutation_tail(request)
    if setup is not None:
        return setup
    match request:
        case AmendCommitMessageRequest(message=msg):
            return _RenderedTail(
                "amend_commit_message",
                ("commit", "--amend", "--quiet", "-F", "-"),
                stdin_data=msg.encode("utf-8"),
            )
        case RestorePathsRequest(paths=paths):
            return _RenderedTail(
                "restore_paths", ("restore", "--", *(p.value for p in paths))
            )
        case StagePathsRequest(paths=paths):
            return _RenderedTail(
                "stage_paths", ("add", "--", *(p.value for p in paths))
            )
        case StageAllRequest():
            return _RenderedTail("stage_all", ("add", "-A"))
        case CreateCommitRequest(message=message):
            return _RenderedTail("create_commit", ("commit", "-m", message))
        case _:
            raise AssertionError(f"unexpected local mutation request: {request!r}")


def _render_request_tail(request: AsyncGitRequest) -> _RenderedTail:
    if isinstance(request, _CoreAsyncRequest):
        return _render_core_tail(request)
    if isinstance(request, _ProbeReadRequest):
        return _render_probe_read_tail(request)
    if isinstance(request, _TreeReadRequest):
        return _render_tree_read_tail(request)
    if isinstance(request, _RemoteOpRequest):
        return _render_remote_op_tail(request)
    return _render_local_mutation_tail(request)


__all__ = [
    "AmendCommitMessageRequest",
    "ArchiveTarRequest",
    "AsyncDiffTarget",
    "AsyncGitManifest",
    "AsyncGitOptions",
    "AsyncGitRequest",
    "CatFileBatchCheckObjectsRequest",
    "CatFileBatchRequest",
    "CatFileCommitExistsRequest",
    "ChangedPathsRequest",
    "CheckoutBranchRequest",
    "CloneRequest",
    "CloneUrl",
    "CommitId",
    "CommitMessageRequest",
    "CommitMetadataRequest",
    "CreateCommitRequest",
    "DiffCachedQuietRequest",
    "DiffCommit",
    "DiffFilter",
    "DiffHead",
    "DiffNameStatusRequest",
    "DiffNamesRequest",
    "DiffRevision",
    "DiffTarget",
    "DiffWorktree",
    "FetchOidsStdinRequest",
    "FetchRefRequest",
    "GitConfigKey",
    "GrepFilesWithMatchesRequest",
    "HeadStateRequest",
    "InitRepoRequest",
    "IsAncestorRequest",
    "LogTimestampsAuthorsRequest",
    "LsFilesRequest",
    "LsFilesScope",
    "LsRemoteRefRequest",
    "LsRemoteTagRequest",
    "LsTreeRecursiveRequest",
    "MergeBaseRequest",
    "OptionalLocks",
    "PathGlob",
    "ProbeDeadline",
    "PushBranchRequest",
    "PushRefRequest",
    "RefSpec",
    "RemoteAddRequest",
    "RemoteGetUrlRequest",
    "RemoteName",
    "RepoRelPath",
    "RepositoryTrust",
    "ResolveCommitRequest",
    "RestorePathsRequest",
    "RevParseAbsoluteGitDirRequest",
    "RevParseCurrentBranchRequest",
    "RevParseGitCommonDirRequest",
    "RevParseGitDirRequest",
    "RevParseRequest",
    "RevParseVerifyCommitRequest",
    "RevParseVerifyRequest",
    "Revision",
    "SetConfigRequest",
    "ShowBlobRequest",
    "StageAllRequest",
    "StagePathsRequest",
    "SymbolicRefRequest",
    "TagName",
    "WorktreeAddRequest",
    "WorktreeRemoveRequest",
    "WorktreeStateRequest",
    "WorktreeStatusRequest",
]
