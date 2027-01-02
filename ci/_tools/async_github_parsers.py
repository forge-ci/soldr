"""Pure JSON and text decoders for async GitHub CLI responses (soldr#5723, #5659).

Contains zero subprocess calls and zero filesystem I/O. Raises
``AsyncGitHubError`` on malformed wire payloads or pagination invariant breaks.
"""

# pyright: strict, reportUnnecessaryComparison=error, reportUnnecessaryContains=error, reportMatchNotExhaustive=error

from __future__ import annotations

import json
import re
from collections.abc import Mapping
from typing import Any, cast

from .async_git_types import CommitId, TagName
from .async_github_types import (
    ActionRunRecord,
    ArtifactId,
    AsyncGitHubError,
    AsyncGitHubErrorKind,
    CacheEntryRecord,
    CommitRunRecord,
    IssueNumber,
    IssueSummary,
    JobRecord,
    PrCheckRecord,
    ReleaseAssetRecord,
    ReleaseSummaryRecord,
    ReleaseViewRecord,
    RunConclusion,
    RunId,
    RunStatus,
    WorkflowRunSummary,
)

_AUTH_HINT_RE = re.compile(
    r"(?i)\b(?:401|403|forbidden|unauthorized|authentication|bad credentials|not logged into)\b"
)
_NOT_FOUND_HINT_RE = re.compile(
    r"(?i)\b(?:404|not found|could not find)\b|\"status\"\s*:\s*\"404\""
)
_ISSUE_URL_NUM_RE = re.compile(r"/issues/([1-9][0-9]*)/?$")
_ACTIONS_SEARCH_CAP = 1000


class _JsonObject(dict[str, object]):
    """Internal typed JSON object wrapper at the wire-decoding boundary (PY-002)."""


class _JsonList(list[object]):
    """Internal typed JSON array wrapper at the wire-decoding boundary (PY-002)."""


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


def classify_github_exit_kind(detail: str) -> AsyncGitHubErrorKind:
    if _AUTH_HINT_RE.search(detail):
        return AsyncGitHubErrorKind.ACCESS_DENIED
    if _NOT_FOUND_HINT_RE.search(detail):
        return AsyncGitHubErrorKind.NOT_FOUND
    return AsyncGitHubErrorKind.EXIT_ERROR


# pyrighter: edge
def is_exact_tag_ref_json(raw: str, tag: TagName) -> bool:
    """Return True only when ``raw`` decodes to an exact ``refs/tags/<tag>`` object."""
    try:
        doc: object = json.loads(raw)
    except json.JSONDecodeError:
        return False
    return (
        isinstance(doc, dict)
        and cast(dict[str, object], doc).get("ref") == f"refs/tags/{tag.value}"
    )


def parse_tag_ref_commit(raw: str, tag: TagName) -> CommitId:
    """The commit that the ref JSON of ``tag`` points at.

    An annotated tag names a tag object instead, which is an error here:
    release tags are created as plain refs.
    """
    operation = "api_get_tag_ref"
    doc = parse_json_object(operation, raw)
    target = _as_mapping(operation, doc.get("object"))
    sha = target.get("sha")
    if (
        doc.get("ref") != f"refs/tags/{tag.value}"
        or target.get("type") != "commit"
        or not isinstance(sha, str)
    ):
        raise AsyncGitHubError(
            AsyncGitHubErrorKind.MALFORMED_RESPONSE,
            operation,
            f"cannot tell which commit tag {tag.value} points at",
        )
    try:
        return CommitId(sha)
    except ValueError as exc:
        raise AsyncGitHubError(
            AsyncGitHubErrorKind.MALFORMED_RESPONSE, operation, str(exc)
        ) from exc


def is_not_found_output(stdout: str, stderr: str) -> bool:
    return _NOT_FOUND_HINT_RE.search(f"{stderr}\n{stdout}") is not None


# pyrighter: edge
def parse_json_object(operation: str, raw: str) -> _JsonObject:
    """Decode JSON text expected to be a JSON object."""
    try:
        loaded: object = json.loads(raw)
    except json.JSONDecodeError as exc:
        raise AsyncGitHubError(
            AsyncGitHubErrorKind.MALFORMED_RESPONSE,
            operation,
            f"invalid JSON payload: {exc.msg}",
        ) from exc
    return _as_mapping(operation, loaded)


