"""Pure, side-effect-free GitHub CLI invocation manifest for ``AsyncGitHub*Client`` (#5659).

Reuses the sealed request types and exhaustive renderers in ``github_manifest``
so synchronous and asynchronous GitHub clients render identical argv tuples
while adding bounded async policies (deadlines, cancellation, output limits).
"""

# pyright: strict, reportUnnecessaryComparison=error, reportUnnecessaryContains=error, reportMatchNotExhaustive=error

from __future__ import annotations

import re
from dataclasses import dataclass, field
from typing import assert_never

from ._async_transport import (
    AsyncCommandPolicy,
    AsyncInvocationPlan,
    AsyncToolId,
    CancellationToken,
    OutputLimits,
)
from .git_manifest import CommitId
from .github_manifest import (
    ApiDeleteArtifactRequest,
    ApiGetCacheUsageRequest,
    ApiGetFileContentsRequest,
    ApiGetPullStateRequest,
    ApiGetRunRequest,
    ApiGetTagRefRequest,
    ApiGraphqlRepoQueryRequest,
    ApiListCheckRunAnnotationsRequest,
    ApiListIssuesRequest,
    ApiListReleasesNdjsonRequest,
    ApiListRepoRunsRequest,
    ApiListRunArtifactsRequest,
    ApiListRunAttemptJobsRequest,
    ApiListRunJobsRequest,
    ApiListWorkflowRunsRequest,
    ArtifactId,
    AssetPattern,
    CacheId,
    CheckRunId,
    CloseIssueRequest,
    CommentIssueRequest,
    CreateIssueRequest,
    CreateReleaseRequest,
    CreateTagRefRequest,
    DeleteCacheRequest,
    DeleteReleaseRequest,
    DispatchWorkflowRequest,
    DownloadReleaseAssetRequest,
    DownloadRunArtifactRequest,
    GhMutationRequest,
    GhReadRequest,
    GitRef,
    IssueNumber,
    IssueStateFilter,
    ListCachesRequest,
    ListIssuesRequest,
    ListWorkflowRunsRequest,
    PublishReleaseRequest,
    ReleaseJsonField,
    RenderedGhOp,
    RepoSlug,
    RunAttempt,
    RunId,
    UploadReleaseAssetsRequest,
    ViewReleaseRequest,
    ViewRunJobsRequest,
    WorkflowEventFilter,
    WorkflowFile,
    WorkflowInput,
    render_mutation_op,
    render_read_op,
)

_CONTROL_WS_RE = re.compile(r"[\x00-\x1f\x7f\s]")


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


@dataclass(frozen=True)
class CancelRunRequest:
    """Cancel one workflow run via ``gh run cancel``."""

    run_id: RunId


AsyncGhPrReadRequest = (
    PrChecksRequest
    | PrHeadShaRequest
    | ListCommitRunsRequest
    | ApiGetJobRequest
    | ListOpenPrsJsonRequest
    | ListWorkflowRunsJsonRequest
)
AsyncGhReadRequest = GhReadRequest | AsyncGhPrReadRequest
AsyncGhMutationRequest = GhMutationRequest | CancelRunRequest


@dataclass(frozen=True)
class AsyncGhOptions:
    """Immutable options for async GitHub CLI clients (repo optional for PR ops)."""

    repo: RepoSlug | None = None
    deadline_secs: float = 30.0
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


def _with_optional_repo(args: list[str], repo: RepoSlug | None) -> tuple[str, ...]:
    if repo is not None:
        args.extend(("--repo", repo.full_name()))
    return tuple(args)


def _render_async_pr_read(
    repo: RepoSlug | None, request: AsyncGhPrReadRequest
) -> RenderedGhOp:
    match request:
        case PrChecksRequest(pr=pr):
            return RenderedGhOp(
                "pr_checks",
                _with_optional_repo(
                    [
                        "gh",
                        "pr",
                        "checks",
                        pr.value,
                        "--json",
                        "name,state,bucket,link,workflow",
                    ],
                    repo,
                ),
            )
        case PrHeadShaRequest(pr=pr):
            return RenderedGhOp(
                "pr_head_sha",
                _with_optional_repo(
                    [
                        "gh",
                        "pr",
                        "view",
                        pr.value,
                        "--json",
                        "headRefOid",
                        "-q",
                        ".headRefOid",
                    ],
                    repo,
                ),
            )
        case ListCommitRunsRequest(commit=commit, limit=limit):
            return RenderedGhOp(
                "list_commit_runs",
                _with_optional_repo(
                    [
                        "gh",
                        "run",
                        "list",
                        "--commit",
                        commit.value,
                        "--json",
                        "databaseId,status,name",
                        "--limit",
                        str(limit),
                    ],
                    repo,
                ),
            )
        case ApiGetJobRequest(job_id=job_id):
            if repo is None:
                raise ValueError("AsyncGhOptions.repo is required for ApiGetJobRequest")
            return RenderedGhOp(
                "api_get_job",
                (
                    "gh",
                    "api",
                    f"repos/{repo.full_name()}/actions/jobs/{job_id.value}",
                ),
            )
        case ListOpenPrsJsonRequest(limit=limit, fields=fields):
            return RenderedGhOp(
                "list_open_prs_json",
                _with_optional_repo(
                    [
                        "gh",
                        "pr",
                        "list",
                        "--state",
                        "open",
                        "--limit",
                        str(limit),
                        "--json",
                        ",".join(fields),
                    ],
                    repo,
                ),
            )
        case ListWorkflowRunsJsonRequest(workflow=workflow, limit=limit, fields=fields):
            return RenderedGhOp(
                "list_workflow_runs_json",
                _with_optional_repo(
                    [
                        "gh",
                        "run",
                        "list",
                        "--workflow",
                        workflow,
                        "--limit",
                        str(limit),
                        "--json",
                        ",".join(fields),
                    ],
                    repo,
                ),
            )
        case _:
            assert_never(request)


