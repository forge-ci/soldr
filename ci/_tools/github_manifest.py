"""GitHub CLI invocation manifest: the sole Python renderer of ``gh`` argv (#5513, #5524).

All ``gh`` subcommands, flags, REST endpoints, and JSON field lists live here.
Read-only Actions/issue/release requests and deliberate mutations are modeled as
distinct immutable request records and rendered exhaustively.
"""

# pyright: strict, reportUnnecessaryComparison=error, reportUnnecessaryContains=error, reportMatchNotExhaustive=error

from __future__ import annotations

import re
from dataclasses import dataclass
from enum import Enum
from pathlib import Path
from typing import assert_never
from urllib.parse import quote

from ._transport import InvocationPlan, ToolId
from .git_manifest import CommitId, RepoRelPath, TagName

_OWNER_OR_REPO_RE = re.compile(r"^[A-Za-z0-9][A-Za-z0-9._-]*$")
_WORKFLOW_FILE_RE = re.compile(r"^[A-Za-z0-9._-]+\.ya?ml$")
_CONTROL_WS_RE = re.compile(r"[\x00-\x1f\x7f\s]")
_INPUT_KEY_RE = re.compile(r"^[A-Za-z_][A-Za-z0-9_-]*$")
_CACHE_ID_RE = re.compile(r"^[1-9][0-9]*$")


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
class CacheId:
    """Validated positive GitHub Actions cache entry ID."""

    value: str

    def __post_init__(self) -> None:
        raw = self.value.strip()
        if not _CACHE_ID_RE.fullmatch(raw):
            raise ValueError(f"invalid GitHub Actions cache ID: {self.value!r}")
        object.__setattr__(self, "value", raw)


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
class GhOptions:
    """Immutable repository-bound options for GitHub CLI clients."""

    repo: RepoSlug
    timeout: float = 30.0

    def __post_init__(self) -> None:
        if self.timeout <= 0:
            raise ValueError(f"timeout must be positive, got {self.timeout!r}")


# --- Read-only requests ---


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
class ArtifactId:
    """Validated GitHub Actions artifact ID (positive decimal integer)."""

    value: str

    def __post_init__(self) -> None:
        if not self.value.isdigit() or int(self.value) <= 0:
            raise ValueError(f"invalid artifact ID: {self.value!r}")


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
class ApiDeleteArtifactRequest:
    """DELETE ``repos/<repo>/actions/artifacts/<artifact_id>``."""

    artifact_id: ArtifactId


# --- Deliberate mutation requests ---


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

GhRequest = GhReadRequest | GhMutationRequest


# stringly: edge
def _event_wire(event: WorkflowEventFilter) -> str:
    return event.value


# stringly: edge
def _issue_state_wire(state: IssueStateFilter) -> str:
    return state.value


# stringly: edge
def _release_field_wire(field: ReleaseJsonField) -> str:
    return field.value


def _render_list_runs(repo: str, req: ListWorkflowRunsRequest) -> tuple[str, ...]:
    args = [
        "gh",
        "run",
        "list",
        "--repo",
        repo,
        "--workflow",
        req.workflow.value,
    ]
    if req.event is not None:
        args.extend(("--event", _event_wire(req.event)))
    args.extend(
        (
            "--limit",
            str(req.limit),
            "--json",
            "databaseId,displayTitle,status,conclusion,createdAt",
        )
    )
    return tuple(args)


def _render_api_repo_runs(repo: str, req: ApiListRepoRunsRequest) -> tuple[str, ...]:
    args = ["gh", "api", "--method", "GET", f"repos/{repo}/actions/runs"]
    if req.head_sha is not None:
        args.extend(("-f", f"head_sha={req.head_sha}"))
    if req.event is not None:
        args.extend(("-f", f"event={_event_wire(req.event)}"))
    if req.created is not None:
        args.extend(("-f", f"created={req.created}"))
    args.extend(("-f", f"per_page={req.per_page}", "-f", f"page={req.page}"))
    return tuple(args)


def _render_list_issues(repo: str, req: ListIssuesRequest) -> tuple[str, ...]:
    args = [
        "gh",
        "issue",
        "list",
        "--repo",
        repo,
        "--state",
        _issue_state_wire(req.state),
    ]
    if req.limit is not None:
        args.extend(("--limit", str(req.limit)))
    if req.search is not None:
        args.extend(("--search", req.search))
    args.extend(("--json", "number,title"))
    return tuple(args)


def _render_create_release(repo: str, req: CreateReleaseRequest) -> tuple[str, ...]:
    args = [
        "gh",
        "release",
        "create",
        "--repo",
        repo,
    ]
    if req.draft:
        args.append("--draft")
    if req.generate_notes:
        args.append("--generate-notes")
    args.extend(("--target", req.target_sha.value))
    if req.prerelease:
        args.append("--prerelease")
    if req.latest is not None:
        args.append(f"--latest={'true' if req.latest else 'false'}")
    args.extend(("--title", req.title))
    if req.notes is not None:
        args.extend(("--notes", req.notes))
    args.extend(("--", req.tag.value, *(str(asset) for asset in req.assets)))
    return tuple(args)


