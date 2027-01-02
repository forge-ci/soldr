"""Pure domain types, request records, and decoders for async Git tools (soldr#5723, #5548).

Contains zero subprocess calls and zero filesystem I/O. Shared by
``async_git_manifest.py``, ``async_git.py``, and ``async_github*.py``.
"""

# pyright: strict, reportUnnecessaryComparison=error, reportUnnecessaryContains=error, reportMatchNotExhaustive=error

from __future__ import annotations

import re
from dataclasses import dataclass, field
from enum import Enum
from pathlib import Path
from urllib.parse import urlsplit

from ._async_transport import (
    CancellationToken,
    OutputLimits,
    PartialOutputStatus,
    redact_sensitive,
)

_HEX_OID_RE = re.compile(r"^[0-9a-fA-F]{40}(?:[0-9a-fA-F]{24})?$")
_CONTROL_WS_RE = re.compile(r"[\x00-\x1f\x7f\s]")
_NUL_NL_RE = re.compile(r"[\x00\r\n]")


def _validate_clean_remote_url(url: str) -> str:
    """Reject empty, option-like, or credential-bearing remote URLs."""
    cleaned = url.strip()
    if not cleaned or cleaned.startswith("-"):
        raise ValueError(f"invalid Git remote URL: {url!r}")
    if any(ord(ch) < 32 or ord(ch) == 127 for ch in cleaned):
        raise ValueError("Git remote URL must not contain control characters")
    parsed = urlsplit(cleaned)
    if parsed.username is not None or parsed.password is not None:
        raise ValueError(
            "Git remote URL must not embed credentials; pass auth via GIT_CONFIG_GLOBAL"
        )
    return cleaned


def _validate_fs_path(path: Path, label: str) -> None:
    raw = str(path)
    if not raw or raw.startswith("-") or _NUL_NL_RE.search(raw):
        raise ValueError(f"invalid {label}: {path!r}")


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


class AsyncGitErrorKind(Enum):
    """Typed failure classification for async Git operations."""

    INVALID_INPUT = "invalid-input"
    UNAVAILABLE = "unavailable"
    TIMEOUT = "timeout"
    CANCELLED = "cancelled"
    OUTPUT_LIMIT = "output-limit"
    EXIT_ERROR = "exit-error"
    MALFORMED_OUTPUT = "malformed-output"
    NOT_FOUND = "not-found"


# pyrighter: edge
def _git_error_kind_wire(kind: AsyncGitErrorKind) -> str:
    return kind.value


class AsyncGitError(Exception):
    """Structured, redacted error raised by async Git clients."""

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
        super().__init__(
            f"git {operation} failed ({_git_error_kind_wire(self.kind)}: {self.detail})"
        )


@dataclass(frozen=True)
class _CommitIdFields:
    """Generated ``__init__`` for `CommitId`; it stores whatever it is given."""

    value: str


@dataclass(frozen=True, init=False)
class CommitId(_CommitIdFields):
    """Validated 40- or 64-character lowercase Git object ID.

    The constructor normalizes before calling the generated base ``__init__``:
    a frozen dataclass cannot assign its own field after construction.
    """

    def __init__(self, value: str) -> None:
        raw = value.strip()
        if not _HEX_OID_RE.fullmatch(raw):
            raise ValueError(f"invalid Git object ID: {value!r}")
        super().__init__(raw.lower())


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
    """Validated Git branch or ref name for fetch/push operations."""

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
class _CloneUrlFields:
    """Generated ``__init__`` for `CloneUrl`; it stores whatever it is given."""

    value: str


@dataclass(frozen=True, init=False)
class CloneUrl(_CloneUrlFields):
    """Validated Git clone source URL or local repository path without credentials.

    The constructor strips the URL before the generated base ``__init__`` stores it.
    """

    def __init__(self, value: str) -> None:
        super().__init__(_validate_clean_remote_url(value))


@dataclass(frozen=True)
class AsyncGitOptions:
    """Immutable options for async Git clients / ``AsyncGitManifest``."""

    trust: RepositoryTrust = RepositoryTrust.GIT_DEFAULT
    locks: OptionalLocks = OptionalLocks.DISABLED
    deadline: ProbeDeadline = ProbeDeadline.STANDARD
    program: str = "git"
    pass_dash_c: bool = False
    output_limits: OutputLimits = field(default_factory=OutputLimits)
    cancellation: CancellationToken | None = None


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