# pyrighter: edge
def _parse_json_array(operation: str, raw: str) -> _JsonList:
    try:
        loaded: object = json.loads(raw)
    except json.JSONDecodeError as exc:
        raise AsyncGitHubError(
            AsyncGitHubErrorKind.MALFORMED_RESPONSE,
            operation,
            f"invalid JSON payload: {exc.msg}",
        ) from exc
    return _as_list(operation, loaded)


def _as_mapping(operation: str, obj: object) -> _JsonObject:
    if not isinstance(obj, Mapping):
        raise AsyncGitHubError(
            AsyncGitHubErrorKind.MALFORMED_RESPONSE,
            operation,
            f"expected JSON object, got {type(obj).__name__}",
        )
    raw_map = cast(Mapping[object, object], obj)
    return _JsonObject({k: v for k, v in raw_map.items() if isinstance(k, str)})


def _as_list(operation: str, obj: object) -> _JsonList:
    if not isinstance(obj, list):
        raise AsyncGitHubError(
            AsyncGitHubErrorKind.MALFORMED_RESPONSE,
            operation,
            f"expected JSON array, got {type(obj).__name__}",
        )
    return _JsonList(cast(list[object], obj))


def _opt_str(mapping: _JsonObject, key: str) -> str:
    val = mapping.get(key)
    return val if isinstance(val, str) else ""


def _req_positive_int(operation: str, mapping: _JsonObject, key: str) -> int:
    val = mapping.get(key)
    if isinstance(val, bool) or not isinstance(val, int) or val <= 0:
        raise AsyncGitHubError(
            AsyncGitHubErrorKind.MALFORMED_RESPONSE,
            operation,
            f"missing or invalid integer field {key!r}",
        )
    return val


def parse_workflow_run_summaries(raw: str) -> tuple[WorkflowRunSummary, ...]:
    """Decode ``gh run list --json`` array into immutable ``WorkflowRunSummary`` items."""
    items = _parse_json_array("list_workflow_runs", raw)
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
    doc = parse_json_object("view_run_jobs", raw)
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
    items = _parse_json_array("list_issues", raw)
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


def parse_created_issue_number(stdout: str) -> IssueNumber:
    match = _ISSUE_URL_NUM_RE.search(stdout.strip())
    if match is None:
        raise AsyncGitHubError(
            AsyncGitHubErrorKind.MALFORMED_RESPONSE,
            "create_issue",
            f"expected issue URL from gh issue create, got {stdout.strip()!r}",
        )
    return IssueNumber(int(match.group(1)))


def parse_release_view(raw: str) -> ReleaseViewRecord:
    """Decode ``gh release view --json`` payload into ``ReleaseViewRecord``."""
    doc = parse_json_object("view_release", raw)
    raw_assets = doc.get("assets")
    assets: list[ReleaseAssetRecord] = []
    if raw_assets is not None:
        for entry in _as_list("view_release", raw_assets):
            row = _as_mapping("view_release", entry)
            raw_size = row.get("size")
            size = (
                raw_size
                if isinstance(raw_size, int) and not isinstance(raw_size, bool)
                else 0
            )
            algorithm, _, digest = _opt_str(row, "digest").partition(":")
            assets.append(
                ReleaseAssetRecord(
                    name=_opt_str(row, "name"),
                    size=size,
                    sha256=digest if algorithm == "sha256" else "",
                    complete=_opt_str(row, "state") == "uploaded",
                )
            )
    return ReleaseViewRecord(
        is_draft=bool(doc.get("isDraft", False)),
        assets=tuple(assets),
        tag_name=_opt_str(doc, "tagName"),
        url=_opt_str(doc, "url"),
    )


