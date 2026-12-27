"""Repository-bound typed Python GitHub clients (read-only vs mutations) (#5513).

Zero ``gh`` argv assembly lives here: every command is rendered exclusively by
``github_manifest.GitHubManifest`` and decoded immediately into frozen records.
"""

# pyright: strict, reportUnnecessaryComparison=error, reportUnnecessaryContains=error, reportMatchNotExhaustive=error

from __future__ import annotations

import json
import re
from collections.abc import Mapping, Sequence
from dataclasses import dataclass
from enum import Enum
from pathlib import Path
from typing import cast

from ._transport import (
    CommandTransport,
    ProcessOutput,
    default_transport,
    redact_sensitive,
)
from .git_manifest import CommitId, TagName
from .github_manifest import (
    ApiGetRunRequest,
    ApiGetTagRefRequest,
    ApiListRepoRunsRequest,
    ApiListRunAttemptJobsRequest,
    CloseIssueRequest,
    CommentIssueRequest,
    CreateIssueRequest,
    CreateReleaseRequest,
    CreateTagRefRequest,
    DispatchWorkflowRequest,
    GhMutationRequest,
    GhOptions,
    GhReadRequest,
    GitHubManifest,
    GitRef,
    IssueNumber,
    IssueStateFilter,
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
)

_AUTH_HINT_RE = re.compile(
    r"(?i)\b(?:401|403|forbidden|unauthorized|authentication|bad credentials|not logged into)\b"
)
_NOT_FOUND_HINT_RE = re.compile(r"(?i)\b(?:404|not found|could not find)\b")
_ISSUE_URL_NUM_RE = re.compile(r"/issues/([1-9][0-9]*)/?$")
_ACTIONS_SEARCH_CAP = 1000


class GitHubErrorKind(Enum):
    """Typed failure classification for GitHub CLI operations."""

    INVALID_INPUT = "invalid-input"
    UNAVAILABLE = "unavailable"
    TIMEOUT = "timeout"
    ACCESS_DENIED = "access-denied"
    NOT_FOUND = "not-found"
    EXIT_ERROR = "exit-error"
    MALFORMED_RESPONSE = "malformed-response"
    PAGINATION_ERROR = "pagination-error"


class GitHubError(Exception):
    """Structured, redacted error raised by typed GitHub clients."""

    def __init__(
        self,
        kind: GitHubErrorKind,
        operation: str,
        detail: str,
        *,
        returncode: int | None = None,
    ) -> None:
        self.kind = kind
        self.operation = operation
        self.returncode = returncode
        self.detail = redact_sensitive(detail)
        super().__init__(f"gh {operation} failed ({self.detail})")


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


# stringly: edge
def parse_run_status(raw: object) -> RunStatus:
    if not isinstance(raw, str):
        return RunStatus.OTHER
    normalized = raw.strip().lower()
    for member in RunStatus:
        if member is not RunStatus.OTHER and member.value == normalized:
            return member
    return RunStatus.OTHER


# stringly: edge
def parse_run_conclusion(raw: object) -> RunConclusion:
    if raw is None:
        return RunConclusion.EMPTY
    if not isinstance(raw, str):
        return RunConclusion.OTHER
    normalized = raw.strip().lower()
    for member in RunConclusion:
        if member is not RunConclusion.OTHER and member.value == normalized:
            return member
    return RunConclusion.OTHER


def _classify_exit_kind(detail: str) -> GitHubErrorKind:
    if _AUTH_HINT_RE.search(detail):
        return GitHubErrorKind.ACCESS_DENIED
    if _NOT_FOUND_HINT_RE.search(detail):
        return GitHubErrorKind.NOT_FOUND
    return GitHubErrorKind.EXIT_ERROR


def _check_transport_health(operation: str, out: ProcessOutput) -> None:
    if out.missing_executable:
        raise GitHubError(
            GitHubErrorKind.UNAVAILABLE,
            operation,
            out.stderr or "gh executable not found on PATH",
            returncode=out.returncode,
        )
    if out.timed_out:
        raise GitHubError(
            GitHubErrorKind.TIMEOUT,
            operation,
            out.stderr or "gh command timed out",
            returncode=out.returncode,
        )