@dataclass(frozen=True)
class RenderedGhOp:
    """Rendered GitHub CLI operation name and argv tuple."""

    operation: str
    argv: tuple[str, ...]


_ActionsOrIssueRead = (
    ListWorkflowRunsRequest
    | ViewRunJobsRequest
    | ApiGetRunRequest
    | ApiListRepoRunsRequest
    | ApiListRunAttemptJobsRequest
    | ListIssuesRequest
    | ApiListWorkflowRunsRequest
    | ApiListIssuesRequest
)

_ReleaseRead = (
    ApiGetTagRefRequest
    | ViewReleaseRequest
    | DownloadReleaseAssetRequest
    | ApiListReleasesNdjsonRequest
)

_CacheOrRepoRead = (
    ListCachesRequest
    | ApiGetCacheUsageRequest
    | ApiGetFileContentsRequest
    | ApiGetPullStateRequest
    | ApiListRunJobsRequest
    | ApiListCheckRunAnnotationsRequest
    | ApiGraphqlRepoQueryRequest
    | ApiListRunArtifactsRequest
    | DownloadRunArtifactRequest
)


def _render_api_workflow_runs(
    repo: str, request: ApiListWorkflowRunsRequest
) -> RenderedGhOp:
    params: list[str] = []
    if request.branch is not None:
        params.append(f"branch={request.branch.value}")
    if request.event is not None:
        params.append(f"event={_event_wire(request.event)}")
    params.append(f"per_page={request.per_page}")
    query = "&".join(params)
    return RenderedGhOp(
        "api_list_workflow_runs",
        (
            "gh",
            "api",
            f"repos/{repo}/actions/workflows/{request.workflow.value}/runs?{query}",
        ),
    )


def _render_actions_or_issue_read(
    repo: str, request: _ActionsOrIssueRead
) -> RenderedGhOp:
    match request:
        case ListWorkflowRunsRequest():
            return RenderedGhOp("list_workflow_runs", _render_list_runs(repo, request))
        case ViewRunJobsRequest(run_id=run_id):
            return RenderedGhOp(
                "view_run_jobs",
                (
                    "gh",
                    "run",
                    "view",
                    str(run_id.value),
                    "--repo",
                    repo,
                    "--json",
                    "jobs",
                ),
            )
        case ApiGetRunRequest(run_id=run_id):
            return RenderedGhOp(
                "api_get_run",
                (
                    "gh",
                    "api",
                    "--method",
                    "GET",
                    f"repos/{repo}/actions/runs/{run_id.value}",
                ),
            )
        case ApiListRepoRunsRequest():
            return RenderedGhOp(
                "api_list_repo_runs", _render_api_repo_runs(repo, request)
            )
        case ApiListRunAttemptJobsRequest(
            run_id=run_id, attempt=attempt, per_page=per_page, page=page
        ):
            return RenderedGhOp(
                "api_list_run_attempt_jobs",
                (
                    "gh",
                    "api",
                    "--method",
                    "GET",
                    f"repos/{repo}/actions/runs/{run_id.value}/attempts/{attempt.value}/jobs",
                    "-f",
                    f"per_page={per_page}",
                    "-f",
                    f"page={page}",
                ),
            )
        case ListIssuesRequest():
            return RenderedGhOp("list_issues", _render_list_issues(repo, request))
        case ApiListWorkflowRunsRequest():
            return _render_api_workflow_runs(repo, request)
        case ApiListIssuesRequest(state=state, per_page=per_page):
            return RenderedGhOp(
                "api_list_issues",
                (
                    "gh",
                    "api",
                    f"repos/{repo}/issues?state={_issue_state_wire(state)}&per_page={per_page}",
                ),
            )
        case _:
            assert_never(request)