def parse_releases_ndjson(raw: str) -> tuple[ReleaseSummaryRecord, ...]:
    """Decode paginated NDJSON release summary lines."""
    items: list[ReleaseSummaryRecord] = []
    for line in raw.splitlines():
        stripped = line.strip()
        if not stripped:
            continue
        row = parse_json_object("api_list_releases_ndjson", stripped)
        items.append(
            ReleaseSummaryRecord(
                tag_name=_opt_str(row, "tag_name"),
                prerelease=bool(row.get("prerelease", False)),
                created_at=_opt_str(row, "created_at"),
            )
        )
    return tuple(items)


def parse_api_issues(raw: str) -> tuple[IssueSummary, ...]:
    """Decode REST ``repos/<repo>/issues`` array, excluding pull requests."""
    items = _parse_json_array("api_list_issues", raw)
    out: list[IssueSummary] = []
    for entry in items:
        row = _as_mapping("api_list_issues", entry)
        if "pull_request" in row:
            continue
        out.append(
            IssueSummary(
                number=_req_positive_int("api_list_issues", row, "number"),
                title=_opt_str(row, "title"),
                html_url=_opt_str(row, "html_url"),
            )
        )
    return tuple(out)


def parse_cache_entries(raw: str) -> tuple[CacheEntryRecord, ...]:
    """Decode ``gh cache list --json`` array into immutable ``CacheEntryRecord`` items."""
    items = _parse_json_array("list_caches", raw)
    out: list[CacheEntryRecord] = []
    for entry in items:
        row = _as_mapping("list_caches", entry)
        raw_id = row.get("id")
        cache_id = str(raw_id) if raw_id is not None else ""
        raw_size = row.get("sizeInBytes")
        size = (
            raw_size
            if isinstance(raw_size, int) and not isinstance(raw_size, bool)
            else 0
        )
        out.append(
            CacheEntryRecord(
                cache_id=cache_id,
                key=_opt_str(row, "key"),
                ref=_opt_str(row, "ref"),
                size_in_bytes=size,
                created_at=_opt_str(row, "createdAt"),
                last_accessed_at=_opt_str(row, "lastAccessedAt"),
            )
        )
    return tuple(out)


def parse_cache_usage_bytes(raw: str) -> int | None:
    """Decode ``actions/cache/usage`` JSON object into active cache bytes."""
    doc = parse_json_object("api_get_cache_usage", raw)
    value = doc.get("active_caches_size_in_bytes")
    if isinstance(value, int) and not isinstance(value, bool):
        return value
    return None


def parse_json_list(operation: str, obj: object) -> _JsonList:
    """Validate an already-parsed object is a JSON array."""
    return _as_list(operation, obj)


def parse_job_record(operation: str, obj: object) -> JobRecord:
    """Decode one job JSON object into ``JobRecord``."""
    return _parse_job_mapping(operation, _as_mapping(operation, obj))


def validate_page_count(
    operation: str,
    doc: _JsonObject,
    expected: int | None,
    *,
    enforce_search_cap: bool,
) -> int:
    count = doc.get("total_count")
    if isinstance(count, bool) or not isinstance(count, int) or count < 0:
        raise AsyncGitHubError(
            AsyncGitHubErrorKind.MALFORMED_RESPONSE,
            operation,
            "missing or invalid total_count",
        )
    if enforce_search_cap and count >= _ACTIONS_SEARCH_CAP:
        raise AsyncGitHubError(
            AsyncGitHubErrorKind.PAGINATION_ERROR,
            operation,
            "search reaches GitHub's 1000-run limit; narrow the time range",
        )
    if expected is not None and count != expected:
        raise AsyncGitHubError(
            AsyncGitHubErrorKind.PAGINATION_ERROR,
            operation,
            f"inventory changed during pagination ({expected} -> {count})",
        )
    return count


# pyrighter: edge
def parse_matching_artifact_ids(raw: str, name: str) -> tuple[ArtifactId, ...]:
    doc = parse_json_object("api_list_run_artifacts", raw)
    raw_items = parse_json_list("api_list_run_artifacts", doc.get("artifacts"))
    ids: list[ArtifactId] = []
    for item in raw_items:
        if not isinstance(item, dict):
            continue
        entry = cast(dict[str, object], item)
        art_id = entry.get("id")
        if entry.get("name") == name and art_id is not None:
            ids.append(ArtifactId(str(art_id)))
    return tuple(ids)


