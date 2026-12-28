"""Pure, side-effect-free GitHub CLI invocation manifest for ``AsyncGitHub*Client`` (#5659).

Reuses the sealed request types and exhaustive renderers in ``github_manifest``
so synchronous and asynchronous GitHub clients render identical argv tuples
while adding bounded async policies (deadlines, cancellation, output limits).
"""

# pyright: strict, reportUnnecessaryComparison=error, reportUnnecessaryContains=error, reportMatchNotExhaustive=error

from __future__ import annotations

from dataclasses import dataclass, field

from ._async_transport import (
    AsyncCommandPolicy,
    AsyncInvocationPlan,
    AsyncToolId,
    CancellationToken,
    OutputLimits,
)
from .github_manifest import (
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
    ApiListRunAttemptJobsRequest,
    ApiListRunJobsRequest,
    ApiListWorkflowRunsRequest,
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


@dataclass(frozen=True)
class AsyncGhOptions:
    """Immutable repository-bound options for async GitHub CLI clients."""

    repo: RepoSlug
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


class AsyncGitHubManifest:
    """Pure renderer translating typed GitHub requests into ``AsyncInvocationPlan``."""

    def __init__(self, options: AsyncGhOptions) -> None:
        self._options = options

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

    def render_read(self, request: GhReadRequest) -> AsyncInvocationPlan:
        """Pure mapping from a typed read-only request to an ``AsyncInvocationPlan``."""
        rendered = render_read_op(self._options.repo.full_name(), request)
        return AsyncInvocationPlan(
            tool=AsyncToolId.GH,
            operation=rendered.operation,
            argv=self._with_program(rendered.argv),
            policy=self._policy(),
        )

    def render_mutation(self, request: GhMutationRequest) -> AsyncInvocationPlan:
        """Pure mapping from a typed mutation request to an ``AsyncInvocationPlan``."""
        rendered = render_mutation_op(self._options.repo.full_name(), request)
        return AsyncInvocationPlan(
            tool=AsyncToolId.GH,
            operation=rendered.operation,
            argv=self._with_program(rendered.argv),
            policy=self._policy(),
        )


__all__ = [
    "ApiGetCacheUsageRequest",
    "ApiGetFileContentsRequest",
    "ApiGetPullStateRequest",
    "ApiGetRunRequest",
    "ApiGetTagRefRequest",
    "ApiGraphqlRepoQueryRequest",
    "ApiListCheckRunAnnotationsRequest",
    "ApiListIssuesRequest",
    "ApiListReleasesNdjsonRequest",
    "ApiListRepoRunsRequest",
    "ApiListRunAttemptJobsRequest",
    "ApiListRunJobsRequest",
    "ApiListWorkflowRunsRequest",
    "AssetPattern",
    "AsyncGhOptions",
    "AsyncGitHubManifest",
    "CacheId",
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
    "GhMutationRequest",
    "GhReadRequest",
    "GitRef",
    "IssueNumber",
    "IssueStateFilter",
    "ListCachesRequest",
    "ListIssuesRequest",
    "ListWorkflowRunsRequest",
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
