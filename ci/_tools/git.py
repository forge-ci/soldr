"""Repository-bound typed Python Git clients (local read, remote, mutation) (#5513).

Zero argv assembly lives here: every command is rendered exclusively by
``git_manifest.GitManifest`` and executed via a ``CommandTransport``.
"""

# pyright: strict, reportUnnecessaryComparison=error, reportUnnecessaryContains=error, reportMatchNotExhaustive=error

from __future__ import annotations

from collections.abc import Sequence
from dataclasses import dataclass
from enum import Enum
from pathlib import Path

from ._transport import (
    CommandTransport,
    ProcessOutput,
    default_transport,
    redact_sensitive,
)
from .git_manifest import (
    AmendCommitMessageRequest,
    ArchiveTarRequest,
    CatFileBatchRequest,
    CatFileCommitExistsRequest,
    CheckoutBranchRequest,
    CommitId,
    CommitMessageRequest,
    CommitMetadataRequest,
    CreateCommitRequest,
    DiffCachedQuietRequest,
    DiffFilter,
    DiffHead,
    DiffNamesRequest,
    DiffNameStatusRequest,
    DiffRevision,
    DiffTarget,
    DiffWorktree,
    FetchRefRequest,
    GitConfigKey,
    GitManifest,
    GitOptions,
    GitRequest,
    GrepFilesWithMatchesRequest,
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
    PushRefRequest,
    RefSpec,
    RemoteName,
    RepoRelPath,
    RepositoryTrust,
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
    StagePathsRequest,
    SymbolicRefRequest,
    TagName,
    WorktreeStatusRequest,
)


class GitErrorKind(Enum):
    """Typed failure classification for Git tool operations."""

    INVALID_INPUT = "invalid-input"
    UNAVAILABLE = "unavailable"
    TIMEOUT = "timeout"
    EXIT_ERROR = "exit-error"
    MALFORMED_OUTPUT = "malformed-output"
    NOT_FOUND = "not-found"


class GitError(Exception):
    """Structured, redacted error raised by typed Git clients."""

    def __init__(
        self,
        kind: GitErrorKind,
        operation: str,
        detail: str,
        *,
        returncode: int | None = None,
    ) -> None:
        self.kind = kind
        self.operation = operation
        self.returncode = returncode
        self.detail = redact_sensitive(detail)
        super().__init__(f"git {operation} failed ({self.detail})")


class WorktreeState(Enum):
    """Working tree cleanliness classification."""

    CLEAN = "clean"
    DIRTY = "dirty"


class HeadState(Enum):
    """HEAD attachment state."""

    ATTACHED = "attached"
    DETACHED = "detached"


class DiffStatusKind(Enum):
    """Parsed single-letter git diff-status code."""

    ADDED = "A"
    MODIFIED = "M"
    RENAMED = "R"
    DELETED = "D"
    COPIED = "C"
    OTHER = "other"


@dataclass(frozen=True)
class ChangedFileStatus:
    """One file entry returned by ``git diff --name-status``."""

    path: str
    baseline_path: str | None
    status: DiffStatusKind


@dataclass(frozen=True)
class CommitMetadata:
    """Decoded commit tree OID, parent OIDs, and raw message."""

    tree: CommitId
    parents: tuple[CommitId, ...]
    message: str


@dataclass(frozen=True)
class TreeEntry:
    """One blob/tree entry from ``git ls-tree -r``."""

    filemode: str
    blob_sha: CommitId
    path: str


def _parse_diff_status(code: str) -> DiffStatusKind:
    if not code:
        return DiffStatusKind.OTHER
    first = code[0]
    if first == "A":
        return DiffStatusKind.ADDED
    if first == "M":
        return DiffStatusKind.MODIFIED
    if first == "R":
        return DiffStatusKind.RENAMED
    if first == "D":
        return DiffStatusKind.DELETED
    if first == "C":
        return DiffStatusKind.COPIED
    return DiffStatusKind.OTHER