@dataclass(frozen=True)
class DiffCommit:
    """Diff target referencing an explicit commit OID."""

    commit: CommitId


DiffTarget = DiffHead | DiffWorktree | DiffRevision
AsyncDiffTarget = DiffHead | DiffWorktree | DiffCommit | DiffRevision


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


# --- Request records ---


@dataclass(frozen=True)
class WorktreeStateRequest:
    """Query ``git status --porcelain``."""


WorktreeStatusRequest = WorktreeStateRequest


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
class MergeBaseRequest:
    """Compute merge base of two revisions."""

    left: CommitId | Revision
    right: CommitId | Revision


@dataclass(frozen=True)
class IsAncestorRequest:
    """Check whether ``ancestor`` is an ancestor of ``descendant``."""

    ancestor: CommitId | Revision
    descendant: CommitId | Revision


@dataclass(frozen=True)
class ShowBlobRequest:
    """Read a file blob at ``rev:path``."""

    rev: Revision
    path: RepoRelPath
    binary: bool = False


@dataclass(frozen=True)
class CommitMetadataRequest:
    """Fetch ``%T%n%P%n%B`` metadata for a commit OID or revision."""

    commit: CommitId | Revision


@dataclass(frozen=True)
class CommitMessageRequest:
    """Read raw commit message body for ``rev``."""

    rev: Revision


@dataclass(frozen=True)
class ChangedPathsRequest:
    """List changed paths between ``base`` and ``target`` with ``-z --no-renames``."""

    base: CommitId | Revision
    target: AsyncDiffTarget
    triple_dot: bool = False
    diff_filter: DiffFilter = DiffFilter.ALL


@dataclass(frozen=True)
class DiffNamesRequest:
    """List changed paths between ``base`` and ``target``."""

    base: CommitId | Revision
    target: AsyncDiffTarget
    triple_dot: bool = False
    nul_terminated: bool = True
    no_renames: bool = True
    diff_filter: DiffFilter = DiffFilter.ALL


@dataclass(frozen=True)
class DiffNameStatusRequest:
    """List changed paths with status codes (including rename source paths)."""

    base: CommitId | Revision
    target: AsyncDiffTarget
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
class CatFileBatchCheckObjectsRequest:
    """Check object presence via ``git [--no-lazy-fetch] cat-file --batch-check``."""

    oids: tuple[CommitId, ...]
    no_lazy_fetch: bool = True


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
class FetchOidsStdinRequest:
    """Batch-fetch missing blob OIDs over stdin in one promisor pack."""

    remote: RemoteName
    oids: tuple[CommitId, ...]


@dataclass(frozen=True)
class CloneRequest:
    """Clone ``source`` into ``dest`` via ``git clone`` without embedded credentials."""

    source: CloneUrl
    dest: Path
    branch: RefSpec | None = None
    depth: int | None = None
    quiet: bool = False
    git_config_global: Path | None = None

    def __post_init__(self) -> None:
        _validate_fs_path(self.dest, "clone destination")
        if self.depth is not None and (isinstance(self.depth, bool) or self.depth <= 0):
            raise ValueError(f"clone depth must be positive, got {self.depth!r}")


@dataclass(frozen=True)
class RemoteGetUrlRequest:
    """Read a remote URL via ``git remote get-url <remote>``."""

    remote: RemoteName


@dataclass(frozen=True)
class _RemoteAddFields:
    """Generated ``__init__`` for `RemoteAddRequest`; it stores whatever it is given."""

    remote: RemoteName
    url: str


@dataclass(frozen=True, init=False)
class RemoteAddRequest(_RemoteAddFields):
    """Register a clean remote URL via ``git remote add <remote> <url>``.

    The constructor strips the URL before the generated base ``__init__`` stores it.
    """

    def __init__(self, remote: RemoteName, url: str) -> None:
        super().__init__(remote, _validate_clean_remote_url(url))


@dataclass(frozen=True)
class PushRefRequest:
    """Push a refspec to a remote with optional ``--force-with-lease``."""

    remote: RemoteName
    refspec: RefSpec
    force_with_lease: bool = True


