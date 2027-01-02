"""Pure domain types, request records, and error taxonomy for async GitHub CLI tools (soldr#5723, #5659).

Contains zero subprocess calls and zero filesystem I/O. Shared by
``async_github_manifest.py``, ``async_github_parsers.py``, and ``async_github.py``.
"""

# pyright: strict, reportUnnecessaryComparison=error, reportUnnecessaryContains=error, reportMatchNotExhaustive=error

from __future__ import annotations

import re
from dataclasses import dataclass, field
from enum import Enum
from pathlib import Path

from ._async_transport import (
    CancellationToken,
    OutputLimits,
    PartialOutputStatus,
    redact_sensitive,
)
from .async_git_types import CommitId, RepoRelPath, TagName

_OWNER_OR_REPO_RE = re.compile(r"^[A-Za-z0-9][A-Za-z0-9._-]*$")
_WORKFLOW_FILE_RE = re.compile(r"^[A-Za-z0-9._-]+\.ya?ml$")
_CONTROL_WS_RE = re.compile(r"[\x00-\x1f\x7f\s]")
_INPUT_KEY_RE = re.compile(r"^[A-Za-z_][A-Za-z0-9_-]*$")
_CACHE_ID_RE = re.compile(r"^[1-9][0-9]*$")


class AsyncGitHubErrorKind(Enum):
    """Typed failure classification for async GitHub CLI operations."""

    INVALID_INPUT = "invalid-input"
    UNAVAILABLE = "unavailable"
    TIMEOUT = "timeout"
    CANCELLED = "cancelled"
    OUTPUT_LIMIT = "output-limit"
    ACCESS_DENIED = "access-denied"
    NOT_FOUND = "not-found"
    EXIT_ERROR = "exit-error"
    MALFORMED_RESPONSE = "malformed-response"
    PAGINATION_ERROR = "pagination-error"


# pyrighter: edge
def _github_error_kind_wire(kind: AsyncGitHubErrorKind) -> str:
    return kind.value


class AsyncGitHubError(Exception):
    """Structured, redacted error raised by async GitHub CLI clients."""

    def __init__(
        self,
        kind: AsyncGitHubErrorKind,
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
            f"gh {operation} failed ({_github_error_kind_wire(self.kind)}: {self.detail})"
        )


class WorkflowEventFilter(Enum):
    """GitHub Actions workflow event names."""

    PUSH = "push"
    PULL_REQUEST = "pull_request"
    WORKFLOW_DISPATCH = "workflow_dispatch"
    MERGE_GROUP = "merge_group"
    WORKFLOW_RUN = "workflow_run"
    SCHEDULE = "schedule"


class IssueStateFilter(Enum):
    """GitHub issue state filter for ``gh issue list``."""

    OPEN = "open"
    CLOSED = "closed"
    ALL = "all"


class ReleaseJsonField(Enum):
    """Supported ``gh release view --json`` field names."""

    ASSETS = "assets"
    IS_DRAFT = "isDraft"
    TAG_NAME = "tagName"
    URL = "url"


class RunStatus(Enum):
    """GitHub Actions run or job lifecycle state."""

    QUEUED = "queued"
    IN_PROGRESS = "in_progress"
    COMPLETED = "completed"
    WAITING = "waiting"
    PENDING = "pending"
    OTHER = "other"


class RunConclusion(Enum):
    """GitHub Actions run or job conclusion."""

    EMPTY = ""
    SUCCESS = "success"
    FAILURE = "failure"
    CANCELLED = "cancelled"
    TIMED_OUT = "timed_out"
    STARTUP_FAILURE = "startup_failure"
    ACTION_REQUIRED = "action_required"
    SKIPPED = "skipped"
    NEUTRAL = "neutral"
    STALE = "stale"
    OTHER = "other"