class AsyncGitHubManifest:
    """Pure renderer translating typed GitHub requests into ``AsyncInvocationPlan``."""

    def __init__(self, options: AsyncGhOptions | None = None) -> None:
        self._options = options or AsyncGhOptions()

    @property
    def options(self) -> AsyncGhOptions:
        return self._options

    def _policy(self) -> AsyncCommandPolicy:
        return AsyncCommandPolicy(
            deadline_secs=self._options.deadline_secs,
            output_limits=self._options.output_limits,
            cancellation=self._options.cancellation,
        )

    def _with_program(self, argv: tuple[str, ...]) -> tuple[str, ...]:
        if not argv:
            return argv
        return (self._options.program, *argv[1:])

    def _require_repo(self) -> RepoSlug:
        if self._options.repo is None:
            raise ValueError(
                "AsyncGhOptions.repo is required for repository-scoped GitHub requests"
            )
        return self._options.repo

    def render_read(self, request: AsyncGhReadRequest) -> AsyncInvocationPlan:
        """Pure mapping from a typed read-only request to an ``AsyncInvocationPlan``."""
        if isinstance(request, AsyncGhPrReadRequest):
            rendered_pr = _render_async_pr_read(self._options.repo, request)
            return AsyncInvocationPlan(
                tool=AsyncToolId.GH,
                operation=rendered_pr.operation,
                argv=self._with_program(rendered_pr.argv),
                policy=self._policy(),
            )
        rendered = render_read_op(self._require_repo().full_name(), request)
        return AsyncInvocationPlan(
            tool=AsyncToolId.GH,
            operation=rendered.operation,
            argv=self._with_program(rendered.argv),
            policy=self._policy(),
        )

    def render_mutation(self, request: AsyncGhMutationRequest) -> AsyncInvocationPlan:
        """Pure mapping from a typed mutation request to an ``AsyncInvocationPlan``."""
        if isinstance(request, CancelRunRequest):
            argv = _with_optional_repo(
                ["gh", "run", "cancel", str(request.run_id.value)],
                self._options.repo,
            )
            return AsyncInvocationPlan(
                tool=AsyncToolId.GH,
                operation="cancel_run",
                argv=self._with_program(argv),
                policy=self._policy(),
            )
        rendered = render_mutation_op(self._require_repo().full_name(), request)
        return AsyncInvocationPlan(
            tool=AsyncToolId.GH,
            operation=rendered.operation,
            argv=self._with_program(rendered.argv),
            policy=self._policy(),
        )


__all__ = [
    "ApiDeleteArtifactRequest",
    "ApiGetCacheUsageRequest",
    "ApiGetFileContentsRequest",
    "ApiGetJobRequest",
    "ApiGetPullStateRequest",
    "ApiGetRunRequest",
    "ApiGetTagRefRequest",
    "ApiGraphqlRepoQueryRequest",
    "ApiListCheckRunAnnotationsRequest",
    "ApiListIssuesRequest",
    "ApiListReleasesNdjsonRequest",
    "ApiListRepoRunsRequest",
    "ApiListRunArtifactsRequest",
    "ApiListRunAttemptJobsRequest",
    "ApiListRunJobsRequest",
    "ApiListWorkflowRunsRequest",
    "ArtifactId",
    "AssetPattern",
    "AsyncGhMutationRequest",
    "AsyncGhOptions",
    "AsyncGhReadRequest",
    "AsyncGitHubManifest",
    "CacheId",
    "CancelRunRequest",
    "CheckRunId",
    "CloseIssueRequest",
    "CommentIssueRequest",
    "CreateIssueRequest",
    "CreateReleaseRequest",
    "CreateTagRefRequest",
    "DeleteCacheRequest",
    "DeleteReleaseRequest",
    "DispatchWorkflowRequest",
    "DownloadReleaseAssetRequest",
    "DownloadRunArtifactRequest",
    "GhMutationRequest",
    "GhReadRequest",
    "GitRef",
    "IssueNumber",
    "IssueStateFilter",
    "ListCachesRequest",
    "ListCommitRunsRequest",
    "ListIssuesRequest",
    "ListOpenPrsJsonRequest",
    "ListWorkflowRunsJsonRequest",
    "ListWorkflowRunsRequest",
    "PrChecksRequest",
    "PrHeadShaRequest",
    "PrSelector",
    "PublishReleaseRequest",
    "ReleaseJsonField",
    "RepoSlug",
    "RunAttempt",
    "RunId",
    "UploadReleaseAssetsRequest",
    "ViewReleaseRequest",
    "ViewRunJobsRequest",
    "WorkflowEventFilter",
    "WorkflowFile",
    "WorkflowInput",
]
