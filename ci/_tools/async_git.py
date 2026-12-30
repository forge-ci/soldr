"""Awaitable typed Python Git clients (local read, remote, mutation) (soldr#5548, #5723).

Exposes only ``async def`` command methods (``state = await git.worktree_state()``).
Zero argv construction lives here; all invocations render through
``AsyncGitManifest`` and execute on ``AsyncCommandTransport``.
"""

# pyright: strict, reportUnnecessaryComparison=error, reportUnnecessaryContains=error, reportMatchNotExhaustive=error

from __future__ import annotations

from collections.abc import Sequence
from dataclasses import dataclass
from enum import Enum
from pathlib import Path
from typing import assert_never

from ._async_transport import (
    AsyncCommandOutcome,
    AsyncCommandStream,
    AsyncCommandTransport,
    AsyncStreamTransport,
    TerminationReason,
    default_async_stream_transport,
    default_async_transport,
)
from .async_git_manifest import (
    AmendCommitMessageRequest,
    ArchiveTarRequest,
    AsyncDiffTarget,
    AsyncGitManifest,
    AsyncGitOptions,
    AsyncGitRequest,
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
    DiffFilter,
    DiffHead,
    DiffNamesRequest,
    DiffNameStatusRequest,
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
)
from .async_git_types import (
    AsyncGitError,
    AsyncGitErrorKind,
    ChangedFileStatus,
    CommitMetadata,
    HeadState,
    TreeEntry,
    WorktreeState,
    decode_commit_id,
    parse_commit_metadata,
    parse_ls_remote_tag,
    parse_name_status_lines,
)


class _GitObjectKind(Enum):
    BLOB = "blob"
    MISSING = "missing"
    OTHER = "other"


# stringly: edge
def parse_git_object_kind(raw: str) -> _GitObjectKind:
    if raw == "blob":
        return _GitObjectKind.BLOB
    if raw == "missing":
        return _GitObjectKind.MISSING
    return _GitObjectKind.OTHER


def _decode_utf8(operation: str, raw: bytes) -> str:
    try:
        return raw.decode("utf-8")
    except UnicodeDecodeError as exc:
        raise AsyncGitError(
            AsyncGitErrorKind.MALFORMED_OUTPUT,
            operation,
            f"non-UTF-8 stdout: {exc}",
        ) from exc


def _decode_nul_paths(
    operation: str, raw: str, *, strict_trailing_nul: bool = True
) -> tuple[str, ...]:
    if strict_trailing_nul and raw and not raw.endswith("\0"):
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


class _AsyncGitClientBase:
    """Shared manifest-backed async execution layer for Git clients."""

    def __init__(
        self,
        root: Path,
        options: AsyncGitOptions | None = None,
        *,
        transport: AsyncCommandTransport | None = None,
        stream_transport: AsyncStreamTransport | None = None,
    ) -> None:
        self._manifest = AsyncGitManifest(root, options)
        self._transport: AsyncCommandTransport = transport or default_async_transport
        self._stream_transport: AsyncStreamTransport = (
            stream_transport or default_async_stream_transport
        )

    @property
    def root(self) -> Path:
        return self._manifest.root

    @property
    def manifest(self) -> AsyncGitManifest:
        return self._manifest

    async def _run(self, request: AsyncGitRequest) -> _CompletedRun:
        plan = self._manifest.render(request)
        outcome = await self._transport(plan)
        returncode = _check_transport_outcome(plan.operation, outcome)
        return _CompletedRun(returncode=returncode, outcome=outcome)

    async def _run_bytes(self, request: AsyncGitRequest) -> bytes:
        plan = self._manifest.render(request)
        outcome = await self._transport(plan)
        returncode = _check_transport_outcome(plan.operation, outcome)
        if returncode != 0:
            err_text = outcome.stderr.decode("utf-8", errors="replace").strip()
            out_text = outcome.stdout.decode("utf-8", errors="replace").strip()
            raise AsyncGitError(
                AsyncGitErrorKind.EXIT_ERROR,
                plan.operation,
                err_text or out_text or f"exit {returncode}",
                returncode=returncode,
                partial=outcome.partial,
            )
        return outcome.stdout

    async def _run_text(self, request: AsyncGitRequest) -> str:
        raw = await self._run_bytes(request)
        return _decode_utf8(self._manifest.render(request).operation, raw)