def _check_transport_health(operation: str, out: ProcessOutput) -> None:
    if out.missing_executable:
        raise GitError(
            GitErrorKind.UNAVAILABLE,
            operation,
            out.stderr or "git executable not found on PATH",
            returncode=out.returncode,
        )
    if out.timed_out:
        raise GitError(
            GitErrorKind.TIMEOUT,
            operation,
            out.stderr or "git command timed out",
            returncode=out.returncode,
        )


def _require_ok(operation: str, out: ProcessOutput) -> ProcessOutput:
    _check_transport_health(operation, out)
    if out.returncode != 0:
        detail = (out.stderr or out.stdout).strip() or f"exit {out.returncode}"
        raise GitError(
            GitErrorKind.EXIT_ERROR,
            operation,
            detail,
            returncode=out.returncode,
        )
    return out


def _decode_nul_paths(raw: str) -> tuple[str, ...]:
    if not raw:
        return ()
    return tuple(item for item in raw.split("\0") if item)


def _decode_commit_id(operation: str, raw: str) -> CommitId:
    try:
        return CommitId(raw.strip())
    except ValueError as exc:
        raise GitError(
            GitErrorKind.MALFORMED_OUTPUT,
            operation,
            f"expected commit OID, got {raw.strip()!r}",
        ) from exc


def parse_commit_metadata(raw: str) -> CommitMetadata:
    """Decode ``%T%n%P%n%B`` output into a validated ``CommitMetadata``."""
    parts = raw.split("\n", 2)
    if len(parts) < 2:
        raise GitError(
            GitErrorKind.MALFORMED_OUTPUT,
            "commit_metadata",
            "missing tree/parents header lines",
        )
    tree = _decode_commit_id("commit_metadata", parts[0])
    parents = tuple(
        _decode_commit_id("commit_metadata", token)
        for token in parts[1].strip().split()
        if token
    )
    message = parts[2] if len(parts) > 2 else ""
    return CommitMetadata(tree=tree, parents=parents, message=message)


def parse_name_status_lines(raw: str) -> tuple[ChangedFileStatus, ...]:
    """Decode ``git diff --name-status`` output into typed ``ChangedFileStatus`` records."""
    entries: list[ChangedFileStatus] = []
    for line in raw.splitlines():
        fields = line.rstrip("\n").split("\t")
        if len(fields) < 2 or not fields[0]:
            continue
        status = _parse_diff_status(fields[0])
        if (
            status in (DiffStatusKind.RENAMED, DiffStatusKind.COPIED)
            and len(fields) >= 3
        ):
            entries.append(
                ChangedFileStatus(
                    path=fields[2],
                    baseline_path=fields[1],
                    status=status,
                )
            )
        elif status is DiffStatusKind.ADDED:
            entries.append(
                ChangedFileStatus(
                    path=fields[1],
                    baseline_path=None,
                    status=status,
                )
            )
        else:
            entries.append(
                ChangedFileStatus(
                    path=fields[1],
                    baseline_path=fields[1],
                    status=status,
                )
            )
    return tuple(entries)


def parse_ls_remote_tag(raw: str) -> CommitId | None:
    """Decode ``git ls-remote --tags`` output, preferring peeled ``^{}`` commit OIDs."""
    peeled: list[str] = []
    direct: list[str] = []
    for line in raw.splitlines():
        stripped = line.strip()
        if not stripped:
            continue
        parts = stripped.split()
        if len(parts) < 2:
            continue
        sha, ref = parts[0], parts[1]
        if ref.endswith("^{}"):
            peeled.append(sha)
        else:
            direct.append(sha)
    chosen = peeled or direct
    if not chosen:
        return None
    return _decode_commit_id("ls_remote_tag", chosen[0])


class _GitClientBase:
    """Shared manifest-backed execution layer for Git clients."""

    def __init__(
        self,
        root: Path,
        options: GitOptions | None = None,
        *,
        transport: CommandTransport = default_transport,
    ) -> None:
        self._manifest = GitManifest(root, options)
        self._transport = transport

    @property
    def root(self) -> Path:
        return self._manifest.root

    @property
    def manifest(self) -> GitManifest:
        return self._manifest

    def _execute(self, request: GitRequest) -> ProcessOutput:
        plan = self._manifest.render(request)
        return self._transport(plan)