@dataclass(frozen=True)
class RepoSlug:
    """Validated ``owner/name`` GitHub repository slug."""

    owner: str
    name: str

    def __post_init__(self) -> None:
        if not _OWNER_OR_REPO_RE.fullmatch(self.owner):
            raise ValueError(f"invalid GitHub owner: {self.owner!r}")
        if not _OWNER_OR_REPO_RE.fullmatch(self.name):
            raise ValueError(f"invalid GitHub repository name: {self.name!r}")

    @classmethod
    def parse(cls, raw: str) -> RepoSlug:
        parts = raw.strip().split("/")
        if len(parts) != 2:
            raise ValueError(f"expected OWNER/REPO slug, got {raw!r}")
        return cls(owner=parts[0], name=parts[1])

    def full_name(self) -> str:
        return f"{self.owner}/{self.name}"


@dataclass(frozen=True)
class WorkflowFile:
    """Validated GitHub Actions workflow filename (e.g. ``ci.yml``)."""

    value: str

    def __post_init__(self) -> None:
        if not _WORKFLOW_FILE_RE.fullmatch(self.value):
            raise ValueError(f"invalid workflow filename: {self.value!r}")


@dataclass(frozen=True)
class RunId:
    """Validated positive GitHub Actions workflow run ID."""

    value: int

    def __post_init__(self) -> None:
        if isinstance(self.value, bool) or self.value <= 0:
            raise ValueError(f"run ID must be a positive integer, got {self.value!r}")


@dataclass(frozen=True)
class CheckRunId:
    """Validated positive GitHub Check Run ID."""

    value: int

    def __post_init__(self) -> None:
        if isinstance(self.value, bool) or self.value <= 0:
            raise ValueError(
                f"check run ID must be a positive integer, got {self.value!r}"
            )


@dataclass(frozen=True)
class RunAttempt:
    """Validated positive GitHub Actions workflow run attempt number."""

    value: int

    def __post_init__(self) -> None:
        if isinstance(self.value, bool) or self.value <= 0:
            raise ValueError(
                f"run attempt must be a positive integer, got {self.value!r}"
            )


@dataclass(frozen=True)
class IssueNumber:
    """Validated positive GitHub issue or PR number."""

    value: int

    def __post_init__(self) -> None:
        if isinstance(self.value, bool) or self.value <= 0:
            raise ValueError(
                f"issue number must be a positive integer, got {self.value!r}"
            )


@dataclass(frozen=True)
class GitRef:
    """Validated branch or ref name passed to GitHub workflow dispatch / API."""

    value: str

    def __post_init__(self) -> None:
        if (
            not self.value
            or self.value.startswith("-")
            or _CONTROL_WS_RE.search(self.value)
            or ".." in self.value
            or any(ch in self.value for ch in ("?", "#", "&", "\\"))
        ):
            raise ValueError(f"invalid GitHub ref: {self.value!r}")


@dataclass(frozen=True)
class WorkflowInput:
    """Validated ``key=value`` input passed to ``gh workflow run``."""

    key: str
    value: str

    def __post_init__(self) -> None:
        if not _INPUT_KEY_RE.fullmatch(self.key):
            raise ValueError(f"invalid workflow input key: {self.key!r}")


@dataclass(frozen=True)
class _CacheIdFields:
    """Generated ``__init__`` for `CacheId`; it stores whatever it is given."""

    value: str


@dataclass(frozen=True, init=False)
class CacheId(_CacheIdFields):
    """Validated positive GitHub Actions cache entry ID.

    The constructor strips the ID before the generated base ``__init__`` stores it.
    """

    def __init__(self, value: str) -> None:
        raw = value.strip()
        if not _CACHE_ID_RE.fullmatch(raw):
            raise ValueError(f"invalid GitHub Actions cache ID: {value!r}")
        super().__init__(raw)


@dataclass(frozen=True)
class AssetPattern:
    """Validated glob pattern passed to ``gh release download --pattern``."""

    value: str

    def __post_init__(self) -> None:
        if (
            not self.value
            or self.value.startswith("-")
            or _CONTROL_WS_RE.search(self.value)
        ):
            raise ValueError(f"invalid release asset pattern: {self.value!r}")


@dataclass(frozen=True)
class ArtifactId:
    """Validated GitHub Actions artifact ID (positive decimal integer)."""

    value: str

    def __post_init__(self) -> None:
        if not self.value.isdigit() or int(self.value) <= 0:
            raise ValueError(f"invalid artifact ID: {self.value!r}")


