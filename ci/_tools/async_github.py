"""Awaitable typed Python GitHub CLI clients (read-only vs mutations) (#5659, #5723).

Exposes only ``async def`` command methods backed by ``AsyncGitHubManifest``
and ``AsyncCommandTransport`` (``soldr._async_process.execute_async``). Zero
``gh`` argv construction lives here; all error text and outcomes are redacted.
"""

# pyright: strict, reportUnnecessaryComparison=error, reportUnnecessaryContains=error, reportMatchNotExhaustive=error

from __future__ import annotations

from collections.abc import Sequence
from dataclasses import dataclass
from pathlib import Path
from typing import assert_never

from ._async_transport import (
    AsyncCommandOutcome,
    AsyncCommandTransport,
    TerminationReason,
    default_async_transport,
    redact_sensitive,
)
from .async_git_types import CommitId, RepoRelPath, TagName
from .async_github_manifest import (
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
    AsyncGhMutationRequest,
    AsyncGhOptions,
    AsyncGhReadRequest,
    AsyncGitHubManifest,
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
    GitRef,
    IssueNumber,
    IssueStateFilter,
    ListCachesRequest,
    ListCommitRunsRequest,
    ListIssuesRequest,
    ListWorkflowRunsRequest,
    PrChecksRequest,
    PrHeadShaRequest,
    PrSelector,
    PublishReleaseRequest,
    ReleaseJsonField,
    RunAttempt,
    RunId,
    UploadReleaseAssetsRequest,
    ViewReleaseRequest,
    ViewRunJobsRequest,
    WorkflowEventFilter,
    WorkflowFile,
    WorkflowInput,
)
from .async_github_parsers import (
    classify_github_exit_kind,
    is_exact_tag_ref_json,
    is_not_found_output,
    parse_action_run_record,
    parse_api_issues,
    parse_cache_entries,
    parse_cache_usage_bytes,
    parse_commit_runs,
    parse_created_issue_number,
    parse_issue_summaries,
    parse_job_record,
    parse_json_list,
    parse_json_object,
    parse_matching_artifact_ids,
    parse_pr_checks,
    parse_release_view,
    parse_releases_ndjson,
    parse_run_jobs,
    parse_workflow_run_summaries,
    validate_page_count,
)
from .async_github_types import (
    ActionRunRecord,
    AsyncGitHubError,
    AsyncGitHubErrorKind,
    CacheEntryRecord,
    CommitRunRecord,
    IssueSummary,
    JobRecord,
    MutationOutcome,
    PrCheckRecord,
    ReleaseSummaryRecord,
    ReleaseViewRecord,
    TagRefProbe,
    WorkflowRunSummary,
)


def _decode_utf8(operation: str, raw: bytes) -> str:
    try:
        return raw.decode("utf-8")
    except UnicodeDecodeError as exc:
        raise AsyncGitHubError(
            AsyncGitHubErrorKind.MALFORMED_RESPONSE,
            operation,
            f"non-UTF-8 stdout: {exc}",
        ) from exc


def _check_transport_outcome(operation: str, outcome: AsyncCommandOutcome) -> int:
    match outcome.reason:
        case TerminationReason.COMPLETED:
            return outcome.returncode if outcome.returncode is not None else 1
        case TerminationReason.TIMED_OUT:
            raise AsyncGitHubError(
                AsyncGitHubErrorKind.TIMEOUT,
                operation,
                "gh command timed out",
                partial=outcome.partial,
            )
        case TerminationReason.CANCELLED:
            raise AsyncGitHubError(
                AsyncGitHubErrorKind.CANCELLED,
                operation,
                "gh command cancelled",
                partial=outcome.partial,
            )
        case TerminationReason.OUTPUT_LIMIT_EXCEEDED:
            raise AsyncGitHubError(
                AsyncGitHubErrorKind.OUTPUT_LIMIT,
                operation,
                f"gh output limit exceeded on {outcome.exceeded_stream}",
                partial=outcome.partial,
            )
        case TerminationReason.SPAWN_FAILED:
            kind = (
                AsyncGitHubErrorKind.UNAVAILABLE
                if outcome.missing_executable
                else AsyncGitHubErrorKind.EXIT_ERROR
            )
            raise AsyncGitHubError(
                kind,
                operation,
                outcome.spawn_error or "failed to spawn gh",
                partial=outcome.partial,
            )
        case _:
            assert_never(outcome.reason)