class AsyncGitClient(_AsyncGitClientBase):
    """Awaitable typed Git client backed by ``AsyncGitManifest``."""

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
                locks=OptionalLocks.DISABLED,
                deadline=ProbeDeadline.ATTESTATION,
            ),
            transport=transport,
        )

    async def worktree_state(self) -> WorktreeState:
        """Return ``WorktreeState.CLEAN`` or ``WorktreeState.DIRTY``."""
        text = await self._run_text(WorktreeStateRequest())
        return WorktreeState.CLEAN if not text.strip() else WorktreeState.DIRTY

    async def worktree_status_raw(self) -> str:
        """Return raw ``git status --porcelain`` text."""
        return await self._run_text(WorktreeStateRequest())

    async def status_porcelain_paths(self) -> tuple[str, ...]:
        """Return paths extracted from ``git status --porcelain`` lines."""
        text = await self._run_text(WorktreeStateRequest())
        paths: list[str] = []
        for line in text.splitlines():
            if len(line) > 3:
                paths.append(line[3:].strip())
        return tuple(paths)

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

    async def current_branch(self) -> str:
        """Return checked-out branch name via ``git rev-parse --abbrev-ref HEAD``."""
        return (await self._run_text(RevParseCurrentBranchRequest())).strip()

    async def resolve_commit(self, rev: Revision) -> CommitId:
        """Resolve ``rev`` to a validated ``CommitId``."""
        return decode_commit_id(
            "resolve_commit", await self._run_text(ResolveCommitRequest(rev))
        )

    async def rev_parse(self, rev: Revision) -> str:
        """Resolve a revision expression via ``git rev-parse``."""
        raw = await self._run_text(RevParseRequest(rev))
        value = next((ln.strip() for ln in raw.splitlines() if ln.strip()), "")
        if not value:
            raise AsyncGitError(
                AsyncGitErrorKind.MALFORMED_OUTPUT,
                "rev_parse",
                f"empty rev-parse output for {rev.value!r}",
            )
        return value

    async def rev_parse_verify(self, rev: Revision) -> str:
        """Resolve a revision expression via ``git rev-parse --verify``."""
        value = (await self._run_text(RevParseVerifyRequest(rev))).strip()
        if not value:
            raise AsyncGitError(
                AsyncGitErrorKind.MALFORMED_OUTPUT,
                "rev_parse_verify",
                f"empty rev-parse --verify output for {rev.value!r}",
            )
        return value

    async def verify_commit_exists(self, rev: Revision) -> bool:
        """Return True when ``<rev>^{commit}`` resolves locally."""
        run = await self._run(RevParseVerifyCommitRequest(rev=rev, quiet=True))
        return run.returncode == 0

    async def commit_object_exists(self, rev: Revision) -> bool:
        """Check whether ``<rev>^{commit}`` exists in the local object store."""
        run = await self._run(CatFileCommitExistsRequest(rev=rev))
        return run.returncode == 0

    async def git_dir(self) -> Path | None:
        """Resolve ``--git-dir`` or return ``None`` when not a Git repository."""
        try:
            run = await self._run(RevParseGitDirRequest())
        except AsyncGitError as exc:
            if exc.kind is AsyncGitErrorKind.UNAVAILABLE:
                return None
            raise
        if run.returncode != 0:
            return None
        raw = _decode_utf8("rev_parse_git_dir", run.outcome.stdout)
        first = next((ln.strip() for ln in raw.splitlines() if ln.strip()), "")
        if not first:
            return None
        path = Path(first)
        return path if path.is_absolute() else self.root / path

    async def git_common_dir(self, *, absolute: bool = False) -> Path | None:
        """Resolve the shared ``--git-common-dir`` path or ``None`` if absent."""
        run = await self._run(RevParseGitCommonDirRequest(absolute=absolute))
        if run.returncode != 0:
            return None
        raw = _decode_utf8("rev_parse_git_common_dir", run.outcome.stdout).strip()
        if not raw:
            return None
        path = Path(raw)
        return path if path.is_absolute() else self.root / path

    async def absolute_git_dir(self) -> Path:
        """Resolve ``--absolute-git-dir``."""
        raw = (await self._run_text(RevParseAbsoluteGitDirRequest())).strip()
        if not raw:
            raise AsyncGitError(
                AsyncGitErrorKind.MALFORMED_OUTPUT,
                "rev_parse_absolute_git_dir",
                "empty --absolute-git-dir output",
            )
        return Path(raw)

    async def merge_base(
        self, left: CommitId | Revision, right: CommitId | Revision | None = None
    ) -> CommitId:
        """Compute merge-base commit OID of ``left`` and ``right`` (default ``HEAD``)."""
        rhs: CommitId | Revision = right if right is not None else Revision("HEAD")
        return decode_commit_id(
            "merge_base", await self._run_text(MergeBaseRequest(left=left, right=rhs))
        )

    async def is_ancestor(
        self, ancestor: CommitId | Revision, descendant: CommitId | Revision
    ) -> bool:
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

    async def show_text(self, rev: Revision, path: RepoRelPath) -> str | None:
        """Read UTF-8 blob text at ``rev:path`` or ``None`` when absent."""
        run = await self._run(ShowBlobRequest(rev=rev, path=path, binary=False))
        if run.returncode != 0:
            return None
        return _decode_utf8("show_blob", run.outcome.stdout)

    async def show_bytes(self, rev: Revision, path: RepoRelPath) -> bytes | None:
        """Read raw blob bytes at ``rev:path`` or ``None`` when absent."""
        run = await self._run(ShowBlobRequest(rev=rev, path=path, binary=True))
        if run.returncode != 0:
            return None
        return run.outcome.stdout

    async def commit_metadata(self, commit: CommitId | Revision) -> CommitMetadata:
        """Fetch and decode commit tree OID, parent OIDs, and raw message."""
        raw = await self._run_text(CommitMetadataRequest(commit))
        return parse_commit_metadata(raw)

    async def commit_message(self, rev: Revision) -> str:
        """Fetch raw commit message body for ``rev``."""
        return await self._run_text(CommitMessageRequest(rev))

    async def changed_paths(
        self,
        base: CommitId | Revision,
        target: AsyncDiffTarget,
        *,
        triple_dot: bool = False,
        diff_filter: DiffFilter = DiffFilter.ALL,
    ) -> tuple[str, ...]:
        """Return changed relative paths between ``base`` and ``target``."""
        raw = await self._run_text(
            ChangedPathsRequest(
                base, target, triple_dot=triple_dot, diff_filter=diff_filter
            )
        )
        return _decode_nul_paths("changed_paths", raw)

    async def diff_paths(
        self,
        base: CommitId | Revision,
        target: AsyncDiffTarget | None = None,
        *,
        triple_dot: bool = False,
        nul_terminated: bool = True,
        no_renames: bool = True,
        diff_filter: DiffFilter = DiffFilter.ALL,
    ) -> tuple[str, ...]:
        """List changed relative paths between ``base`` and ``target``."""
        raw = await self._run_text(
            DiffNamesRequest(
                base=base,
                target=target or DiffHead(),
                triple_dot=triple_dot,
                nul_terminated=nul_terminated,
                no_renames=no_renames,
                diff_filter=diff_filter,
            )
        )
        if nul_terminated:
            return _decode_nul_paths("diff_names", raw, strict_trailing_nul=False)
        return tuple(ln for ln in raw.splitlines() if ln.strip())

    async def diff_name_status(
        self,
        base: CommitId | Revision,
        target: AsyncDiffTarget | None = None,
        *,
        detect_renames: bool = True,
        diff_filter: DiffFilter = DiffFilter.ADDED_MODIFIED_RENAMED,
    ) -> tuple[ChangedFileStatus, ...]:
        """List changed files with status codes (and rename baseline paths)."""
        raw = await self._run_text(
            DiffNameStatusRequest(
                base=base,
                target=target or DiffHead(),
                detect_renames=detect_renames,
                diff_filter=diff_filter,
            )
        )
        return parse_name_status_lines(raw)

    async def ls_files(
        self,
        scope: LsFilesScope = LsFilesScope.TRACKED,
        *,
        nul_terminated: bool = True,
        pathspec: RepoRelPath | None = None,
    ) -> tuple[str, ...]:
        """List tracked and/or untracked files via ``git ls-files``."""
        raw = await self._run_text(
            LsFilesRequest(
                scope=scope,
                nul_terminated=nul_terminated,
                pathspec=pathspec,
            )
        )
        if nul_terminated:
            return _decode_nul_paths("ls_files", raw, strict_trailing_nul=False)
        return tuple(ln for ln in raw.splitlines() if ln.strip())

    async def ls_tree_recursive(self, rev: Revision) -> tuple[TreeEntry, ...]:
        """List all entries recursively at ``rev``."""
        raw = await self._run_text(LsTreeRecursiveRequest(rev=rev))
        entries: list[TreeEntry] = []
        for line in raw.splitlines():
            if "\t" not in line:
                continue
            meta, path = line.split("\t", 1)
            parts = meta.split()
            if len(parts) < 3:
                continue
            entries.append(
                TreeEntry(
                    filemode=parts[0],
                    blob_sha=decode_commit_id("ls_tree_recursive", parts[2]),
                    path=path,
                )
            )
        return tuple(sorted(entries, key=lambda item: item.path))

    async def ls_tree_blobs(self, rev: Revision) -> tuple[TreeEntry, ...]:
        """List all blob entries recursively at ``rev``."""
        raw = await self._run_text(LsTreeRecursiveRequest(rev=rev))
        entries: list[TreeEntry] = []
        for line in raw.splitlines():
            if "\t" not in line:
                continue
            meta, path = line.split("\t", 1)
            parts = meta.split()
            if len(parts) < 3:
                continue
            if parse_git_object_kind(parts[1]) is not _GitObjectKind.BLOB:
                continue
            entries.append(
                TreeEntry(
                    filemode=parts[0],
                    blob_sha=decode_commit_id("ls_tree_recursive", parts[2]),
                    path=path,
                )
            )
        return tuple(sorted(entries, key=lambda item: item.path))

    async def grep_matching_paths(
        self, pattern: str, rev: Revision, pathspec: PathGlob
    ) -> tuple[str, ...]:
        """Return repository-relative paths matching ``pattern`` at ``rev``."""
        run = await self._run(
            GrepFilesWithMatchesRequest(pattern=pattern, rev=rev, pathspec=pathspec)
        )
        if run.returncode == 1 or not run.outcome.stdout:
            return ()
        if run.returncode != 0:
            err_text = run.outcome.stderr.decode("utf-8", errors="replace").strip()
            raise AsyncGitError(
                AsyncGitErrorKind.EXIT_ERROR,
                "grep_files",
                err_text or f"exit {run.returncode}",
                returncode=run.returncode,
                partial=run.outcome.partial,
            )
        prefix = f"{rev.value}:".encode()
        matched: list[str] = []
        for item in run.outcome.stdout.split(b"\x00"):
            if not item:
                continue
            rel = item[len(prefix) :] if item.startswith(prefix) else item
            matched.append(rel.decode("utf-8", errors="replace"))
        return tuple(matched)

    async def cat_file_batch(self, oids: Sequence[CommitId]) -> bytes:
        """Read multiple Git objects in one ``git cat-file --batch`` invocation."""
        oid_tuple = tuple(oids)
        if not oid_tuple:
            return b""
        return await self._run_bytes(CatFileBatchRequest(oids=oid_tuple))

    async def archive_tar_bytes(self, rev: Revision) -> bytes:
        """Export commit tree as tar bytes."""
        return await self._run_bytes(ArchiveTarRequest(rev=rev))

    async def log_timestamps_authors_raw(self, ref: Revision, *, limit: int) -> str:
        """Read ``%at|%ae`` lines via ``git log -n<limit>``."""
        return await self._run_text(LogTimestampsAuthorsRequest(ref=ref, limit=limit))

    async def log_timestamps_authors_outcome(
        self, ref: Revision, *, limit: int
    ) -> AsyncCommandOutcome:
        """Execute ``git log -n<limit> --format=%at|%ae`` and return raw outcome."""
        return (
            await self._run(LogTimestampsAuthorsRequest(ref=ref, limit=limit))
        ).outcome

    async def find_missing_objects(
        self, oids: Sequence[CommitId], *, no_lazy_fetch: bool = True
    ) -> tuple[CommitId, ...]:
        """Return the subset of ``oids`` missing from the local object store."""
        oid_tuple = tuple(oids)
        if not oid_tuple:
            return ()
        raw = await self._run_text(
            CatFileBatchCheckObjectsRequest(oids=oid_tuple, no_lazy_fetch=no_lazy_fetch)
        )
        missing: list[CommitId] = []
        for line in raw.splitlines():
            parts = line.split()
            if (
                len(parts) >= 2
                and parse_git_object_kind(parts[1]) is _GitObjectKind.MISSING
            ):
                missing.append(
                    decode_commit_id("cat_file_batch_check_objects", parts[0])
                )
        return tuple(missing)

    async def has_staged_changes(self) -> bool:
        """Return True when staged index changes exist (``git diff --cached --quiet``)."""
        run = await self._run(DiffCachedQuietRequest())
        if run.returncode == 0:
            return False
        if run.returncode == 1:
            return True
        err_text = run.outcome.stderr.decode("utf-8", errors="replace").strip()
        raise AsyncGitError(
            AsyncGitErrorKind.EXIT_ERROR,
            "diff_cached_quiet",
            err_text or f"exit {run.returncode}",
            returncode=run.returncode,
            partial=run.outcome.partial,
        )

    async def remote_get_url(self, remote: RemoteName) -> str | None:
        """Return the configured URL for ``remote``, or ``None`` if absent."""
        run = await self._run(RemoteGetUrlRequest(remote=remote))
        if run.returncode != 0:
            return None
        value = _decode_utf8("remote_get_url", run.outcome.stdout).strip()
        return value or None

    async def fetch_ref(
        self,
        remote: RemoteName,
        ref: RefSpec,
        *,
        no_tags: bool = True,
        quiet: bool = True,
        depth: int | None = None,
        filter_blob_none: bool = False,
        end_of_options: bool = False,
    ) -> None:
        """Fetch ``ref`` from ``remote``."""
        await self._run_text(
            FetchRefRequest(
                remote=remote,
                ref=ref,
                no_tags=no_tags,
                quiet=quiet,
                depth=depth,
                filter_blob_none=filter_blob_none,
                end_of_options=end_of_options,
            )
        )

    async def fetch_oids_stdin(
        self, remote: RemoteName, oids: Sequence[CommitId]
    ) -> None:
        """Batch-fetch ``oids`` from ``remote`` over stdin in one promisor pack."""
        oid_tuple = tuple(oids)
        if not oid_tuple:
            return
        await self._run_text(FetchOidsStdinRequest(remote=remote, oids=oid_tuple))

    async def ls_remote_ref_exists(
        self,
        remote: RemoteName,
        ref: RefSpec,
        *,
        tags_only: bool = False,
    ) -> bool:
        """Check whether ``ref`` exists on ``remote``."""
        run = await self._run(
            LsRemoteRefRequest(
                remote=remote, ref=ref, tags_only=tags_only, exit_code=True
            )
        )
        return run.returncode == 0

    async def clone(
        self,
        source: CloneUrl | str,
        dest: Path,
        *,
        branch: RefSpec | None = None,
        depth: int | None = None,
        quiet: bool = False,
        git_config_global: Path | None = None,
    ) -> None:
        """Clone ``source`` into ``dest`` without embedding credentials in the URL."""
        clone_source = source if isinstance(source, CloneUrl) else CloneUrl(source)
        await self._run_text(
            CloneRequest(
                source=clone_source,
                dest=dest,
                branch=branch,
                depth=depth,
                quiet=quiet,
                git_config_global=git_config_global,
            )
        )

    async def clone_stream(
        self,
        source: CloneUrl | str,
        dest: Path,
        *,
        branch: RefSpec | None = None,
        depth: int | None = None,
        quiet: bool = False,
        git_config_global: Path | None = None,
    ) -> AsyncCommandStream:
        """Stream ``git clone`` output as an ``AsyncCommandStream``."""
        clone_source = source if isinstance(source, CloneUrl) else CloneUrl(source)
        plan = self._manifest.render(
            CloneRequest(
                source=clone_source,
                dest=dest,
                branch=branch,
                depth=depth,
                quiet=quiet,
                git_config_global=git_config_global,
            )
        )
        return await self._stream_transport(plan)

    async def restore_paths(self, paths: Sequence[RepoRelPath]) -> bool:
        """Restore working-tree paths; returns True when exit code is 0."""
        run = await self._run(RestorePathsRequest(paths=tuple(paths)))
        return run.returncode == 0

    async def worktree_add(
        self,
        path: Path,
        *,
        ref: Revision | None = None,
        detach: bool = False,
    ) -> None:
        """Create a linked Git worktree at ``path``."""
        await self._run_text(WorktreeAddRequest(path=path, ref=ref, detach=detach))

    async def worktree_add_stream(
        self,
        path: Path,
        *,
        ref: Revision | None = None,
        detach: bool = False,
    ) -> AsyncCommandStream:
        """Stream ``git worktree add`` output as an ``AsyncCommandStream``."""
        plan = self._manifest.render(
            WorktreeAddRequest(path=path, ref=ref, detach=detach)
        )
        return await self._stream_transport(plan)

    async def worktree_remove(self, path: Path, *, force: bool = False) -> bool:
        """Remove a linked Git worktree; returns True when exit code is 0."""
        run = await self._run(WorktreeRemoveRequest(path=path, force=force))
        return run.returncode == 0

    async def set_local_config(self, key: GitConfigKey, value: str) -> None:
        """Set a repository-local Git config key."""
        await self._run_text(SetConfigRequest(key=key, value=value, local=True))

    async def init_repo(self) -> None:
        """Initialize a fresh Git repository in ``root``."""
        await self._run_text(InitRepoRequest())

    async def checkout_branch(
        self, branch: RefSpec, *, force_create: bool = False
    ) -> None:
        """Create and switch to ``branch`` via ``git checkout -b/-B``."""
        await self._run_text(
            CheckoutBranchRequest(branch=branch, force_create=force_create)
        )

    async def stage_all(self) -> None:
        """Stage all working-tree changes via ``git add -A``."""
        await self._run_text(StageAllRequest())

    async def create_commit(self, message: str) -> None:
        """Create a commit with ``git commit -m <message>``."""
        await self._run_text(CreateCommitRequest(message=message))

    async def remote_add(self, remote: RemoteName, url: str) -> None:
        """Register ``remote`` pointing at clean ``url``."""
        await self._run_text(RemoteAddRequest(remote=remote, url=url))

    async def push_branch(
        self,
        remote: RemoteName,
        branch: RefSpec,
        *,
        force: bool = False,
        git_config_global: Path | None = None,
    ) -> None:
        """Push ``branch`` to ``remote`` with optional ephemeral ``GIT_CONFIG_GLOBAL``."""
        await self._run_text(
            PushBranchRequest(
                remote=remote,
                branch=branch,
                force=force,
                git_config_global=git_config_global,
            )
        )