def parse_pr_checks(raw: str) -> tuple[PrCheckRecord, ...]:
    if not raw.strip():
        return ()
    try:
        parsed: object = json.loads(raw)
    except json.JSONDecodeError as exc:
        raise AsyncGitHubError(
            AsyncGitHubErrorKind.MALFORMED_RESPONSE,
            "pr_checks",
            f"invalid JSON payload: {exc}",
        ) from exc
    if not isinstance(parsed, list):
        raise AsyncGitHubError(
            AsyncGitHubErrorKind.MALFORMED_RESPONSE,
            "pr_checks",
            "expected JSON array",
        )
    out: list[PrCheckRecord] = []
    for item in cast(list[object], parsed):
        if not isinstance(item, dict):
            raise AsyncGitHubError(
                AsyncGitHubErrorKind.MALFORMED_RESPONSE,
                "pr_checks",
                "expected check object entry",
            )
        row = cast(dict[str, Any], item)
        name = row.get("name")
        bucket = row.get("bucket")
        link = row.get("link")
        if not (
            isinstance(name, str) and isinstance(bucket, str) and isinstance(link, str)
        ):
            raise AsyncGitHubError(
                AsyncGitHubErrorKind.MALFORMED_RESPONSE,
                "pr_checks",
                "check entry missing name/bucket/link strings",
            )
        out.append(PrCheckRecord(name=name, bucket=bucket, link=link))
    return tuple(out)


def parse_commit_runs(raw: str) -> tuple[CommitRunRecord, ...]:
    if not raw.strip():
        return ()
    try:
        parsed: object = json.loads(raw)
    except json.JSONDecodeError as exc:
        raise AsyncGitHubError(
            AsyncGitHubErrorKind.MALFORMED_RESPONSE,
            "list_commit_runs",
            f"invalid JSON payload: {exc}",
        ) from exc
    if not isinstance(parsed, list):
        raise AsyncGitHubError(
            AsyncGitHubErrorKind.MALFORMED_RESPONSE,
            "list_commit_runs",
            "expected JSON array",
        )
    out: list[CommitRunRecord] = []
    for item in cast(list[object], parsed):
        if not isinstance(item, dict):
            raise AsyncGitHubError(
                AsyncGitHubErrorKind.MALFORMED_RESPONSE,
                "list_commit_runs",
                "expected run object entry",
            )
        row = cast(dict[str, Any], item)
        raw_id = row.get("databaseId")
        status = row.get("status")
        name = row.get("name")
        if (
            not isinstance(raw_id, int)
            or isinstance(raw_id, bool)
            or not isinstance(status, str)
            or not isinstance(name, str)
        ):
            raise AsyncGitHubError(
                AsyncGitHubErrorKind.MALFORMED_RESPONSE,
                "list_commit_runs",
                "run entry missing databaseId/status/name",
            )
        try:
            run_id = RunId(raw_id)
        except ValueError as exc:
            raise AsyncGitHubError(
                AsyncGitHubErrorKind.MALFORMED_RESPONSE,
                "list_commit_runs",
                str(exc),
            ) from exc
        out.append(
            CommitRunRecord(run_id=run_id, status=parse_run_status(status), name=name)
        )
    return tuple(out)


__all__ = [
    "classify_github_exit_kind",
    "is_exact_tag_ref_json",
    "is_not_found_output",
    "parse_action_run_record",
    "parse_api_issues",
    "parse_cache_entries",
    "parse_cache_usage_bytes",
    "parse_commit_runs",
    "parse_created_issue_number",
    "parse_issue_summaries",
    "parse_job_record",
    "parse_json_list",
    "parse_json_object",
    "parse_matching_artifact_ids",
    "parse_pr_checks",
    "parse_release_view",
    "parse_releases_ndjson",
    "parse_run_conclusion",
    "parse_run_jobs",
    "parse_run_status",
    "parse_tag_ref_commit",
    "parse_workflow_run_summaries",
    "validate_page_count",
]