@dataclass(frozen=True)
class _CompletedGhRun:
    returncode: int
    stdout: str
    stderr: str
    outcome: AsyncCommandOutcome


class AsyncGitHubReadClient:
    """Awaitable repository-bound read-only GitHub CLI client."""

    def __init__(
        self,
        options: AsyncGhOptions | None = None,
        *,
        transport: AsyncCommandTransport | None = None,
    ) -> None:
        self._manifest = AsyncGitHubManifest(options)
        self._transport: AsyncCommandTransport = transport or default_async_transport

    @property
    def manifest(self) -> AsyncGitHubManifest:
        return self._manifest

    async def _run(self, request: AsyncGhReadRequest) -> _CompletedGhRun:
        plan = self._manifest.render_read(request)
        outcome = await self._transport(plan)
        returncode = _check_transport_outcome(plan.operation, outcome)
        stdout = _decode_utf8(plan.operation, outcome.stdout)
        stderr = outcome.stderr.decode("utf-8", errors="replace")
        return _CompletedGhRun(
            returncode=returncode,
            stdout=stdout,
            stderr=stderr,
            outcome=outcome,
        )

    async def _run_ok(self, request: AsyncGhReadRequest) -> str:
        plan = self._manifest.render_read(request)
        outcome = await self._transport(plan)
        returncode = _check_transport_outcome(plan.operation, outcome)
        stdout = _decode_utf8(plan.operation, outcome.stdout)
        stderr = outcome.stderr.decode("utf-8", errors="replace")
        if returncode != 0:
            detail = (stderr or stdout).strip() or f"exit {returncode}"
            raise AsyncGitHubError(
                classify_github_exit_kind(detail),
                plan.operation,
                detail,
                returncode=returncode,
                partial=outcome.partial,
            )
        return stdout

    async def list_workflow_runs(
        self,
        workflow: WorkflowFile,
        *,
        event: WorkflowEventFilter | None = None,
        limit: int = 50,
    ) -> tuple[WorkflowRunSummary, ...]:
        raw = await self._run_ok(
            ListWorkflowRunsRequest(workflow=workflow, event=event, limit=limit)
        )
        return parse_workflow_run_summaries(raw)

    async def view_run_jobs(self, run_id: RunId) -> tuple[JobRecord, ...]:
        raw = await self._run_ok(ViewRunJobsRequest(run_id=run_id))
        return parse_run_jobs(raw)

    async def list_issues(
        self,
        *,
        state: IssueStateFilter = IssueStateFilter.OPEN,
        limit: int | None = 100,
        search: str | None = None,
    ) -> tuple[IssueSummary, ...]:
        raw = await self._run_ok(
            ListIssuesRequest(state=state, limit=limit, search=search)
        )
        return parse_issue_summaries(raw)

    async def api_list_issues(
        self,
        *,
        state: IssueStateFilter = IssueStateFilter.OPEN,
        per_page: int = 100,
    ) -> tuple[IssueSummary, ...]:
        raw = await self._run_ok(ApiListIssuesRequest(state=state, per_page=per_page))
        return parse_api_issues(raw)

    async def api_list_issues_raw(
        self,
        *,
        state: IssueStateFilter = IssueStateFilter.OPEN,
        per_page: int = 100,
    ) -> str | None:
        run = await self._run(ApiListIssuesRequest(state=state, per_page=per_page))
        return run.stdout if run.returncode == 0 else None

    async def api_list_workflow_runs_raw(
        self,
        workflow: WorkflowFile,
        *,
        branch: GitRef | None = None,
        event: WorkflowEventFilter | None = None,
        per_page: int = 10,
    ) -> str | None:
        run = await self._run(
            ApiListWorkflowRunsRequest(
                workflow=workflow, branch=branch, event=event, per_page=per_page
            )
        )
        return run.stdout if run.returncode == 0 else None

    async def api_list_workflow_runs_text(
        self,
        workflow: WorkflowFile,
        *,
        branch: GitRef | None = None,
        event: WorkflowEventFilter | None = None,
        per_page: int = 10,
    ) -> str:
        return await self._run_ok(
            ApiListWorkflowRunsRequest(
                workflow=workflow, branch=branch, event=event, per_page=per_page
            )
        )

    async def api_list_issues_text(
        self,
        *,
        state: IssueStateFilter = IssueStateFilter.OPEN,
        per_page: int = 100,
    ) -> str:
        return await self._run_ok(ApiListIssuesRequest(state=state, per_page=per_page))

    async def api_graphql_repo_query_text(self, query: str) -> str:
        return await self._run_ok(ApiGraphqlRepoQueryRequest(query=query))

    async def api_list_run_jobs_text(
        self, run_id: RunId, *, per_page: int = 100
    ) -> str:
        return await self._run_ok(
            ApiListRunJobsRequest(run_id=run_id, per_page=per_page)
        )

    async def api_list_check_run_annotations_text(
        self, check_run_id: CheckRunId
    ) -> str:
        return await self._run_ok(
            ApiListCheckRunAnnotationsRequest(check_run_id=check_run_id)
        )

    async def tag_ref_exists(self, tag: TagName) -> bool:
        run = await self._run(ApiGetTagRefRequest(tag=tag))
        if run.returncode != 0:
            return False
        return is_exact_tag_ref_json(run.stdout, tag)

    async def probe_tag_ref(self, tag: TagName) -> TagRefProbe:
        run = await self._run(ApiGetTagRefRequest(tag=tag))
        exists = run.returncode == 0
        return TagRefProbe(
            exists=exists,
            not_found=(not exists) and is_not_found_output(run.stdout, run.stderr),
            returncode=run.returncode,
            stdout=redact_sensitive(run.stdout),
            stderr=redact_sensitive(run.stderr),
        )

    async def find_release(self, tag: TagName) -> ReleaseViewRecord | None:
        """The release with its assets, drafts included, or None if there is none.

        Only "not found" means none. GitHub allows several drafts for one tag, so
        a caller that took another error for "none" could create a second one.
        """
        run = await self._run(
            ViewReleaseRequest(
                tag=tag,
                json_fields=(ReleaseJsonField.IS_DRAFT, ReleaseJsonField.ASSETS),
            )
        )
        if run.returncode == 0:
            return parse_release_view(run.stdout)
        if is_not_found_output(run.stdout, run.stderr):
            return None
        detail = (run.stderr or run.stdout).strip() or f"exit {run.returncode}"
        raise AsyncGitHubError(
            classify_github_exit_kind(detail),
            "view_release",
            detail,
            returncode=run.returncode,
            partial=run.outcome.partial,
        )

    async def view_release(
        self,
        tag: TagName,
        *,
        json_fields: Sequence[ReleaseJsonField] = (
            ReleaseJsonField.ASSETS,
            ReleaseJsonField.IS_DRAFT,
        ),
    ) -> ReleaseViewRecord:
        raw = await self._run_ok(
            ViewReleaseRequest(tag=tag, json_fields=tuple(json_fields))
        )
        return parse_release_view(raw)

    async def view_release_optional(
        self,
        tag: TagName,
        *,
        json_fields: Sequence[ReleaseJsonField] = (
            ReleaseJsonField.IS_DRAFT,
            ReleaseJsonField.ASSETS,
        ),
    ) -> ReleaseViewRecord | None:
        run = await self._run(
            ViewReleaseRequest(tag=tag, json_fields=tuple(json_fields))
        )
        if run.returncode != 0:
            return None
        return parse_release_view(run.stdout)

    async def download_release_asset(
        self,
        tag: TagName,
        pattern: AssetPattern,
        dest_dir: Path,
        *,
        clobber: bool = True,
    ) -> None:
        await self._run_ok(
            DownloadReleaseAssetRequest(
                tag=tag, pattern=pattern, dest_dir=dest_dir, clobber=clobber
            )
        )

    async def list_releases_ndjson(
        self, *, per_page: int = 100
    ) -> tuple[ReleaseSummaryRecord, ...]:
        raw = await self._run_ok(ApiListReleasesNdjsonRequest(per_page=per_page))
        return parse_releases_ndjson(raw)

    async def list_caches_raw(self, *, limit: int = 1000) -> str:
        return await self._run_ok(ListCachesRequest(limit=limit))

    async def list_caches(self, *, limit: int = 1000) -> tuple[CacheEntryRecord, ...]:
        return parse_cache_entries(await self.list_caches_raw(limit=limit))

    async def get_cache_usage_raw(self) -> str:
        return await self._run_ok(ApiGetCacheUsageRequest())

    async def get_cache_usage_bytes(self) -> int | None:
        return parse_cache_usage_bytes(await self.get_cache_usage_raw())

    async def list_run_artifact_ids(
        self, run_id: RunId, name: str
    ) -> tuple[ArtifactId, ...]:
        raw = await self._run_ok(ApiListRunArtifactsRequest(run_id=run_id))
        return parse_matching_artifact_ids(raw, name)

    async def download_run_artifact(
        self, run_id: RunId, name: str, dest_dir: Path
    ) -> None:
        await self._run_ok(
            DownloadRunArtifactRequest(run_id=run_id, name=name, dest_dir=dest_dir)
        )

    async def get_file_contents_raw(self, path: RepoRelPath, ref: GitRef) -> str:
        return await self._run_ok(ApiGetFileContentsRequest(path=path, ref=ref))

    async def get_pull_state(self, pull_number: IssueNumber) -> str:
        return await self._run_ok(ApiGetPullStateRequest(pull_number=pull_number))

    async def get_run(self, run_id: RunId) -> ActionRunRecord:
        raw = await self._run_ok(ApiGetRunRequest(run_id=run_id))
        return parse_action_run_record(
            parse_json_object("api_get_run", raw), operation="api_get_run"
        )

    async def paginate_repo_runs(
        self,
        *,
        head_sha: str | None = None,
        event: WorkflowEventFilter | None = None,
        created: str | None = None,
        per_page: int = 100,
    ) -> tuple[ActionRunRecord, ...]:
        page = 1
        expected: int | None = None
        seen_ids: set[int] = set()
        collected: list[ActionRunRecord] = []
        while True:
            raw = await self._run_ok(
                ApiListRepoRunsRequest(
                    head_sha=head_sha,
                    event=event,
                    created=created,
                    per_page=per_page,
                    page=page,
                )
            )
            doc = parse_json_object("api_list_repo_runs", raw)
            expected = validate_page_count(
                "api_list_repo_runs", doc, expected, enforce_search_cap=True
            )
            raw_items = parse_json_list("api_list_repo_runs", doc.get("workflow_runs"))
            for item in raw_items:
                rec = parse_action_run_record(item, operation="api_list_repo_runs")
                if rec.run_id in seen_ids:
                    raise AsyncGitHubError(
                        AsyncGitHubErrorKind.PAGINATION_ERROR,
                        "api_list_repo_runs",
                        f"duplicate paginated run ID {rec.run_id}",
                    )
                seen_ids.add(rec.run_id)
                collected.append(rec)
            if len(raw_items) < per_page:
                if len(collected) != expected:
                    raise AsyncGitHubError(
                        AsyncGitHubErrorKind.PAGINATION_ERROR,
                        "api_list_repo_runs",
                        f"incomplete inventory ({len(collected)}/{expected})",
                    )
                return tuple(collected)
            page += 1

    async def pr_checks(self, pr: PrSelector) -> tuple[PrCheckRecord, ...]:
        """Inspect PR checks; returns ``()`` when GitHub reports none yet."""
        run = await self._run(PrChecksRequest(pr=pr))
        if run.returncode != 0 and not run.stdout.strip():
            if "no checks reported" in run.stderr:
                return ()
            detail = (run.stderr or run.stdout).strip() or f"exit {run.returncode}"
            raise AsyncGitHubError(
                classify_github_exit_kind(detail),
                "pr_checks",
                detail,
                returncode=run.returncode,
                partial=run.outcome.partial,
            )
        return parse_pr_checks(run.stdout)

    async def pr_head_sha(self, pr: PrSelector) -> CommitId:
        """Resolve a PR's head commit OID."""
        raw = (await self._run_ok(PrHeadShaRequest(pr=pr))).strip()
        try:
            return CommitId(raw)
        except ValueError as exc:
            raise AsyncGitHubError(
                AsyncGitHubErrorKind.MALFORMED_RESPONSE,
                "pr_head_sha",
                f"invalid PR head SHA: {raw!r}",
            ) from exc

    async def list_commit_runs(
        self, commit: CommitId, *, limit: int = 100
    ) -> tuple[CommitRunRecord, ...]:
        """List workflow runs associated with ``commit``."""
        raw = await self._run_ok(ListCommitRunsRequest(commit=commit, limit=limit))
        return parse_commit_runs(raw)

    async def paginate_run_attempt_jobs(
        self, run_id: RunId, attempt: RunAttempt, *, per_page: int = 100
    ) -> tuple[JobRecord, ...]:
        page = 1
        expected: int | None = None
        seen_ids: set[int] = set()
        collected: list[JobRecord] = []
        while True:
            raw = await self._run_ok(
                ApiListRunAttemptJobsRequest(
                    run_id=run_id, attempt=attempt, per_page=per_page, page=page
                )
            )
            doc = parse_json_object("api_list_run_attempt_jobs", raw)
            expected = validate_page_count(
                "api_list_run_attempt_jobs",
                doc,
                expected,
                enforce_search_cap=False,
            )
            raw_items = parse_json_list("api_list_run_attempt_jobs", doc.get("jobs"))
            for item in raw_items:
                rec = parse_job_record("api_list_run_attempt_jobs", item)
                if rec.job_id is not None:
                    if rec.job_id in seen_ids:
                        raise AsyncGitHubError(
                            AsyncGitHubErrorKind.PAGINATION_ERROR,
                            "api_list_run_attempt_jobs",
                            f"duplicate paginated job ID {rec.job_id}",
                        )
                    seen_ids.add(rec.job_id)
                collected.append(rec)
            if len(raw_items) < per_page:
                if len(collected) != expected:
                    raise AsyncGitHubError(
                        AsyncGitHubErrorKind.PAGINATION_ERROR,
                        "api_list_run_attempt_jobs",
                        f"incomplete inventory ({len(collected)}/{expected})",
                    )
                return tuple(collected)
            page += 1