@dataclass(frozen=True)
class PrSelector:
    """Validated PR number, branch name, or URL accepted by ``gh pr``."""

    value: str

    def __post_init__(self) -> None:
        if (
            not self.value
            or self.value.startswith("-")
            or _CONTROL_WS_RE.search(self.value)
        ):
            raise ValueError(f"invalid PR selector: {self.value!r}")


@dataclass(frozen=True)
class UploadDeadline:
    """Time limit for one call that uploads files, from their total size.

    Release run 53209297544 sent 1 GB under the 30 s limit of a short API call.
    """

    floor_secs: float = 300.0
    cap_secs: float = 1200.0
    slowest_bytes_per_sec: int = 1024 * 1024

    def __post_init__(self) -> None:
        if not 0 < self.floor_secs <= self.cap_secs:
            raise ValueError(
                f"need 0 < floor_secs <= cap_secs, got {self.floor_secs!r} "
                f"and {self.cap_secs!r}"
            )
        if self.slowest_bytes_per_sec <= 0:
            raise ValueError("slowest_bytes_per_sec must be positive")

    def for_bytes(self, total: int) -> float:
        needed = total / self.slowest_bytes_per_sec
        return min(self.cap_secs, max(self.floor_secs, needed))


@dataclass(frozen=True)
class AsyncGhOptions:
    """Immutable options for async GitHub CLI clients (repo optional for PR ops)."""

    repo: RepoSlug | None = None
    deadline_secs: float = 30.0
    upload_deadline: UploadDeadline = field(default_factory=UploadDeadline)
    program: str = "gh"
    output_limits: OutputLimits = field(default_factory=OutputLimits)
    cancellation: CancellationToken | None = None

    def __post_init__(self) -> None:
        if self.deadline_secs <= 0:
            raise ValueError(
                f"deadline_secs must be positive, got {self.deadline_secs!r}"
            )
        if not self.program or not self.program.strip():
            raise ValueError(f"program must be non-empty, got {self.program!r}")


# --- Decoded response records ---


@dataclass(frozen=True)
class WorkflowRunSummary:
    """Typed summary from ``gh run list --json``."""

    run_id: int
    status: RunStatus
    conclusion: RunConclusion
    display_title: str = ""
    created_at: str = ""


@dataclass(frozen=True)
class JobRecord:
    """Typed job record from ``gh run view --json jobs`` or REST attempts/jobs."""

    name: str
    status: RunStatus
    conclusion: RunConclusion
    job_id: int | None = None
    started_at: str | None = None
    completed_at: str | None = None
    labels: tuple[str, ...] = ()


@dataclass(frozen=True)
class IssueSummary:
    """Typed issue entry from ``gh issue list --json``."""

    number: int
    title: str
    html_url: str = ""


@dataclass(frozen=True)
class ActionRunRecord:
    """Typed workflow run from GitHub Actions REST API."""

    run_id: int
    workflow_id: int | None
    name: str
    display_title: str
    event: str
    path: str
    head_sha: str
    status: RunStatus
    conclusion: RunConclusion
    html_url: str
    created_at: str
    run_attempt: int


@dataclass(frozen=True)
class MutationOutcome:
    """Typed non-raising outcome for idempotent release mutations."""

    ok: bool
    returncode: int
    stdout: str
    stderr: str


@dataclass(frozen=True)
class ReleaseAssetRecord:
    """Typed asset entry returned by ``gh release view --json assets``.

    ``complete`` is false while GitHub still waits for the file's content, which
    is how an interrupted upload stays behind. ``sha256`` is empty if GitHub
    reports no digest.
    """

    name: str
    size: int
    sha256: str = ""
    complete: bool = False


@dataclass(frozen=True)
class ReleaseViewRecord:
    """Typed release metadata returned by ``gh release view --json``."""

    is_draft: bool
    assets: tuple[ReleaseAssetRecord, ...]
    tag_name: str = ""
    url: str = ""


@dataclass(frozen=True)
class ReleaseSummaryRecord:
    """Typed release summary line from paginated releases NDJSON."""

    tag_name: str
    prerelease: bool
    created_at: str