def _require_ok(operation: str, out: ProcessOutput) -> ProcessOutput:
    _check_transport_health(operation, out)
    if out.returncode != 0:
        detail = (out.stderr or out.stdout).strip() or f"exit {out.returncode}"
        raise GitHubError(
            _classify_exit_kind(detail),
            operation,
            detail,
            returncode=out.returncode,
        )
    return out


def _parse_json(operation: str, raw: str) -> object:
    try:
        return json.loads(raw)
    except json.JSONDecodeError as exc:
        raise GitHubError(
            GitHubErrorKind.MALFORMED_RESPONSE,
            operation,
            f"invalid JSON payload: {exc.msg}",
        ) from exc


class _JsonObject(dict[str, object]):
    """Internal typed JSON object wrapper at the wire-decoding boundary (PY-002)."""


def _as_mapping(operation: str, obj: object) -> _JsonObject:
    if not isinstance(obj, Mapping):
        raise GitHubError(
            GitHubErrorKind.MALFORMED_RESPONSE,
            operation,
            f"expected JSON object, got {type(obj).__name__}",
        )
    raw_map = cast(Mapping[object, object], obj)
    return _JsonObject({k: v for k, v in raw_map.items() if isinstance(k, str)})


def _as_list(operation: str, obj: object) -> Sequence[object]:
    if not isinstance(obj, list):
        raise GitHubError(
            GitHubErrorKind.MALFORMED_RESPONSE,
            operation,
            f"expected JSON array, got {type(obj).__name__}",
        )
    return cast(list[object], obj)


def _opt_str(mapping: _JsonObject, key: str) -> str:
    val = mapping.get(key)
    return val if isinstance(val, str) else ""


def _req_positive_int(operation: str, mapping: _JsonObject, key: str) -> int:
    val = mapping.get(key)
    if isinstance(val, bool) or not isinstance(val, int) or val <= 0:
        raise GitHubError(
            GitHubErrorKind.MALFORMED_RESPONSE,
            operation,
            f"missing or invalid integer field {key!r}",
        )
    return val


def parse_workflow_run_summaries(raw: str) -> tuple[WorkflowRunSummary, ...]:
    """Decode ``gh run list --json`` array into immutable ``WorkflowRunSummary`` items."""
    items = _as_list("list_workflow_runs", _parse_json("list_workflow_runs", raw))
    out: list[WorkflowRunSummary] = []
    for entry in items:
        row = _as_mapping("list_workflow_runs", entry)
        out.append(
            WorkflowRunSummary(
                run_id=_req_positive_int("list_workflow_runs", row, "databaseId"),
                status=parse_run_status(row.get("status")),
                conclusion=parse_run_conclusion(row.get("conclusion")),
                display_title=_opt_str(row, "displayTitle"),
                created_at=_opt_str(row, "createdAt"),
            )
        )
    return tuple(out)


def _parse_job_mapping(operation: str, row: _JsonObject) -> JobRecord:
    raw_id = row.get("id")
    job_id = (
        raw_id
        if isinstance(raw_id, int) and not isinstance(raw_id, bool) and raw_id > 0
        else None
    )
    raw_labels = row.get("labels")
    labels: tuple[str, ...] = ()
    if isinstance(raw_labels, list):
        labels = tuple(
            str(item)
            for item in cast(list[object], raw_labels)
            if isinstance(item, str)
        )
    started = row.get("started_at")
    completed = row.get("completed_at")
    return JobRecord(
        name=_opt_str(row, "name"),
        status=parse_run_status(row.get("status")),
        conclusion=parse_run_conclusion(row.get("conclusion")),
        job_id=job_id,
        started_at=started if isinstance(started, str) else None,
        completed_at=completed if isinstance(completed, str) else None,
        labels=labels,
    )


def parse_run_jobs(raw: str) -> tuple[JobRecord, ...]:
    """Decode ``gh run view --json jobs`` payload into immutable ``JobRecord`` items."""
    doc = _as_mapping("view_run_jobs", _parse_json("view_run_jobs", raw))
    jobs_obj = doc.get("jobs")
    if jobs_obj is None:
        return ()
    jobs = _as_list("view_run_jobs", jobs_obj)
    return tuple(
        _parse_job_mapping("view_run_jobs", _as_mapping("view_run_jobs", entry))
        for entry in jobs
    )