class GitClient(_GitClientBase):
    """Repository-bound local read-only Git client."""

    @classmethod
    def for_attestation(
        cls, root: Path, *, transport: CommandTransport = default_transport
    ) -> GitClient:
        return cls(
            root,
            GitOptions(
                trust=RepositoryTrust.WORKSPACE,
                locks=OptionalLocks.DISABLED,
                deadline=ProbeDeadline.ATTESTATION,
            ),
            transport=transport,
        )

    def git_dir(self) -> Path | None:
        out = self._execute(RevParseGitDirRequest())
        if out.missing_executable or out.timed_out or out.returncode != 0:
            return None
        first = next((ln.strip() for ln in out.stdout.splitlines() if ln.strip()), "")
        if not first:
            return None
        path = Path(first)
        if not path.is_absolute():
            path = self.root / path
        resolved = path.resolve()
        return resolved if resolved.is_dir() else None

    def absolute_git_dir(self) -> Path:
        out = _require_ok(
            "rev_parse_absolute_git_dir",
            self._execute(RevParseAbsoluteGitDirRequest()),
        )
        raw = out.stdout.strip()
        if not raw:
            raise GitError(
                GitErrorKind.MALFORMED_OUTPUT,
                "rev_parse_absolute_git_dir",
                "empty --absolute-git-dir output",
            )
        return Path(raw)

    def git_common_dir(self, *, absolute: bool = False) -> Path | None:
        out = self._execute(RevParseGitCommonDirRequest(absolute=absolute))
        if out.missing_executable or out.timed_out or out.returncode != 0:
            return None
        raw = out.stdout.strip()
        if not raw:
            return None
        path = Path(raw)
        if not path.is_absolute():
            path = self.root / path
        return path.resolve()

    def current_branch(self) -> str:
        out = self._execute(RevParseCurrentBranchRequest())
        _check_transport_health("current_branch", out)
        if out.returncode != 0:
            raise GitError(
                GitErrorKind.EXIT_ERROR,
                "current_branch",
                (out.stderr or out.stdout).strip() or f"exit {out.returncode}",
                returncode=out.returncode,
            )
        return out.stdout.strip()

    def rev_parse(self, rev: Revision) -> str:
        out = _require_ok("rev_parse", self._execute(RevParseRequest(rev=rev)))
        value = next((ln.strip() for ln in out.stdout.splitlines() if ln.strip()), "")
        if not value:
            raise GitError(
                GitErrorKind.MALFORMED_OUTPUT,
                "rev_parse",
                f"empty rev-parse output for {rev.value!r}",
            )
        return value

    def resolve_commit(self, rev: Revision) -> CommitId:
        out = _require_ok(
            "verify_commit",
            self._execute(RevParseVerifyCommitRequest(rev=rev, quiet=False)),
        )
        return _decode_commit_id("verify_commit", out.stdout)

    def rev_parse_verify(self, rev: Revision) -> str:
        out = _require_ok(
            "rev_parse_verify",
            self._execute(RevParseVerifyRequest(rev=rev)),
        )
        value = out.stdout.strip()
        if not value:
            raise GitError(
                GitErrorKind.MALFORMED_OUTPUT,
                "rev_parse_verify",
                f"empty rev-parse --verify output for {rev.value!r}",
            )
        return value

    def verify_commit_exists(self, rev: Revision) -> bool:
        out = self._execute(RevParseVerifyCommitRequest(rev=rev, quiet=True))
        _check_transport_health("verify_commit", out)
        return out.returncode == 0

    def commit_object_exists(self, rev: Revision) -> bool:
        out = self._execute(CatFileCommitExistsRequest(rev=rev))
        _check_transport_health("cat_file_commit_exists", out)
        return out.returncode == 0

    def symbolic_ref(self, rev: Revision) -> str | None:
        out = self._execute(SymbolicRefRequest(rev=rev))
        _check_transport_health("symbolic_ref", out)
        if out.returncode == 0:
            trimmed = out.stdout.strip()
            if not trimmed:
                raise GitError(
                    GitErrorKind.MALFORMED_OUTPUT,
                    "symbolic_ref",
                    "empty symbolic-ref output",
                )
            return trimmed
        if out.returncode == 1:
            return None
        raise GitError(
            GitErrorKind.EXIT_ERROR,
            "symbolic_ref",
            (out.stderr or out.stdout).strip() or f"exit {out.returncode}",
            returncode=out.returncode,
        )

    def head_state(self) -> HeadState:
        ref = self.symbolic_ref(Revision("HEAD"))
        return HeadState.ATTACHED if ref is not None else HeadState.DETACHED

    def merge_base(self, left: Revision, right: Revision | None = None) -> CommitId:
        rhs = right or Revision("HEAD")
        out = _require_ok(
            "merge_base", self._execute(MergeBaseRequest(left=left, right=rhs))
        )
        return _decode_commit_id("merge_base", out.stdout)

    def is_ancestor(self, ancestor: Revision, descendant: Revision) -> bool:
        out = self._execute(IsAncestorRequest(ancestor=ancestor, descendant=descendant))
        _check_transport_health("is_ancestor", out)
        if out.returncode == 0:
            return True
        if out.returncode == 1:
            return False
        raise GitError(
            GitErrorKind.EXIT_ERROR,
            "is_ancestor",
            (out.stderr or out.stdout).strip() or f"exit {out.returncode}",
            returncode=out.returncode,
        )

    def show_text(self, rev: Revision, path: RepoRelPath) -> str | None:
        out = self._execute(ShowBlobRequest(rev=rev, path=path, binary=False))
        _check_transport_health("show_blob", out)
        if out.returncode != 0:
            return None
        return out.stdout

    def show_bytes(self, rev: Revision, path: RepoRelPath) -> bytes | None:
        out = self._execute(ShowBlobRequest(rev=rev, path=path, binary=True))
        _check_transport_health("show_blob", out)
        if out.returncode != 0:
            return None
        return out.stdout_bytes

    def commit_metadata(self, rev: Revision) -> CommitMetadata:
        out = _require_ok(
            "commit_metadata", self._execute(CommitMetadataRequest(rev=rev))
        )
        return parse_commit_metadata(out.stdout)

    def commit_message(self, rev: Revision) -> str:
        out = _require_ok(
            "commit_message", self._execute(CommitMessageRequest(rev=rev))
        )
        return out.stdout

    def worktree_state(self) -> WorktreeState:
        out = _require_ok("worktree_status", self._execute(WorktreeStatusRequest()))
        return WorktreeState.CLEAN if not out.stdout.strip() else WorktreeState.DIRTY

    def status_porcelain_paths(self) -> tuple[str, ...]:
        out = _require_ok("worktree_status", self._execute(WorktreeStatusRequest()))
        paths: list[str] = []
        for line in out.stdout.splitlines():
            if len(line) > 3:
                paths.append(line[3:].strip())
        return tuple(paths)

    def diff_paths(
        self,
        base: Revision,
        target: DiffTarget | None = None,
        *,
        triple_dot: bool = False,
        nul_terminated: bool = True,
        no_renames: bool = True,
        diff_filter: DiffFilter = DiffFilter.ALL,
    ) -> tuple[str, ...]:
        out = _require_ok(
            "diff_names",
            self._execute(
                DiffNamesRequest(
                    base=base,
                    target=target or DiffHead(),
                    triple_dot=triple_dot,
                    nul_terminated=nul_terminated,
                    no_renames=no_renames,
                    diff_filter=diff_filter,
                )
            ),
        )
        if nul_terminated:
            return _decode_nul_paths(out.stdout)
        return tuple(ln for ln in out.stdout.splitlines() if ln.strip())

    def diff_name_status(
        self,
        base: Revision,
        target: DiffTarget | None = None,
        *,
        detect_renames: bool = True,
        diff_filter: DiffFilter = DiffFilter.ADDED_MODIFIED_RENAMED,
    ) -> tuple[ChangedFileStatus, ...]:
        out = _require_ok(
            "diff_name_status",
            self._execute(
                DiffNameStatusRequest(
                    base=base,
                    target=target or DiffHead(),
                    detect_renames=detect_renames,
                    diff_filter=diff_filter,
                )
            ),
        )
        return parse_name_status_lines(out.stdout)

    def ls_files(
        self,
        scope: LsFilesScope = LsFilesScope.TRACKED,
        *,
        nul_terminated: bool = True,
        pathspec: RepoRelPath | None = None,
    ) -> tuple[str, ...]:
        out = _require_ok(
            "ls_files",
            self._execute(
                LsFilesRequest(
                    scope=scope,
                    nul_terminated=nul_terminated,
                    pathspec=pathspec,
                )
            ),
        )
        if nul_terminated:
            return _decode_nul_paths(out.stdout)
        return tuple(ln for ln in out.stdout.splitlines() if ln.strip())

    def ls_tree_recursive(self, rev: Revision) -> tuple[TreeEntry, ...]:
        out = _require_ok("ls_tree", self._execute(LsTreeRecursiveRequest(rev=rev)))
        entries: list[TreeEntry] = []
        for line in out.stdout.splitlines():
            if "\t" not in line:
                continue
            meta, path = line.split("\t", 1)
            parts = meta.split()
            if len(parts) < 3:
                continue
            entries.append(
                TreeEntry(
                    filemode=parts[0],
                    blob_sha=_decode_commit_id("ls_tree", parts[2]),
                    path=path,
                )
            )
        return tuple(sorted(entries, key=lambda item: item.path))

    def grep_matching_paths(
        self, pattern: str, rev: Revision, pathspec: PathGlob
    ) -> tuple[str, ...]:
        out = self._execute(
            GrepFilesWithMatchesRequest(pattern=pattern, rev=rev, pathspec=pathspec)
        )
        _check_transport_health("grep_files", out)
        if out.returncode == 1 or not out.stdout_bytes:
            return ()
        if out.returncode != 0:
            raise GitError(
                GitErrorKind.EXIT_ERROR,
                "grep_files",
                out.stderr.strip() or f"exit {out.returncode}",
                returncode=out.returncode,
            )
        prefix = f"{rev.value}:".encode()
        matched: list[str] = []
        for item in out.stdout_bytes.split(b"\x00"):
            if not item:
                continue
            rel = item[len(prefix) :] if item.startswith(prefix) else item
            matched.append(rel.decode("utf-8", errors="replace"))
        return tuple(matched)

    def cat_file_batch(self, oids: tuple[CommitId, ...]) -> bytes:
        if not oids:
            return b""
        out = _require_ok(
            "cat_file_batch", self._execute(CatFileBatchRequest(oids=oids))
        )
        return out.stdout_bytes

    def archive_tar_bytes(self, rev: Revision) -> bytes:
        out = _require_ok("archive_tar", self._execute(ArchiveTarRequest(rev=rev)))
        return out.stdout_bytes

    def log_timestamps_authors_raw(self, ref: Revision, *, limit: int) -> ProcessOutput:
        return self._execute(LogTimestampsAuthorsRequest(ref=ref, limit=limit))

    def has_staged_changes(self) -> bool:
        out = self._execute(DiffCachedQuietRequest())
        _check_transport_health("diff_cached_quiet", out)
        if out.returncode == 0:
            return False
        if out.returncode == 1:
            return True
        raise GitError(
            GitErrorKind.EXIT_ERROR,
            "diff_cached_quiet",
            (out.stderr or out.stdout).strip() or f"exit {out.returncode}",
            returncode=out.returncode,
        )