@dataclass(frozen=True)
class PushBranchRequest:
    """Push a branch to a remote, with optional ephemeral ``GIT_CONFIG_GLOBAL`` auth."""

    remote: RemoteName
    branch: RefSpec
    force: bool = False
    git_config_global: Path | None = None


@dataclass(frozen=True)
class AmendCommitMessageRequest:
    """Amend HEAD commit message via stdin without altering the tree."""

    message: str


@dataclass(frozen=True)
class RestorePathsRequest:
    """Restore working-tree files from index via ``git restore -- <paths...>``."""

    paths: tuple[RepoRelPath, ...]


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


@dataclass(frozen=True)
class InitRepoRequest:
    """Initialize a fresh Git repository in ``root``."""


@dataclass(frozen=True)
class CheckoutBranchRequest:
    """Create or reset a local branch via ``git checkout -b/-B <branch>``."""

    branch: RefSpec
    force_create: bool = True


@dataclass(frozen=True)
class StagePathsRequest:
    """Stage repository paths via ``git add -- <paths...>``."""

    paths: tuple[RepoRelPath, ...]


@dataclass(frozen=True)
class StageAllRequest:
    """Stage all working-tree changes via ``git add -A``."""


@dataclass(frozen=True)
class CreateCommitRequest:
    """Create a commit with ``git commit -m <message>``."""

    message: str


@dataclass(frozen=True)
class SetConfigRequest:
    """Set a repository-local Git config key."""

    key: GitConfigKey
    value: str
    local: bool = True


# --- Pure output decoders ---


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


def decode_commit_id(operation: str, raw: str) -> CommitId:
    """Parse a Git commit/object OID or raise ``AsyncGitError(MALFORMED_OUTPUT)``."""
    try:
        return CommitId(raw.strip())
    except ValueError as exc:
        raise AsyncGitError(
            AsyncGitErrorKind.MALFORMED_OUTPUT,
            operation,
            f"expected commit OID, got {raw.strip()!r}",
        ) from exc


def parse_commit_metadata(raw: str) -> CommitMetadata:
    """Decode ``%T%n%P%n%B`` output into a validated ``CommitMetadata``."""
    parts = raw.split("\n", 2)
    if len(parts) < 3:
        raise AsyncGitError(
            AsyncGitErrorKind.MALFORMED_OUTPUT,
            "commit_metadata",
            "missing tree/parents/body sections",
        )
    tree = decode_commit_id("commit_metadata", parts[0])
    parents = tuple(
        decode_commit_id("commit_metadata", token)
        for token in parts[1].strip().split()
        if token
    )
    return CommitMetadata(tree=tree, parents=parents, message=parts[2])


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
    return decode_commit_id("ls_remote_tag", chosen[0])


__all__ = [
    "AmendCommitMessageRequest",
    "ArchiveTarRequest",
    "AsyncDiffTarget",
    "AsyncGitError",
    "AsyncGitErrorKind",
    "AsyncGitOptions",
    "CatFileBatchCheckObjectsRequest",
    "CatFileBatchRequest",
    "CatFileCommitExistsRequest",
    "ChangedFileStatus",
    "ChangedPathsRequest",
    "CheckoutBranchRequest",
    "CloneRequest",
    "CloneUrl",
    "CommitId",
    "CommitMessageRequest",
    "CommitMetadata",
    "CommitMetadataRequest",
    "CreateCommitRequest",
    "DiffCachedQuietRequest",
    "DiffCommit",
    "DiffFilter",
    "DiffHead",
    "DiffNameStatusRequest",
    "DiffNamesRequest",
    "DiffRevision",
    "DiffStatusKind",
    "DiffTarget",
    "DiffWorktree",
    "FetchOidsStdinRequest",
    "FetchRefRequest",
    "GitConfigKey",
    "GrepFilesWithMatchesRequest",
    "HeadState",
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
    "TreeEntry",
    "WorktreeAddRequest",
    "WorktreeRemoveRequest",
    "WorktreeState",
    "WorktreeStateRequest",
    "WorktreeStatusRequest",
    "decode_commit_id",
    "parse_commit_metadata",
    "parse_ls_remote_tag",
    "parse_name_status_lines",
]
