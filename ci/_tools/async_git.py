"""Awaitable typed Python Git client (Pilot #1, soldr#5548).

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
    PartialOutputStatus,
    TerminationReason,
    default_async_stream_transport,
    default_async_transport,
    redact_sensitive,
)
from .async_git_manifest import (
    ArchiveTarRequest,
    AsyncDiffTarget,
    AsyncGitManifest,
    AsyncGitOptions,
    AsyncGitRequest,
    CatFileBatchCheckObjectsRequest,
    CatFileCommitExistsRequest,
    ChangedPathsRequest,
    CheckoutBranchRequest,
    CloneRequest,
    CloneUrl,
    CommitId,
    CommitMetadataRequest,
    CreateCommitRequest,
    DiffCachedQuietRequest,
    DiffFilter,
    FetchOidsStdinRequest,
    FetchRefRequest,
    GitConfigKey,
    HeadStateRequest,
    InitRepoRequest,
    IsAncestorRequest,
    LogTimestampsAuthorsRequest,
    LsRemoteRefRequest,
    LsTreeRecursiveRequest,
    MergeBaseRequest,
    ProbeDeadline,
    PushBranchRequest,
    RemoteAddRequest,
    RemoteGetUrlRequest,
    RepositoryTrust,
    ResolveCommitRequest,
    RestorePathsRequest,
    Revision,
    RevParseAbsoluteGitDirRequest,
    RevParseGitCommonDirRequest,
    RevParseGitDirRequest,
    RevParseRequest,
    SetConfigRequest,
    ShowBlobRequest,
    StageAllRequest,
    SymbolicRefRequest,
    WorktreeAddRequest,
    WorktreeRemoveRequest,
    WorktreeStateRequest,
)
from .git import CommitMetadata, HeadState, TreeEntry, WorktreeState
from .git_manifest import RefSpec, RemoteName, RepoRelPath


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
        stream_transport: AsyncStreamTransport | None = None,
    ) -> None:
        self._manifest = AsyncGitManifest(root, options)
        self._transport: AsyncCommandTransport = transport or default_async_transport
        self._stream_transport: AsyncStreamTransport = (
            stream_transport or default_async_stream_transport
        )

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

    async def worktree_status_raw(self) -> str:
        """Return raw ``git status --porcelain`` text."""
        return await self._run_text(WorktreeStateRequest())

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

    async def rev_parse(self, rev: Revision) -> str:
        """Resolve a revision expression via ``git rev-parse``."""
        value = (await self._run_text(RevParseRequest(rev))).strip()
        if not value:
            raise AsyncGitError(
                AsyncGitErrorKind.MALFORMED_OUTPUT,
                "rev_parse",
                f"empty rev-parse output for {rev.value!r}",
            )
        return value

    async def git_dir(self) -> Path | None:
        """Resolve ``--git-dir`` or return ``None`` when not a Git repository."""
        run = await self._run(RevParseGitDirRequest())
        if run.returncode != 0:
            return None
        raw = _decode_utf8("rev_parse_git_dir", run.outcome.stdout).strip()
        return Path(raw) if raw else None

    async def git_common_dir(self, *, absolute: bool = False) -> Path | None:
        """Resolve the shared ``--git-common-dir`` path or ``None`` if absent."""
        run = await self._run(RevParseGitCommonDirRequest(absolute=absolute))
        if run.returncode != 0:
            return None
        raw = _decode_utf8("rev_parse_git_common_dir", run.outcome.stdout).strip()
        return Path(raw) if raw else None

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

    async def merge_base(self, left: Revision, right: Revision) -> CommitId:
        """Compute merge-base commit OID of ``left`` and ``right``."""
        return _decode_commit_id(
            "merge_base", await self._run_text(MergeBaseRequest(left=left, right=right))
        )

    async def show_text(self, rev: Revision, path: RepoRelPath) -> str | None:
        """Read UTF-8 blob text at ``rev:path`` or ``None`` when absent."""
        run = await self._run(ShowBlobRequest(rev=rev, path=path, binary=False))
        if run.returncode != 0:
            return None
        return _decode_utf8("show_blob", run.outcome.stdout)

    async def commit_object_exists(self, rev: Revision) -> bool:
        """Check whether ``<rev>^{commit}`` exists in the local object store."""
        run = await self._run(CatFileCommitExistsRequest(rev=rev))
        return run.returncode == 0

    async def archive_tar_bytes(self, rev: Revision) -> bytes:
        """Export commit tree as tar bytes."""
        run = await self._run(ArchiveTarRequest(rev=rev))
        if run.returncode != 0:
            err_text = run.outcome.stderr.decode("utf-8", errors="replace").strip()
            raise AsyncGitError(
                AsyncGitErrorKind.EXIT_ERROR,
                "archive_tar",
                err_text or f"exit {run.returncode}",
                returncode=run.returncode,
                partial=run.outcome.partial,
            )
        return run.outcome.stdout

    async def log_timestamps_authors_raw(self, ref: Revision, *, limit: int) -> str:
        """Read ``%at|%ae`` lines via ``git log -n<limit>``."""
        return await self._run_text(LogTimestampsAuthorsRequest(ref=ref, limit=limit))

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

    async def restore_paths(self, paths: Sequence[RepoRelPath]) -> bool:
        """Restore working-tree paths; returns True when exit code is 0."""
        run = await self._run(RestorePathsRequest(paths=tuple(paths)))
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
        await self._run_text(SetConfigRequest(key=key, value=value))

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
                    blob_sha=_decode_commit_id("ls_tree_recursive", parts[2]),
                    path=path,
                )
            )
        return tuple(sorted(entries, key=lambda item: item.path))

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
                    _decode_commit_id("cat_file_batch_check_objects", parts[0])
                )
        return tuple(missing)

    async def fetch_oids_stdin(
        self, remote: RemoteName, oids: Sequence[CommitId]
    ) -> None:
        """Batch-fetch ``oids`` from ``remote`` over stdin in one promisor pack."""
        oid_tuple = tuple(oids)
        if not oid_tuple:
            return
        await self._run_text(FetchOidsStdinRequest(remote=remote, oids=oid_tuple))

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

    async def create_commit(self, message: str) -> None:
        """Create a commit with ``git commit -m <message>``."""
        await self._run_text(CreateCommitRequest(message=message))

    async def remote_get_url(self, remote: RemoteName) -> str | None:
        """Return the configured URL for ``remote``, or ``None`` if absent."""
        run = await self._run(RemoteGetUrlRequest(remote=remote))
        if run.returncode != 0:
            return None
        value = _decode_utf8("remote_get_url", run.outcome.stdout).strip()
        return value or None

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