class AsyncGitRemoteClient(_AsyncGitClientBase):
    """Explicit remote-access async Git client separated from local read-only probes."""

    def __init__(
        self,
        root: Path,
        options: AsyncGitOptions | None = None,
        *,
        transport: AsyncCommandTransport | None = None,
        stream_transport: AsyncStreamTransport | None = None,
    ) -> None:
        resolved_opts = options or AsyncGitOptions(
            locks=OptionalLocks.GIT_DEFAULT,
            deadline=ProbeDeadline.REMOTE,
        )
        super().__init__(
            root,
            resolved_opts,
            transport=transport,
            stream_transport=stream_transport,
        )

    async def ls_remote_tag(self, remote: RemoteName, tag: TagName) -> CommitId | None:
        """Resolve a remote tag to its peeled or direct commit OID."""
        raw = await self._run_text(LsRemoteTagRequest(remote=remote, tag=tag))
        return parse_ls_remote_tag(raw)

    async def ls_remote_ref_exists(
        self,
        remote: RemoteName,
        ref: RefSpec,
        *,
        tags_only: bool = False,
    ) -> bool:
        """Check whether ``ref`` exists on ``remote``."""
        run = await self._run(
            LsRemoteRefRequest(
                remote=remote, ref=ref, tags_only=tags_only, exit_code=True
            )
        )
        return run.returncode == 0

    async def ls_remote_ref_lines(
        self,
        remote: RemoteName,
        ref: RefSpec,
        *,
        include_peeled: bool = True,
    ) -> tuple[str, ...]:
        """Return non-empty lines from ``git ls-remote --exit-code``."""
        raw = await self._run_text(
            LsRemoteRefRequest(
                remote=remote,
                ref=ref,
                tags_only=False,
                exit_code=True,
                include_peeled=include_peeled,
            )
        )
        return tuple(ln for ln in raw.splitlines() if ln.strip())

    async def fetch_ref(
        self,
        remote: RemoteName,
        ref: RefSpec,
        *,
        no_tags: bool = True,
        quiet: bool = True,
        depth: int | None = None,
        filter_blob_none: bool = False,
        end_of_options: bool = False,
    ) -> AsyncCommandOutcome:
        """Fetch ``ref`` from ``remote`` and return the completed outcome."""
        return (
            await self._run(
                FetchRefRequest(
                    remote=remote,
                    ref=ref,
                    no_tags=no_tags,
                    quiet=quiet,
                    depth=depth,
                    filter_blob_none=filter_blob_none,
                    end_of_options=end_of_options,
                )
            )
        ).outcome

    async def push_ref(
        self,
        remote: RemoteName,
        refspec: RefSpec,
        *,
        force_with_lease: bool = True,
    ) -> None:
        """Push ``refspec`` to ``remote`` (with ``--force-with-lease`` by default)."""
        await self._run_text(
            PushRefRequest(
                remote=remote,
                refspec=refspec,
                force_with_lease=force_with_lease,
            )
        )