class GitRemoteClient(_GitClientBase):
    """Explicit remote-access Git client separated from local read-only probes."""

    def __init__(
        self,
        root: Path,
        options: GitOptions | None = None,
        *,
        transport: CommandTransport = default_transport,
    ) -> None:
        resolved_opts = options or GitOptions(
            locks=OptionalLocks.GIT_DEFAULT,
            deadline=ProbeDeadline.REMOTE,
        )
        super().__init__(root, resolved_opts, transport=transport)

    def ls_remote_tag(self, remote: RemoteName, tag: TagName) -> CommitId | None:
        out = _require_ok(
            "ls_remote_tag",
            self._execute(LsRemoteTagRequest(remote=remote, tag=tag)),
        )
        return parse_ls_remote_tag(out.stdout)

    def ls_remote_ref_exists(
        self,
        remote: RemoteName,
        ref: RefSpec,
        *,
        tags_only: bool = False,
    ) -> bool:
        out = self._execute(
            LsRemoteRefRequest(
                remote=remote, ref=ref, tags_only=tags_only, exit_code=True
            )
        )
        _check_transport_health("ls_remote_ref", out)
        return out.returncode == 0

    def ls_remote_ref_lines(
        self,
        remote: RemoteName,
        ref: RefSpec,
        *,
        include_peeled: bool = True,
    ) -> tuple[str, ...]:
        out = _require_ok(
            "ls_remote_ref",
            self._execute(
                LsRemoteRefRequest(
                    remote=remote,
                    ref=ref,
                    tags_only=False,
                    exit_code=True,
                    include_peeled=include_peeled,
                )
            ),
        )
        return tuple(ln for ln in out.stdout.splitlines() if ln.strip())

    def fetch_ref(
        self,
        remote: RemoteName,
        ref: RefSpec,
        *,
        no_tags: bool = True,
        quiet: bool = True,
        depth: int | None = None,
        filter_blob_none: bool = False,
        end_of_options: bool = False,
    ) -> ProcessOutput:
        out = self._execute(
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
        _check_transport_health("fetch_ref", out)
        return out

    def push_ref(
        self,
        remote: RemoteName,
        refspec: RefSpec,
        *,
        force_with_lease: bool = True,
    ) -> None:
        _require_ok(
            "push_ref",
            self._execute(
                PushRefRequest(
                    remote=remote,
                    refspec=refspec,
                    force_with_lease=force_with_lease,
                )
            ),
        )


class GitMutationClient(_GitClientBase):
    """Explicit mutating local Git client separated from read-only probes."""

    def amend_commit_message(self, message: str) -> None:
        _require_ok(
            "amend_commit_message",
            self._execute(AmendCommitMessageRequest(message=message)),
        )

    def restore_paths(
        self, paths: Sequence[RepoRelPath], *, check: bool = True
    ) -> ProcessOutput:
        out = self._execute(RestorePathsRequest(paths=tuple(paths)))
        if check:
            return _require_ok("restore_paths", out)
        _check_transport_health("restore_paths", out)
        return out

    def checkout_branch(self, branch: RefSpec, *, force_create: bool = True) -> None:
        _require_ok(
            "checkout_branch",
            self._execute(
                CheckoutBranchRequest(branch=branch, force_create=force_create)
            ),
        )

    def stage_paths(self, paths: Sequence[RepoRelPath]) -> None:
        _require_ok(
            "stage_paths",
            self._execute(StagePathsRequest(paths=tuple(paths))),
        )

    def create_commit(self, message: str) -> None:
        _require_ok(
            "create_commit",
            self._execute(CreateCommitRequest(message=message)),
        )

    def set_config(self, key: GitConfigKey, value: str) -> None:
        _require_ok(
            "set_config",
            self._execute(SetConfigRequest(key=key, value=value)),
        )


__all__ = [
    "ChangedFileStatus",
    "CommitId",
    "CommitMetadata",
    "DiffFilter",
    "DiffHead",
    "DiffRevision",
    "DiffStatusKind",
    "DiffTarget",
    "DiffWorktree",
    "GitClient",
    "GitConfigKey",
    "GitError",
    "GitErrorKind",
    "GitManifest",
    "GitMutationClient",
    "GitOptions",
    "GitRemoteClient",
    "HeadState",
    "LsFilesScope",
    "OptionalLocks",
    "PathGlob",
    "ProbeDeadline",
    "RefSpec",
    "RemoteName",
    "RepoRelPath",
    "RepositoryTrust",
    "Revision",
    "TagName",
    "TreeEntry",
    "WorktreeState",
    "parse_commit_metadata",
    "parse_ls_remote_tag",
    "parse_name_status_lines",
]
