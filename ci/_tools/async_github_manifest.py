"""Pure, side-effect-free GitHub CLI invocation manifest for ``AsyncGitHub*Client`` (#5659, #5723).

All ``gh`` subcommands, flags, REST endpoints, and JSON field lists live here.
Read-only Actions/issue/release requests and deliberate mutations are modeled as
distinct immutable request records and rendered exhaustively into
``AsyncInvocationPlan`` with zero filesystem or subprocess I/O.
"""

# pyright: strict, reportUnnecessaryComparison=error, reportUnnecessaryContains=error, reportMatchNotExhaustive=error

from __future__ import annotations

from dataclasses import dataclass
from pathlib import Path
from typing import assert_never
from urllib.parse import quote

from ._async_transport import (
    AsyncCommandPolicy,
    AsyncInvocationPlan,
    AsyncToolId,
)
from .async_github_types import (
    ApiDeleteArtifactRequest,
    ApiGetCacheUsageRequest,
    ApiGetFileContentsRequest,
    ApiGetJobRequest,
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
    AsyncGhMutationRequest,
    AsyncGhOptions,
    AsyncGhPrReadRequest,
    AsyncGhReadRequest,
    CacheId,
    CancelRunRequest,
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
    ListCommitRunsRequest,
    ListIssuesRequest,
    ListOpenPrsJsonRequest,
    ListWorkflowRunsJsonRequest,
    ListWorkflowRunsRequest,
    PrChecksRequest,
    PrHeadShaRequest,
    PrSelector,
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
)


@dataclass(frozen=True)
class RenderedGhOp:
    """Rendered GitHub CLI operation name and argv tuple."""

    operation: str
    argv: tuple[str, ...]


# stringly: edge
def _event_wire(event: WorkflowEventFilter) -> str:
    return event.value


# stringly: edge
def _issue_state_wire(state: IssueStateFilter) -> str:
    return state.value


# stringly: edge
def _release_field_wire(field: ReleaseJsonField) -> str:
    return field.value


def _with_optional_repo(args: list[str], repo: RepoSlug | None) -> tuple[str, ...]:
    if repo is not None:
        args.extend(("--repo", repo.full_name()))
    return tuple(args)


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
    args = ["gh", "release", "create", "--repo", repo]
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
            return RenderedGhOp(
                "download_run_artifact",
                (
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
                ),
            )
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
            args = ["gh", "release", "upload", "--repo", repo]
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
                ("gh", "api", f"repos/{repo.full_name()}/actions/jobs/{job_id.value}"),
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

    def _policy(self, uploads: tuple[Path, ...] = ()) -> AsyncCommandPolicy:
        deadline = self._options.deadline_secs
        if uploads:
            # A missing file counts as empty here: `gh` names it in its error.
            total = sum(path.stat().st_size for path in uploads if path.is_file())
            deadline = max(deadline, self._options.upload_deadline.for_bytes(total))
        return AsyncCommandPolicy(
            deadline_secs=deadline,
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
        uploads = (
            request.assets
            if isinstance(request, CreateReleaseRequest | UploadReleaseAssetsRequest)
            else ()
        )
        return AsyncInvocationPlan(
            tool=AsyncToolId.GH,
            operation=rendered.operation,
            argv=self._with_program(rendered.argv),
            policy=self._policy(uploads),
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
    "RenderedGhOp",
    "RepoSlug",
    "RunAttempt",
    "RunId",
    "UploadReleaseAssetsRequest",
    "ViewReleaseRequest",
    "ViewRunJobsRequest",
    "WorkflowEventFilter",
    "WorkflowFile",
    "WorkflowInput",
    "render_mutation_op",
    "render_read_op",
]