def parse_issue_summaries(raw: str) -> tuple[IssueSummary, ...]:
    """Decode ``gh issue list --json`` array into immutable ``IssueSummary`` items."""
    items = _as_list("list_issues", _parse_json("list_issues", raw))
    out: list[IssueSummary] = []
    for entry in items:
        row = _as_mapping("list_issues", entry)
        out.append(
            IssueSummary(
                number=_req_positive_int("list_issues", row, "number"),
                title=_opt_str(row, "title"),
                html_url=_opt_str(row, "html_url"),
            )
        )
    return tuple(out)


def parse_action_run_record(
    raw_obj: object, *, operation: str = "api_get_run"
) -> ActionRunRecord:
    """Decode one Actions REST API workflow_run JSON object into ``ActionRunRecord``."""
    row = _as_mapping(operation, raw_obj)
    raw_wf_id = row.get("workflow_id")
    wf_id = (
        raw_wf_id
        if isinstance(raw_wf_id, int) and not isinstance(raw_wf_id, bool)
        else None
    )
    raw_attempt = row.get("run_attempt")
    attempt = (
        raw_attempt
        if isinstance(raw_attempt, int)
        and not isinstance(raw_attempt, bool)
        and raw_attempt > 0
        else 1
    )
    return ActionRunRecord(
        run_id=_req_positive_int(operation, row, "id"),
        workflow_id=wf_id,
        name=_opt_str(row, "name"),
        display_title=_opt_str(row, "display_title"),
        event=_opt_str(row, "event"),
        path=_opt_str(row, "path"),
        head_sha=_opt_str(row, "head_sha"),
        status=parse_run_status(row.get("status")),
        conclusion=parse_run_conclusion(row.get("conclusion")),
        html_url=_opt_str(row, "html_url"),
        created_at=_opt_str(row, "created_at"),
        run_attempt=attempt,
    )


def _parse_created_issue_number(stdout: str) -> IssueNumber:
    match = _ISSUE_URL_NUM_RE.search(stdout.strip())
    if match is None:
        raise GitHubError(
            GitHubErrorKind.MALFORMED_RESPONSE,
            "create_issue",
            f"expected issue URL from gh issue create, got {stdout.strip()!r}",
        )
    return IssueNumber(int(match.group(1)))