def _render_release_read(repo: str, request: _ReleaseRead) -> RenderedGhOp:
    match request:
        case ApiGetTagRefRequest(tag=tag):
            encoded_tag = quote(tag.value, safe="/")
            return RenderedGhOp(
                "api_get_tag_ref",
                ("gh", "api", f"repos/{repo}/git/ref/tags/{encoded_tag}"),
            )
        case ViewReleaseRequest(tag=tag, json_fields=fields):
            args = ["gh", "release", "view", tag.value, "--repo", repo]
            if fields:
                joined = ",".join(_release_field_wire(field) for field in fields)
                args.extend(("--json", joined))
            return RenderedGhOp("view_release", tuple(args))
        case DownloadReleaseAssetRequest(
            tag=tag, pattern=pattern, dest_dir=dest_dir, clobber=clobber
        ):
            args = [
                "gh",
                "release",
                "download",
                tag.value,
                "--repo",
                repo,
                "--pattern",
                pattern.value,
                "--dir",
                str(dest_dir),
            ]
            if clobber:
                args.append("--clobber")
            return RenderedGhOp("download_release_asset", tuple(args))
        case ApiListReleasesNdjsonRequest(per_page=per_page):
            return RenderedGhOp(
                "api_list_releases_ndjson",
                (
                    "gh",
                    "api",
                    "--paginate",
                    f"repos/{repo}/releases?per_page={per_page}",
                    "--jq",
                    ".[] | {tag_name, prerelease, created_at}",
                ),
            )
        case _:
            assert_never(request)


def _render_cache_or_repo_read(repo: str, request: _CacheOrRepoRead) -> RenderedGhOp:
    match request:
        case ListCachesRequest(limit=limit):
            return RenderedGhOp(
                "list_caches",
                (
                    "gh",
                    "cache",
                    "list",
                    "--repo",
                    repo,
                    "--limit",
                    str(limit),
                    "--json",
                    "id,key,ref,sizeInBytes,createdAt,lastAccessedAt",
                ),
            )
        case ApiGetCacheUsageRequest():
            return RenderedGhOp(
                "api_get_cache_usage",
                ("gh", "api", f"repos/{repo}/actions/cache/usage"),
            )
        case ApiGetFileContentsRequest(path=path, ref=ref):
            encoded_path = "/".join(
                quote(part, safe="") for part in path.value.split("/")
            )
            encoded_ref = quote(ref.value, safe="")
            return RenderedGhOp(
                "api_get_file_contents",
                (
                    "gh",
                    "api",
                    f"repos/{repo}/contents/{encoded_path}?ref={encoded_ref}",
                ),
            )
        case ApiGetPullStateRequest(pull_number=pull_number):
            return RenderedGhOp(
                "api_get_pull_state",
                (
                    "gh",
                    "api",
                    f"repos/{repo}/pulls/{pull_number.value}",
                    "--jq",
                    ".state",
                ),
            )
        case ApiListRunJobsRequest(run_id=run_id, per_page=per_page):
            return RenderedGhOp(
                "api_list_run_jobs",
                (
                    "gh",
                    "api",
                    f"repos/{repo}/actions/runs/{run_id.value}/jobs?per_page={per_page}",
                ),
            )
        case ApiListCheckRunAnnotationsRequest(check_run_id=check_run_id):
            return RenderedGhOp(
                "api_list_check_run_annotations",
                (
                    "gh",
                    "api",
                    f"repos/{repo}/check-runs/{check_run_id.value}/annotations",
                ),
            )
        case ApiGraphqlRepoQueryRequest(query=query):
            owner, _, name = repo.partition("/")
            return RenderedGhOp(
                "api_graphql_repo_query",
                (
                    "gh",
                    "api",
                    "graphql",
                    "-f",
                    f"query={query}",
                    "-f",
                    f"owner={owner}",
                    "-f",
                    f"name={name}",
                ),
            )
        case ApiListRunArtifactsRequest(run_id=run_id):
            return RenderedGhOp(
                "api_list_run_artifacts",
                ("gh", "api", f"repos/{repo}/actions/runs/{run_id.value}/artifacts"),
            )
        case DownloadRunArtifactRequest(run_id=run_id, name=name, dest_dir=dest_dir):
            argv = (
                "gh",
                "run",
                "download",
                str(run_id.value),
                "-R",
                repo,
                "-n",
                name,
                "-D",
                str(dest_dir),
            )
            return RenderedGhOp("download_run_artifact", argv)
        case _:
            assert_never(request)


def render_read_op(repo: str, request: GhReadRequest) -> RenderedGhOp:
    if isinstance(request, _ActionsOrIssueRead):
        return _render_actions_or_issue_read(repo, request)
    if isinstance(request, _ReleaseRead):
        return _render_release_read(repo, request)
    return _render_cache_or_repo_read(repo, request)


_WorkflowOrIssueMutation = (
    DispatchWorkflowRequest
    | CreateIssueRequest
    | CommentIssueRequest
    | CloseIssueRequest
)

_ReleaseMutation = (
    CreateTagRefRequest
    | CreateReleaseRequest
    | UploadReleaseAssetsRequest
    | PublishReleaseRequest
    | DeleteReleaseRequest
    | DeleteCacheRequest
    | ApiDeleteArtifactRequest
)