@dataclass(frozen=True)
class CacheEntryRecord:
    """Typed GitHub Actions cache entry from ``gh cache list --json``."""

    cache_id: str
    key: str
    ref: str
    size_in_bytes: int
    created_at: str
    last_accessed_at: str


@dataclass(frozen=True)
class TagRefProbe:
    """Typed probe result distinguishing existing tag, HTTP 404, and hard error."""

    exists: bool
    not_found: bool
    returncode: int
    stdout: str
    stderr: str


@dataclass(frozen=True)
class PrCheckRecord:
    """Named PR check status returned by ``gh pr checks --json``."""

    name: str
    bucket: str
    link: str


@dataclass(frozen=True)
class CommitRunRecord:
    """Workflow run record returned by ``gh run list --commit``."""

    run_id: RunId
    status: RunStatus
    name: str


# --- Read-only request records ---


@dataclass(frozen=True)
class ListWorkflowRunsRequest:
    """List workflow runs via ``gh run list``."""

    workflow: WorkflowFile
    event: WorkflowEventFilter | None = None
    limit: int = 50


@dataclass(frozen=True)
class ViewRunJobsRequest:
    """Inspect jobs for one workflow run via ``gh run view --json jobs``."""

    run_id: RunId


@dataclass(frozen=True)
class ApiGetRunRequest:
    """GET ``repos/<repo>/actions/runs/<run_id>``."""

    run_id: RunId


@dataclass(frozen=True)
class ApiListRepoRunsRequest:
    """GET ``repos/<repo>/actions/runs`` with typed pagination and filters."""

    head_sha: str | None = None
    event: WorkflowEventFilter | None = None
    created: str | None = None
    per_page: int = 100
    page: int = 1


@dataclass(frozen=True)
class ApiListRunAttemptJobsRequest:
    """GET ``repos/<repo>/actions/runs/<run_id>/attempts/<attempt>/jobs``."""

    run_id: RunId
    attempt: RunAttempt
    per_page: int = 100
    page: int = 1


@dataclass(frozen=True)
class ListIssuesRequest:
    """List issues via ``gh issue list``."""

    state: IssueStateFilter = IssueStateFilter.OPEN
    limit: int | None = 100
    search: str | None = None


@dataclass(frozen=True)
class ApiGetTagRefRequest:
    """GET ``repos/<repo>/git/ref/tags/<tag>`` (exact single-ref lookup)."""

    tag: TagName


@dataclass(frozen=True)
class ViewReleaseRequest:
    """Inspect a GitHub Release via ``gh release view``."""

    tag: TagName
    json_fields: tuple[ReleaseJsonField, ...] = ()


@dataclass(frozen=True)
class ApiListWorkflowRunsRequest:
    """GET ``repos/<repo>/actions/workflows/<workflow>/runs`` with optional filters."""

    workflow: WorkflowFile
    branch: GitRef | None = None
    event: WorkflowEventFilter | None = None
    per_page: int = 10


@dataclass(frozen=True)
class ApiListRunJobsRequest:
    """GET ``repos/<repo>/actions/runs/<run_id>/jobs?per_page=<n>``."""

    run_id: RunId
    per_page: int = 100


@dataclass(frozen=True)
class ApiListCheckRunAnnotationsRequest:
    """GET ``repos/<repo>/check-runs/<check_run_id>/annotations``."""

    check_run_id: CheckRunId


@dataclass(frozen=True)
class ApiGraphqlRepoQueryRequest:
    """POST ``gh api graphql`` bound to ``owner`` and ``name`` of the repository."""

    query: str


@dataclass(frozen=True)
class ApiListIssuesRequest:
    """GET ``repos/<repo>/issues?state=<state>&per_page=<n>``."""

    state: IssueStateFilter = IssueStateFilter.OPEN
    per_page: int = 100


@dataclass(frozen=True)
class DownloadReleaseAssetRequest:
    """Download one release asset matching ``pattern`` via ``gh release download``."""

    tag: TagName
    pattern: AssetPattern
    dest_dir: Path
    clobber: bool = True


@dataclass(frozen=True)
class ApiListReleasesNdjsonRequest:
    """GET paginated releases projected to ``{tag_name, prerelease, created_at}``."""

    per_page: int = 100