class GitHubReadClient:
    """Repository-bound read-only GitHub Actions/issues/releases client."""

    def __init__(
        self,
        options: GhOptions,
        *,
        transport: CommandTransport = default_transport,
    ) -> None:
        self._manifest = GitHubManifest(options)
        self._transport = transport

    @property
    def manifest(self) -> GitHubManifest:
        return self._manifest

    def _execute(self, request: GhReadRequest) -> ProcessOutput:
        return self._transport(self._manifest.render_read(request))

    def list_workflow_runs(
        self,
        workflow: WorkflowFile,
        *,
        event: WorkflowEventFilter | None = None,
        limit: int = 50,
    ) -> tuple[WorkflowRunSummary, ...]:
        out = _require_ok(
            "list_workflow_runs",
            self._execute(
                ListWorkflowRunsRequest(workflow=workflow, event=event, limit=limit)
            ),
        )
        return parse_workflow_run_summaries(out.stdout)

    def view_run_jobs(self, run_id: RunId) -> tuple[JobRecord, ...]:
        out = _require_ok(
            "view_run_jobs", self._execute(ViewRunJobsRequest(run_id=run_id))
        )
        return parse_run_jobs(out.stdout)

    def list_issues(
        self,
        *,
        state: IssueStateFilter = IssueStateFilter.OPEN,
        limit: int | None = 100,
        search: str | None = None,
    ) -> tuple[IssueSummary, ...]:
        out = _require_ok(
            "list_issues",
            self._execute(ListIssuesRequest(state=state, limit=limit, search=search)),
        )
        return parse_issue_summaries(out.stdout)

    def tag_ref_exists(self, tag: TagName) -> bool:
        out = self._execute(ApiGetTagRefRequest(tag=tag))
        _check_transport_health("api_get_tag_ref", out)
        if out.returncode != 0:
            return False
        try:
            doc: object = json.loads(out.stdout)
        except json.JSONDecodeError:
            return False
        return (
            isinstance(doc, dict)
            and cast(dict[str, object], doc).get("ref") == f"refs/tags/{tag.value}"
        )

    def release_exists(self, tag: TagName) -> bool:
        out = self._execute(ViewReleaseRequest(tag=tag))
        _check_transport_health("view_release", out)
        return out.returncode == 0

    def get_run(self, run_id: RunId) -> ActionRunRecord:
        out = _require_ok("api_get_run", self._execute(ApiGetRunRequest(run_id=run_id)))
        return parse_action_run_record(
            _parse_json("api_get_run", out.stdout), operation="api_get_run"
        )

    def paginate_repo_runs(
        self,
        *,
        head_sha: str | None = None,
        event: WorkflowEventFilter | None = None,
        created: str | None = None,
        per_page: int = 100,
    ) -> tuple[ActionRunRecord, ...]:
        """Fetch every page of ``actions/runs`` with strict inventory checks."""
        page = 1
        expected: int | None = None
        seen_ids: set[int] = set()
        collected: list[ActionRunRecord] = []
        while True:
            out = _require_ok(
                "api_list_repo_runs",
                self._execute(
                    ApiListRepoRunsRequest(
                        head_sha=head_sha,
                        event=event,
                        created=created,
                        per_page=per_page,
                        page=page,
                    )
                ),
            )
            doc = _as_mapping(
                "api_list_repo_runs", _parse_json("api_list_repo_runs", out.stdout)
            )
            count = _validate_page_count(
                "api_list_repo_runs", doc, expected, enforce_search_cap=True
            )
            expected = count
            raw_items = _as_list("api_list_repo_runs", doc.get("workflow_runs"))
            for item in raw_items:
                rec = parse_action_run_record(item, operation="api_list_repo_runs")
                if rec.run_id in seen_ids:
                    raise GitHubError(
                        GitHubErrorKind.PAGINATION_ERROR,
                        "api_list_repo_runs",
                        f"duplicate paginated run ID {rec.run_id}",
                    )
                seen_ids.add(rec.run_id)
                collected.append(rec)
            if len(raw_items) < per_page:
                if len(collected) != expected:
                    raise GitHubError(
                        GitHubErrorKind.PAGINATION_ERROR,
                        "api_list_repo_runs",
                        f"incomplete inventory ({len(collected)}/{expected})",
                    )
                return tuple(collected)
            page += 1

    def paginate_run_attempt_jobs(
        self, run_id: RunId, attempt: RunAttempt, *, per_page: int = 100
    ) -> tuple[JobRecord, ...]:
        """Fetch every page of jobs for a run attempt with strict inventory checks."""
        page = 1
        expected: int | None = None
        seen_ids: set[int] = set()
        collected: list[JobRecord] = []
        while True:
            out = _require_ok(
                "api_list_run_attempt_jobs",
                self._execute(
                    ApiListRunAttemptJobsRequest(
                        run_id=run_id,
                        attempt=attempt,
                        per_page=per_page,
                        page=page,
                    )
                ),
            )
            doc = _as_mapping(
                "api_list_run_attempt_jobs",
                _parse_json("api_list_run_attempt_jobs", out.stdout),
            )
            count = _validate_page_count(
                "api_list_run_attempt_jobs", doc, expected, enforce_search_cap=False
            )
            expected = count
            raw_items = _as_list("api_list_run_attempt_jobs", doc.get("jobs"))
            for item in raw_items:
                rec = _parse_job_mapping(
                    "api_list_run_attempt_jobs",
                    _as_mapping("api_list_run_attempt_jobs", item),
                )
                if rec.job_id is not None:
                    if rec.job_id in seen_ids:
                        raise GitHubError(
                            GitHubErrorKind.PAGINATION_ERROR,
                            "api_list_run_attempt_jobs",
                            f"duplicate paginated job ID {rec.job_id}",
                        )
                    seen_ids.add(rec.job_id)
                collected.append(rec)
            if len(raw_items) < per_page:
                if len(collected) != expected:
                    raise GitHubError(
                        GitHubErrorKind.PAGINATION_ERROR,
                        "api_list_run_attempt_jobs",
                        f"incomplete inventory ({len(collected)}/{expected})",
                    )
                return tuple(collected)
            page += 1


def _validate_page_count(
    operation: str,
    doc: _JsonObject,
    expected: int | None,
    *,
    enforce_search_cap: bool,
) -> int:
    count = doc.get("total_count")
    if isinstance(count, bool) or not isinstance(count, int) or count < 0:
        raise GitHubError(
            GitHubErrorKind.MALFORMED_RESPONSE,
            operation,
            "missing or invalid total_count",
        )
    if enforce_search_cap and count >= _ACTIONS_SEARCH_CAP:
        raise GitHubError(
            GitHubErrorKind.PAGINATION_ERROR,
            operation,
            "search reaches GitHub's 1000-run limit; narrow the time range",
        )
    if expected is not None and count != expected:
        raise GitHubError(
            GitHubErrorKind.PAGINATION_ERROR,
            operation,
            f"inventory changed during pagination ({expected} -> {count})",
        )
    return count