def _render_workflow_or_issue_mutation(
    repo: str, request: _WorkflowOrIssueMutation
) -> RenderedGhOp:
    match request:
        case DispatchWorkflowRequest(workflow=workflow, ref=ref, inputs=inputs):
            args = [
                "gh",
                "workflow",
                "run",
                workflow.value,
                "--repo",
                repo,
                "--ref",
                ref.value,
            ]
            for item in inputs:
                args.extend(("-f", f"{item.key}={item.value}"))
            return RenderedGhOp("dispatch_workflow", tuple(args))
        case CreateIssueRequest(title=title, body=body):
            return RenderedGhOp(
                "create_issue",
                (
                    "gh",
                    "issue",
                    "create",
                    "--repo",
                    repo,
                    "--title",
                    title,
                    "--body",
                    body,
                ),
            )
        case CommentIssueRequest(issue=issue, body=body):
            return RenderedGhOp(
                "comment_issue",
                (
                    "gh",
                    "issue",
                    "comment",
                    str(issue.value),
                    "--repo",
                    repo,
                    "--body",
                    body,
                ),
            )
        case CloseIssueRequest(issue=issue, comment=comment):
            args = ["gh", "issue", "close", str(issue.value), "--repo", repo]
            if comment is not None:
                args.extend(("--comment", comment))
            return RenderedGhOp("close_issue", tuple(args))
        case _:
            assert_never(request)


def _render_publish_release(repo: str, req: PublishReleaseRequest) -> RenderedGhOp:
    args = ["gh", "release", "edit", req.tag.value, "--repo", repo, "--draft=false"]
    if req.prerelease:
        args.append("--prerelease")
    if req.latest is not None:
        args.append(f"--latest={'true' if req.latest else 'false'}")
    return RenderedGhOp("publish_release", tuple(args))


def _render_delete_release(repo: str, req: DeleteReleaseRequest) -> RenderedGhOp:
    args = ["gh", "release", "delete", req.tag.value, "--repo", repo]
    if req.yes:
        args.append("--yes")
    if req.cleanup_tag:
        args.append("--cleanup-tag")
    return RenderedGhOp("delete_release", tuple(args))


def _render_release_mutation(repo: str, request: _ReleaseMutation) -> RenderedGhOp:
    match request:
        case CreateTagRefRequest(tag=tag, sha=sha):
            return RenderedGhOp(
                "create_tag_ref",
                (
                    "gh",
                    "api",
                    f"repos/{repo}/git/refs",
                    "-X",
                    "POST",
                    "-f",
                    f"ref=refs/tags/{tag.value}",
                    "-f",
                    f"sha={sha.value}",
                ),
            )
        case CreateReleaseRequest():
            return RenderedGhOp("create_release", _render_create_release(repo, request))
        case UploadReleaseAssetsRequest(tag=tag, assets=assets, clobber=clobber):
            args = [
                "gh",
                "release",
                "upload",
                "--repo",
                repo,
            ]
            if clobber:
                args.append("--clobber")
            args.extend(("--", tag.value, *(str(asset) for asset in assets)))
            return RenderedGhOp("upload_release_assets", tuple(args))
        case PublishReleaseRequest():
            return _render_publish_release(repo, request)
        case DeleteReleaseRequest():
            return _render_delete_release(repo, request)
        case DeleteCacheRequest(cache_id=cache_id):
            return RenderedGhOp(
                "delete_cache",
                ("gh", "cache", "delete", cache_id.value, "--repo", repo),
            )
        case ApiDeleteArtifactRequest(artifact_id=artifact_id):
            return RenderedGhOp(
                "api_delete_artifact",
                (
                    "gh",
                    "api",
                    "-X",
                    "DELETE",
                    f"repos/{repo}/actions/artifacts/{artifact_id.value}",
                ),
            )
        case _:
            assert_never(request)


def render_mutation_op(repo: str, request: GhMutationRequest) -> RenderedGhOp:
    if isinstance(request, _WorkflowOrIssueMutation):
        return _render_workflow_or_issue_mutation(repo, request)
    return _render_release_mutation(repo, request)


class GitHubManifest:
    """Compiled, exhaustive GitHub CLI invocation manifest bound to one repository."""

    def __init__(self, options: GhOptions) -> None:
        self._options = options

    @property
    def options(self) -> GhOptions:
        return self._options

    def _plan(self, rendered: RenderedGhOp) -> InvocationPlan:
        return InvocationPlan(
            tool=ToolId.GH,
            operation=rendered.operation,
            argv=rendered.argv,
            timeout=self._options.timeout,
        )

    def render_read(self, request: GhReadRequest) -> InvocationPlan:
        """Pure mapping from a typed read-only request to an ``InvocationPlan``."""
        return self._plan(render_read_op(self._options.repo.full_name(), request))

    def render_mutation(self, request: GhMutationRequest) -> InvocationPlan:
        """Pure mapping from a typed mutation request to an ``InvocationPlan``."""
        return self._plan(render_mutation_op(self._options.repo.full_name(), request))