@dataclass(frozen=True)
class ListCachesRequest:
    """List Actions cache entries via ``gh cache list``."""

    limit: int = 1000


@dataclass(frozen=True)
class ApiGetCacheUsageRequest:
    """GET ``repos/<repo>/actions/cache/usage``."""


@dataclass(frozen=True)
class ApiGetFileContentsRequest:
    """GET ``repos/<repo>/contents/<path>?ref=<ref>``."""

    path: RepoRelPath
    ref: GitRef

    def __post_init__(self) -> None:
        raw = self.path.value
        if (
            raw.startswith("/")
            or "\\" in raw
            or any(ch in raw for ch in ("?", "#", "&"))
            or any(part in ("", "..") for part in raw.split("/"))
        ):
            raise ValueError(f"invalid GitHub contents API path: {raw!r}")


@dataclass(frozen=True)
class ApiGetPullStateRequest:
    """GET ``repos/<repo>/pulls/<number> --jq .state``."""

    pull_number: IssueNumber


@dataclass(frozen=True)
class ApiListRunArtifactsRequest:
    """GET ``repos/<repo>/actions/runs/<run_id>/artifacts``."""

    run_id: RunId


@dataclass(frozen=True)
class DownloadRunArtifactRequest:
    """Download a named Actions run artifact via ``gh run download``."""

    run_id: RunId
    name: str
    dest_dir: Path

    def __post_init__(self) -> None:
        bad = ("\x00", "\n", "\r")
        if (
            not self.name
            or self.name.startswith("-")
            or any(c in self.name for c in bad)
        ):
            raise ValueError(f"invalid artifact name: {self.name!r}")


@dataclass(frozen=True)
class PrChecksRequest:
    """Inspect PR check statuses via ``gh pr checks --json``."""

    pr: PrSelector


@dataclass(frozen=True)
class PrHeadShaRequest:
    """Resolve a PR's head commit OID via ``gh pr view --json headRefOid``."""

    pr: PrSelector


@dataclass(frozen=True)
class ListCommitRunsRequest:
    """List workflow runs for one commit via ``gh run list --commit``."""

    commit: CommitId
    limit: int = 100

    def __post_init__(self) -> None:
        if isinstance(self.limit, bool) or self.limit <= 0:
            raise ValueError(f"limit must be positive, got {self.limit!r}")


@dataclass(frozen=True)
class ApiGetJobRequest:
    """Fetch one Actions job payload via ``gh api repos/{repo}/actions/jobs/{id}``."""

    job_id: CheckRunId


@dataclass(frozen=True)
class ListOpenPrsJsonRequest:
    """List open pull requests with JSON fields via ``gh pr list``."""

    limit: int = 60
    fields: tuple[str, ...] = ()

    def __post_init__(self) -> None:
        if isinstance(self.limit, bool) or self.limit <= 0:
            raise ValueError(f"limit must be positive, got {self.limit!r}")
        if not self.fields:
            raise ValueError("fields must be non-empty")
        for item in self.fields:
            if not item or item.startswith("-") or _CONTROL_WS_RE.search(item):
                raise ValueError(f"invalid JSON field: {item!r}")


@dataclass(frozen=True)
class ListWorkflowRunsJsonRequest:
    """List recent runs for one workflow with JSON fields via ``gh run list``."""

    workflow: str
    limit: int = 20
    fields: tuple[str, ...] = ()

    def __post_init__(self) -> None:
        if (
            not self.workflow
            or self.workflow.startswith("-")
            or _CONTROL_WS_RE.search(self.workflow)
        ):
            raise ValueError(f"invalid workflow selector: {self.workflow!r}")
        if isinstance(self.limit, bool) or self.limit <= 0:
            raise ValueError(f"limit must be positive, got {self.limit!r}")
        if not self.fields:
            raise ValueError("fields must be non-empty")
        for item in self.fields:
            if not item or item.startswith("-") or _CONTROL_WS_RE.search(item):
                raise ValueError(f"invalid JSON field: {item!r}")


# --- Deliberate mutation request records ---