class AsyncGitMutationClient(_AsyncGitClientBase):
    """Explicit mutating local async Git client separated from read-only probes."""

    async def amend_commit_message(self, message: str) -> None:
        """Amend HEAD commit message via stdin without altering the tree."""
        await self._run_text(AmendCommitMessageRequest(message=message))

    async def restore_paths(
        self, paths: Sequence[RepoRelPath], *, check: bool = True
    ) -> AsyncCommandOutcome:
        """Restore working-tree paths from index."""
        if check:
            plan = self._manifest.render(RestorePathsRequest(paths=tuple(paths)))
            outcome = await self._transport(plan)
            rc = _check_transport_outcome(plan.operation, outcome)
            if rc != 0:
                err_text = outcome.stderr.decode("utf-8", errors="replace").strip()
                raise AsyncGitError(
                    AsyncGitErrorKind.EXIT_ERROR,
                    plan.operation,
                    err_text or f"exit {rc}",
                    returncode=rc,
                    partial=outcome.partial,
                )
            return outcome
        return (await self._run(RestorePathsRequest(paths=tuple(paths)))).outcome

    async def checkout_branch(
        self, branch: RefSpec, *, force_create: bool = True
    ) -> None:
        """Create or reset ``branch`` via ``git checkout -B/-b``."""
        await self._run_text(
            CheckoutBranchRequest(branch=branch, force_create=force_create)
        )

    async def stage_paths(self, paths: Sequence[RepoRelPath]) -> None:
        """Stage specific repository paths via ``git add -- <paths...>``."""
        await self._run_text(StagePathsRequest(paths=tuple(paths)))

    async def create_commit(self, message: str) -> None:
        """Create a commit with ``git commit -m <message>``."""
        await self._run_text(CreateCommitRequest(message=message))

    async def set_config(
        self, key: GitConfigKey, value: str, *, local: bool = True
    ) -> None:
        """Set a repository Git config key."""
        await self._run_text(SetConfigRequest(key=key, value=value, local=local))


__all__ = [
    "AsyncGitClient",
    "AsyncGitError",
    "AsyncGitErrorKind",
    "AsyncGitMutationClient",
    "AsyncGitRemoteClient",
    "parse_git_object_kind",
]