class GitHubMutationClient:
    """Explicit mutating GitHub client separated from read-only probes."""

    def __init__(
        self,
        options: GhOptions,
        *,
        transport: CommandTransport = default_transport,
    ) -> None:
        self._manifest = GitHubManifest(options)
        self._transport = transport

    @property
    def manifest(self) -> GitHubManifest:
        return self._manifest

    def _execute(self, request: GhMutationRequest) -> ProcessOutput:
        return self._transport(self._manifest.render_mutation(request))

    def _to_outcome(self, operation: str, out: ProcessOutput) -> MutationOutcome:
        _check_transport_health(operation, out)
        return MutationOutcome(
            ok=out.returncode == 0,
            returncode=out.returncode,
            stdout=redact_sensitive(out.stdout),
            stderr=redact_sensitive(out.stderr),
        )

    def dispatch_workflow(
        self,
        workflow: WorkflowFile,
        ref: GitRef,
        inputs: Sequence[WorkflowInput] = (),
    ) -> None:
        _require_ok(
            "dispatch_workflow",
            self._execute(
                DispatchWorkflowRequest(
                    workflow=workflow, ref=ref, inputs=tuple(inputs)
                )
            ),
        )

    def create_issue(self, title: str, body: str) -> IssueNumber:
        out = _require_ok(
            "create_issue",
            self._execute(CreateIssueRequest(title=title, body=body)),
        )
        return _parse_created_issue_number(out.stdout)

    def comment_issue(self, issue: IssueNumber, body: str) -> None:
        _require_ok(
            "comment_issue",
            self._execute(CommentIssueRequest(issue=issue, body=body)),
        )

    def close_issue(self, issue: IssueNumber, comment: str | None = None) -> None:
        _require_ok(
            "close_issue",
            self._execute(CloseIssueRequest(issue=issue, comment=comment)),
        )

    def create_tag_ref(self, tag: TagName, sha: CommitId | GitRef) -> MutationOutcome:
        return self._to_outcome(
            "create_tag_ref", self._execute(CreateTagRefRequest(tag=tag, sha=sha))
        )

    def create_release(
        self,
        tag: TagName,
        *,
        title: str,
        target_sha: CommitId | GitRef,
        assets: Sequence[Path],
        draft: bool = True,
        generate_notes: bool = True,
    ) -> MutationOutcome:
        return self._to_outcome(
            "create_release",
            self._execute(
                CreateReleaseRequest(
                    tag=tag,
                    title=title,
                    target_sha=target_sha,
                    assets=tuple(assets),
                    draft=draft,
                    generate_notes=generate_notes,
                )
            ),
        )

    def upload_release_assets(
        self, tag: TagName, assets: Sequence[Path], *, clobber: bool = True
    ) -> MutationOutcome:
        return self._to_outcome(
            "upload_release_assets",
            self._execute(
                UploadReleaseAssetsRequest(
                    tag=tag, assets=tuple(assets), clobber=clobber
                )
            ),
        )

    def publish_release(self, tag: TagName) -> MutationOutcome:
        return self._to_outcome(
            "publish_release", self._execute(PublishReleaseRequest(tag=tag))
        )


__all__ = [
    "ActionRunRecord",
    "GhOptions",
    "GitHubError",
    "GitHubErrorKind",
    "GitHubManifest",
    "GitHubMutationClient",
    "GitHubReadClient",
    "GitRef",
    "IssueNumber",
    "IssueStateFilter",
    "IssueSummary",
    "JobRecord",
    "MutationOutcome",
    "ReleaseJsonField",
    "RepoSlug",
    "RunAttempt",
    "RunConclusion",
    "RunId",
    "RunStatus",
    "WorkflowEventFilter",
    "WorkflowFile",
    "WorkflowInput",
    "WorkflowRunSummary",
    "parse_action_run_record",
    "parse_issue_summaries",
    "parse_run_conclusion",
    "parse_run_jobs",
    "parse_run_status",
    "parse_workflow_run_summaries",
]