class AsyncGitHubMutationClient:
    """Awaitable explicit mutating GitHub CLI client separated from read probes."""

    def __init__(
        self,
        options: AsyncGhOptions | None = None,
        *,
        transport: AsyncCommandTransport | None = None,
    ) -> None:
        self._manifest = AsyncGitHubManifest(options)
        self._transport: AsyncCommandTransport = transport or default_async_transport

    @property
    def manifest(self) -> AsyncGitHubManifest:
        return self._manifest

    async def _run(self, request: AsyncGhMutationRequest) -> _CompletedGhRun:
        plan = self._manifest.render_mutation(request)
        outcome = await self._transport(plan)
        returncode = _check_transport_outcome(plan.operation, outcome)
        stdout = outcome.stdout.decode("utf-8", errors="replace")
        stderr = outcome.stderr.decode("utf-8", errors="replace")
        return _CompletedGhRun(
            returncode=returncode,
            stdout=stdout,
            stderr=stderr,
            outcome=outcome,
        )

    async def _run_ok(self, request: AsyncGhMutationRequest) -> str:
        plan = self._manifest.render_mutation(request)
        outcome = await self._transport(plan)
        returncode = _check_transport_outcome(plan.operation, outcome)
        stdout = _decode_utf8(plan.operation, outcome.stdout)
        stderr = outcome.stderr.decode("utf-8", errors="replace")
        if returncode != 0:
            detail = (stderr or stdout).strip() or f"exit {returncode}"
            raise AsyncGitHubError(
                classify_github_exit_kind(detail),
                plan.operation,
                detail,
                returncode=returncode,
                partial=outcome.partial,
            )
        return stdout

    async def _to_outcome(self, request: AsyncGhMutationRequest) -> MutationOutcome:
        run = await self._run(request)
        return MutationOutcome(
            ok=run.returncode == 0,
            returncode=run.returncode,
            stdout=redact_sensitive(run.stdout),
            stderr=redact_sensitive(run.stderr),
        )

    async def dispatch_workflow(
        self,
        workflow: WorkflowFile,
        ref: GitRef,
        inputs: Sequence[WorkflowInput] = (),
    ) -> None:
        await self._run_ok(
            DispatchWorkflowRequest(workflow=workflow, ref=ref, inputs=tuple(inputs))
        )

    async def create_issue(self, title: str, body: str) -> IssueNumber:
        stdout = await self._run_ok(CreateIssueRequest(title=title, body=body))
        return parse_created_issue_number(stdout)

    async def comment_issue(self, issue: IssueNumber, body: str) -> None:
        await self._run_ok(CommentIssueRequest(issue=issue, body=body))

    async def close_issue(self, issue: IssueNumber, comment: str | None = None) -> None:
        await self._run_ok(CloseIssueRequest(issue=issue, comment=comment))

    async def create_tag_ref(
        self, tag: TagName, sha: CommitId | GitRef
    ) -> MutationOutcome:
        return await self._to_outcome(CreateTagRefRequest(tag=tag, sha=sha))

    async def create_release(
        self,
        tag: TagName,
        *,
        title: str,
        target_sha: CommitId | GitRef,
        assets: Sequence[Path],
        draft: bool = True,
        generate_notes: bool = True,
        prerelease: bool = False,
        latest: bool | None = None,
        notes: str | None = None,
    ) -> MutationOutcome:
        return await self._to_outcome(
            CreateReleaseRequest(
                tag=tag,
                title=title,
                target_sha=target_sha,
                assets=tuple(assets),
                draft=draft,
                generate_notes=generate_notes,
                prerelease=prerelease,
                latest=latest,
                notes=notes,
            )
        )

    async def upload_release_assets(
        self, tag: TagName, assets: Sequence[Path], *, clobber: bool = True
    ) -> MutationOutcome:
        return await self._to_outcome(
            UploadReleaseAssetsRequest(tag=tag, assets=tuple(assets), clobber=clobber)
        )

    async def publish_release(
        self,
        tag: TagName,
        *,
        prerelease: bool = False,
        latest: bool | None = None,
    ) -> MutationOutcome:
        return await self._to_outcome(
            PublishReleaseRequest(tag=tag, prerelease=prerelease, latest=latest)
        )

    async def delete_release(
        self,
        tag: TagName,
        *,
        yes: bool = True,
        cleanup_tag: bool = True,
    ) -> MutationOutcome:
        return await self._to_outcome(
            DeleteReleaseRequest(tag=tag, yes=yes, cleanup_tag=cleanup_tag)
        )

    async def delete_cache(self, cache_id: CacheId) -> MutationOutcome:
        return await self._to_outcome(DeleteCacheRequest(cache_id=cache_id))

    async def cancel_run(self, run_id: RunId) -> MutationOutcome:
        """Cancel an in-flight workflow run via ``gh run cancel``."""
        return await self._to_outcome(CancelRunRequest(run_id=run_id))

    async def delete_artifact(self, artifact_id: ArtifactId) -> None:
        await self._run_ok(ApiDeleteArtifactRequest(artifact_id=artifact_id))


__all__ = [
    "AsyncGhOptions",
    "AsyncGitHubError",
    "AsyncGitHubErrorKind",
    "AsyncGitHubManifest",
    "AsyncGitHubMutationClient",
    "AsyncGitHubReadClient",
    "CommitRunRecord",
    "PrCheckRecord",
]