@dataclass(frozen=True)
class DispatchWorkflowRequest:
    """Dispatch a GitHub Actions workflow via ``gh workflow run``."""

    workflow: WorkflowFile
    ref: GitRef
    inputs: tuple[WorkflowInput, ...] = ()


@dataclass(frozen=True)
class CreateIssueRequest:
    """Open a new issue via ``gh issue create``."""

    title: str
    body: str


@dataclass(frozen=True)
class CommentIssueRequest:
    """Append a comment to an issue via ``gh issue comment``."""

    issue: IssueNumber
    body: str


@dataclass(frozen=True)
class CloseIssueRequest:
    """Close an issue via ``gh issue close``."""

    issue: IssueNumber
    comment: str | None = None


@dataclass(frozen=True)
class CreateTagRefRequest:
    """POST ``repos/<repo>/git/refs`` to mint a tag ref at ``sha``."""

    tag: TagName
    sha: CommitId | GitRef


@dataclass(frozen=True)
class CreateReleaseRequest:
    """Create a GitHub Release via ``gh release create``."""

    tag: TagName
    title: str
    target_sha: CommitId | GitRef
    assets: tuple[Path, ...]
    draft: bool = True
    generate_notes: bool = True
    prerelease: bool = False
    latest: bool | None = None
    notes: str | None = None


@dataclass(frozen=True)
class UploadReleaseAssetsRequest:
    """Upload assets to an existing GitHub Release via ``gh release upload``."""

    tag: TagName
    assets: tuple[Path, ...]
    clobber: bool = True


@dataclass(frozen=True)
class PublishReleaseRequest:
    """Publish a draft GitHub Release via ``gh release edit --draft=false``."""

    tag: TagName
    prerelease: bool = False
    latest: bool | None = None


@dataclass(frozen=True)
class DeleteReleaseRequest:
    """Delete a GitHub Release via ``gh release delete``."""

    tag: TagName
    yes: bool = True
    cleanup_tag: bool = True


@dataclass(frozen=True)
class DeleteCacheRequest:
    """Delete one GitHub Actions cache entry via ``gh cache delete``."""

    cache_id: CacheId


@dataclass(frozen=True)
class ApiDeleteArtifactRequest:
    """DELETE ``repos/<repo>/actions/artifacts/<artifact_id>``."""

    artifact_id: ArtifactId


@dataclass(frozen=True)
class CancelRunRequest:
    """Cancel one workflow run via ``gh run cancel``."""

    run_id: RunId


GhReadRequest = (
    ListWorkflowRunsRequest
    | ViewRunJobsRequest
    | ApiGetRunRequest
    | ApiListRepoRunsRequest
    | ApiListRunAttemptJobsRequest
    | ListIssuesRequest
    | ApiGetTagRefRequest
    | ViewReleaseRequest
    | ApiListWorkflowRunsRequest
    | ApiListRunJobsRequest
    | ApiListCheckRunAnnotationsRequest
    | ApiGraphqlRepoQueryRequest
    | ApiListIssuesRequest
    | DownloadReleaseAssetRequest
    | ApiListReleasesNdjsonRequest
    | ListCachesRequest
    | ApiGetCacheUsageRequest
    | ApiGetFileContentsRequest
    | ApiGetPullStateRequest
    | ApiListRunArtifactsRequest
    | DownloadRunArtifactRequest
)

AsyncGhPrReadRequest = (
    PrChecksRequest
    | PrHeadShaRequest
    | ListCommitRunsRequest
    | ApiGetJobRequest
    | ListOpenPrsJsonRequest
    | ListWorkflowRunsJsonRequest
)

AsyncGhReadRequest = GhReadRequest | AsyncGhPrReadRequest

GhMutationRequest = (
    DispatchWorkflowRequest
    | CreateIssueRequest
    | CommentIssueRequest
    | CloseIssueRequest
    | CreateTagRefRequest
    | CreateReleaseRequest
    | UploadReleaseAssetsRequest
    | PublishReleaseRequest
    | DeleteReleaseRequest
    | DeleteCacheRequest
    | ApiDeleteArtifactRequest
)

AsyncGhMutationRequest = GhMutationRequest | CancelRunRequest
