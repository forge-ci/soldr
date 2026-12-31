#!/usr/bin/env python3
"""Deterministic cross-PR CI jam detector for forge-ci/soldr.

Scans open PRs and recent `CI` workflow runs on `main` / `merge_group` in a
single bounded pass to detect:

* Shared failing check clusters across READY and DRAFT PRs
* Stranded green READY PRs whose `autoMergeRequest` was cleared (e.g. after MQ eviction)
* Red `main` push runs or repeated `merge_group` failures
* Optional bounded representative job annotations & failed step names (`--inspect-logs`)

Exit codes:
  0 - CLEAR
  1 - DEGRADED
  2 - JAMMED_STOP_THE_LINE
"""

# pyright: strict, reportUnnecessaryComparison=error, reportUnnecessaryContains=error, reportMatchNotExhaustive=error

from __future__ import annotations

import argparse
import asyncio
import json
import re
import sys
from collections.abc import Callable, Sequence
from dataclasses import dataclass
from datetime import datetime, timezone
from enum import Enum
from pathlib import Path
from typing import TypeAlias, cast

_REPO_ROOT = Path(__file__).resolve().parents[3]
for _p in (_REPO_ROOT / "src", _REPO_ROOT / "ci"):
    if str(_p) not in sys.path:
        sys.path.insert(0, str(_p))  # pyright: ignore[reportSysPathMutation]

# pylint: disable=wrong-import-position
from _tools import (  # noqa: E402
    ApiGetJobRequest,
    ApiListCheckRunAnnotationsRequest,
    AsyncCommandPolicy,
    AsyncGhOptions,
    AsyncGitHubManifest,
    CheckRunId,
    ListOpenPrsJsonRequest,
    ListWorkflowRunsJsonRequest,
    RepoSlug,
    TerminationReason,
)

from soldr._async_process import execute_async  # noqa: E402

JsonScalar: TypeAlias = str | int | float | bool | None
JsonValue: TypeAlias = JsonScalar | list["JsonValue"] | dict[str, "JsonValue"]

DEFAULT_REPO = "forge-ci/soldr"
DEFAULT_PR_LIMIT = 60
DEFAULT_RUN_LIMIT = 20
DEFAULT_TIMEOUT_SECS = 30.0


@dataclass(frozen=True)
class InspectionLimits:
    max_per_cluster: int = 2
    max_clusters: int = 4


INSPECTION = InspectionLimits()


@dataclass(frozen=True)
class JamThresholds:
    ready: int = 2
    total: int = 3
    merge_group_red: int = 2


JAM = JamThresholds()


SUMMARY_CHECK_NAME = "CI summary"

_JOB_URL_RE = re.compile(r"/actions/runs/(\d+)/job/(\d+)")


class JamVerdict(Enum):
    """Overall cross-PR CI jam verdict."""

    CLEAR = "CLEAR"
    DEGRADED = "DEGRADED"
    JAMMED_STOP_THE_LINE = "JAMMED_STOP_THE_LINE"


class CheckOutcome(Enum):
    """Normalized check-run or status-context outcome."""

    PASSING = "passing"
    FAILING = "failing"
    PENDING = "pending"
    SKIPPED = "skipped"


class RunStatus(Enum):
    """Normalized workflow run status."""

    COMPLETED = "completed"
    IN_PROGRESS = "in_progress"
    QUEUED = "queued"
    PENDING = "pending"
    UNKNOWN = "unknown"


class RunConclusion(Enum):
    """Normalized workflow run conclusion."""

    SUCCESS = "success"
    FAILURE = "failure"
    CANCELLED = "cancelled"
    TIMED_OUT = "timed_out"
    STARTUP_FAILURE = "startup_failure"
    ACTION_REQUIRED = "action_required"
    SKIPPED = "skipped"
    NEUTRAL = "neutral"
    NONE = ""
    UNKNOWN = "unknown"


class WorkflowEvent(Enum):
    """Normalized GitHub Actions trigger event."""

    PUSH = "push"
    MERGE_GROUP = "merge_group"
    PULL_REQUEST = "pull_request"
    SCHEDULE = "schedule"
    OTHER = "other"


FAILING_RUN_CONCLUSIONS: frozenset[RunConclusion] = frozenset(
    {
        RunConclusion.FAILURE,
        RunConclusion.CANCELLED,
        RunConclusion.TIMED_OUT,
        RunConclusion.STARTUP_FAILURE,
        RunConclusion.ACTION_REQUIRED,
    }
)


@dataclass(frozen=True)
class CommandOutput:
    """Captured stdout/stderr/returncode from a subprocess invocation."""

    returncode: int
    stdout: str
    stderr: str


CommandRunner = Callable[[Sequence[str], float], CommandOutput]


@dataclass(frozen=True)
class CheckEntry:
    """One check run or status context attached to a pull request."""

    name: str
    workflow_name: str
    outcome: CheckOutcome
    details_url: str
    run_id: int
    job_id: int

    # stringly: edge
    def to_json_dict(self) -> dict[str, JsonValue]:
        return {
            "name": self.name,
            "workflow_name": self.workflow_name,
            "outcome": self.outcome.value,
            "details_url": self.details_url,
            "run_id": self.run_id,
            "job_id": self.job_id,
        }


@dataclass(frozen=True)
class PullRequestSnapshot:
    """Typed summary of an open pull request and its check rollup."""

    number: int
    title: str
    is_draft: bool
    head_ref_name: str
    head_ref_oid: str
    base_ref_name: str
    updated_at: str
    has_auto_merge: bool
    checks: tuple[CheckEntry, ...]


@dataclass(frozen=True)
class WorkflowRunSnapshot:
    """Typed summary of a recent CI workflow run."""

    database_id: int
    event: WorkflowEvent
    head_sha: str
    status: RunStatus
    conclusion: RunConclusion
    created_at: str
    display_title: str

    # stringly: edge
    def to_json_dict(self) -> dict[str, JsonValue]:
        return {
            "database_id": self.database_id,
            "event": self.event.value,
            "head_sha": self.head_sha,
            "status": self.status.value,
            "conclusion": self.conclusion.value,
            "created_at": self.created_at,
            "display_title": self.display_title,
        }


@dataclass(frozen=True)
class JobAnnotation:
    """One annotation attached to a failing GitHub check run."""

    level: str
    title: str
    message: str
    path: str
    start_line: int

    # stringly: edge
    def to_json_dict(self) -> dict[str, JsonValue]:
        return {
            "level": self.level,
            "title": self.title,
            "message": self.message,
            "path": self.path,
            "start_line": self.start_line,
        }


@dataclass(frozen=True)
class JobInspection:
    """Bounded diagnostic detail for one representative failing job."""

    pr_number: int
    check_name: str
    run_id: int
    job_id: int
    details_url: str
    failed_steps: tuple[str, ...]
    annotations: tuple[JobAnnotation, ...]
    error: str | None = None

    # stringly: edge
    def to_json_dict(self) -> dict[str, JsonValue]:
        return {
            "pr_number": self.pr_number,
            "check_name": self.check_name,
            "run_id": self.run_id,
            "job_id": self.job_id,
            "details_url": self.details_url,
            "failed_steps": list(self.failed_steps),
            "annotations": [item.to_json_dict() for item in self.annotations],
            "error": self.error,
        }


@dataclass(frozen=True)
class RepresentativeJob:
    """Reference to one representative failing job in a check cluster."""

    pr_number: int
    check_name: str
    run_id: int
    job_id: int
    details_url: str

    # stringly: edge
    def to_json_dict(self) -> dict[str, JsonValue]:
        return {
            "pr_number": self.pr_number,
            "check_name": self.check_name,
            "run_id": self.run_id,
            "job_id": self.job_id,
            "details_url": self.details_url,
        }


@dataclass(frozen=True)
class FailureCluster:
    """Open PRs grouped by identical failing check signature."""

    signature: tuple[str, ...]
    ready_pr_numbers: tuple[int, ...]
    draft_pr_numbers: tuple[int, ...]
    is_jam: bool
    jam_reason: str
    representative_jobs: tuple[RepresentativeJob, ...]
    inspections: tuple[JobInspection, ...] = ()

    @property
    def total_prs(self) -> int:
        return len(self.ready_pr_numbers) + len(self.draft_pr_numbers)

    # stringly: edge
    def to_json_dict(self) -> dict[str, JsonValue]:
        return {
            "signature": list(self.signature),
            "ready_pr_numbers": list(self.ready_pr_numbers),
            "draft_pr_numbers": list(self.draft_pr_numbers),
            "total_prs": self.total_prs,
            "is_jam": self.is_jam,
            "jam_reason": self.jam_reason,
            "representative_jobs": [
                job.to_json_dict() for job in self.representative_jobs
            ],
            "inspections": [item.to_json_dict() for item in self.inspections],
        }


@dataclass(frozen=True)
class StrandedPr:
    """A green READY PR with auto-merge cleared (e.g. post MQ eviction)."""

    number: int
    title: str
    head_ref_name: str
    head_ref_oid: str
    updated_at: str
    passing_checks: int

    # stringly: edge
    def to_json_dict(self) -> dict[str, JsonValue]:
        return {
            "number": self.number,
            "title": self.title,
            "head_ref_name": self.head_ref_name,
            "head_ref_oid": self.head_ref_oid,
            "updated_at": self.updated_at,
            "passing_checks": self.passing_checks,
        }


@dataclass(frozen=True)
class MainBranchHealth:
    """Health summary for recent `main` push and `merge_group` CI runs."""

    latest_main_push: WorkflowRunSnapshot | None
    main_push_red: bool
    merge_group_total: int
    merge_group_failures: int
    merge_group_red: bool

    @property
    def is_red(self) -> bool:
        return self.main_push_red or self.merge_group_red

    # stringly: edge
    def to_json_dict(self) -> dict[str, JsonValue]:
        return {
            "latest_main_push": (
                self.latest_main_push.to_json_dict()
                if self.latest_main_push is not None
                else None
            ),
            "main_push_red": self.main_push_red,
            "merge_group_total": self.merge_group_total,
            "merge_group_failures": self.merge_group_failures,
            "merge_group_red": self.merge_group_red,
            "is_red": self.is_red,
        }


@dataclass(frozen=True)
class JamReport:
    """Complete deterministic cross-PR CI jam report."""

    repo: str
    scanned_at: str
    verdict: JamVerdict
    open_pr_count: int
    ready_pr_count: int
    draft_pr_count: int
    failing_pr_count: int
    main_health: MainBranchHealth
    clusters: tuple[FailureCluster, ...]
    stranded_green_ready_prs: tuple[StrandedPr, ...]
    probe_errors: tuple[str, ...] = ()

    # stringly: edge
    def to_json_dict(self) -> dict[str, JsonValue]:
        return {
            "repo": self.repo,
            "scanned_at": self.scanned_at,
            "verdict": self.verdict.value,
            "exit_code": verdict_exit_code(self.verdict),
            "open_pr_count": self.open_pr_count,
            "ready_pr_count": self.ready_pr_count,
            "draft_pr_count": self.draft_pr_count,
            "failing_pr_count": self.failing_pr_count,
            "main_health": self.main_health.to_json_dict(),
            "clusters": [cluster.to_json_dict() for cluster in self.clusters],
            "stranded_green_ready_prs": [
                pr.to_json_dict() for pr in self.stranded_green_ready_prs
            ],
            "probe_errors": list(self.probe_errors),
        }


@dataclass(frozen=True)
class _ClusterBucket:
    signature: tuple[str, ...]
    ready_pr_numbers: tuple[int, ...]
    draft_pr_numbers: tuple[int, ...]
    representative_jobs: tuple[RepresentativeJob, ...]


@dataclass(frozen=True)
class _RunJobIds:
    run_id: int
    job_id: int


@dataclass(frozen=True)
class _JamEvaluation:
    is_jam: bool
    reason: str


@dataclass(frozen=True)
class ClusterInspections:
    """Bounded diagnostic inspections associated with one failing check signature."""

    signature: tuple[str, ...]
    inspections: tuple[JobInspection, ...]


def verdict_exit_code(verdict: JamVerdict) -> int:
    """Map a typed verdict to its CLI exit code (0/1/2)."""
    match verdict:
        case JamVerdict.CLEAR:
            return 0
        case JamVerdict.DEGRADED:
            return 1
        case JamVerdict.JAMMED_STOP_THE_LINE:
            return 2


def default_runner(args: Sequence[str], timeout: float) -> CommandOutput:
    """Execute a typed CLI command asynchronously with bounded output and timeout."""
    outcome = asyncio.run(
        execute_async(
            args,
            policy=AsyncCommandPolicy(deadline_secs=timeout),
        )
    )
    stdout = outcome.stdout.decode("utf-8", errors="replace")
    stderr = outcome.stderr.decode("utf-8", errors="replace")
    if outcome.reason is TerminationReason.TIMED_OUT:
        return CommandOutput(
            returncode=124,
            stdout=stdout,
            stderr=f"command timed out after {timeout:.1f}s",
        )
    if outcome.reason is TerminationReason.SPAWN_FAILED:
        return CommandOutput(
            returncode=127,
            stdout=stdout,
            stderr=outcome.spawn_error or "failed to spawn command",
        )
    return CommandOutput(
        returncode=outcome.returncode if outcome.returncode is not None else 1,
        stdout=stdout,
        stderr=stderr,
    )


# stringly: edge
def _json_str(obj: object, key: str) -> str:
    if not isinstance(obj, dict):
        return ""
    value = cast(dict[str, object], obj).get(key)
    return value if isinstance(value, str) else ""


# stringly: edge
def _json_int(obj: object, key: str) -> int:
    if not isinstance(obj, dict):
        return 0
    value = cast(dict[str, object], obj).get(key)
    if isinstance(value, bool):
        return 0
    return value if isinstance(value, int) else 0


# stringly: edge
def _json_bool(obj: object, key: str) -> bool:
    if not isinstance(obj, dict):
        return False
    value = cast(dict[str, object], obj).get(key)
    return value if isinstance(value, bool) else False


# stringly: edge
def parse_run_status(raw: object) -> RunStatus:
    if not isinstance(raw, str):
        return RunStatus.UNKNOWN
    cleaned = raw.strip().lower()
    for member in RunStatus:
        if member.value == cleaned:
            return member
    return RunStatus.UNKNOWN


# stringly: edge
def parse_run_conclusion(raw: object) -> RunConclusion:
    if raw is None:
        return RunConclusion.NONE
    if not isinstance(raw, str):
        return RunConclusion.UNKNOWN
    cleaned = raw.strip().lower()
    for member in RunConclusion:
        if member.value == cleaned:
            return member
    return RunConclusion.UNKNOWN


# stringly: edge
def parse_workflow_event(raw: object) -> WorkflowEvent:
    if not isinstance(raw, str):
        return WorkflowEvent.OTHER
    cleaned = raw.strip().lower()
    for member in WorkflowEvent:
        if member.value == cleaned:
            return member
    return WorkflowEvent.OTHER


# stringly: edge
def _extract_run_and_job_ids(details_url: str) -> _RunJobIds:
    match = _JOB_URL_RE.search(details_url)
    if match is None:
        return _RunJobIds(run_id=0, job_id=0)
    return _RunJobIds(run_id=int(match.group(1)), job_id=int(match.group(2)))


# stringly: edge
def parse_check_outcome(
    typename: str, status_raw: str, conclusion_raw: str, state_raw: str
) -> CheckOutcome:
    if typename == "StatusContext":
        upper_state = state_raw.strip().upper()
        if upper_state == "SUCCESS":
            return CheckOutcome.PASSING
        if upper_state in {"FAILURE", "ERROR"}:
            return CheckOutcome.FAILING
        return CheckOutcome.PENDING

    upper_status = status_raw.strip().upper()
    if upper_status and upper_status != "COMPLETED":
        return CheckOutcome.PENDING
    upper_conclusion = conclusion_raw.strip().upper()
    if upper_conclusion in {"SUCCESS"}:
        return CheckOutcome.PASSING
    if upper_conclusion in {"SKIPPED", "NEUTRAL"}:
        return CheckOutcome.SKIPPED
    if upper_conclusion in {
        "FAILURE",
        "TIMED_OUT",
        "STARTUP_FAILURE",
        "ACTION_REQUIRED",
        "CANCELLED",
        "ERROR",
    }:
        return CheckOutcome.FAILING
    return CheckOutcome.PENDING


# stringly: edge
def _parse_check_entry(raw_item: object) -> CheckEntry | None:
    if not isinstance(raw_item, dict):
        return None
    item_map = cast(dict[str, object], raw_item)
    typename = _json_str(item_map, "__typename")
    name = _json_str(item_map, "name") or _json_str(item_map, "context")
    if not name:
        return None
    workflow_name = _json_str(item_map, "workflowName")
    details_url = _json_str(item_map, "detailsUrl") or _json_str(item_map, "targetUrl")
    ids = _extract_run_and_job_ids(details_url)
    outcome = parse_check_outcome(
        typename=typename,
        status_raw=_json_str(item_map, "status"),
        conclusion_raw=_json_str(item_map, "conclusion"),
        state_raw=_json_str(item_map, "state"),
    )
    return CheckEntry(
        name=name,
        workflow_name=workflow_name,
        outcome=outcome,
        details_url=details_url,
        run_id=ids.run_id,
        job_id=ids.job_id,
    )


# stringly: edge
def parse_pr_list_json(payload: str) -> tuple[PullRequestSnapshot, ...]:
    """Parse `gh pr list --json ...` output into typed PR snapshots."""
    raw: object = json.loads(payload or "[]")
    if not isinstance(raw, list):
        raise ValueError("expected JSON list for pull requests")
    snapshots: list[PullRequestSnapshot] = []
    for item in cast(list[object], raw):
        if not isinstance(item, dict):
            continue
        item_map = cast(dict[str, object], item)
        rollup_obj = item_map.get("statusCheckRollup")
        checks: list[CheckEntry] = []
        if isinstance(rollup_obj, list):
            for entry_obj in cast(list[object], rollup_obj):
                parsed = _parse_check_entry(entry_obj)
                if parsed is not None:
                    checks.append(parsed)
        snapshots.append(
            PullRequestSnapshot(
                number=_json_int(item_map, "number"),
                title=_json_str(item_map, "title"),
                is_draft=_json_bool(item_map, "isDraft"),
                head_ref_name=_json_str(item_map, "headRefName"),
                head_ref_oid=_json_str(item_map, "headRefOid"),
                base_ref_name=_json_str(item_map, "baseRefName"),
                updated_at=_json_str(item_map, "updatedAt"),
                has_auto_merge=item_map.get("autoMergeRequest") is not None,
                checks=tuple(checks),
            )
        )
    return tuple(snapshots)


# stringly: edge
def parse_run_list_json(payload: str) -> tuple[WorkflowRunSnapshot, ...]:
    """Parse `gh run list --json ...` output into typed workflow run snapshots."""
    raw: object = json.loads(payload or "[]")
    if not isinstance(raw, list):
        raise ValueError("expected JSON list for workflow runs")
    runs: list[WorkflowRunSnapshot] = []
    for item in cast(list[object], raw):
        if not isinstance(item, dict):
            continue
        item_map = cast(dict[str, object], item)
        runs.append(
            WorkflowRunSnapshot(
                database_id=_json_int(item_map, "databaseId"),
                event=parse_workflow_event(item_map.get("event")),
                head_sha=_json_str(item_map, "headSha"),
                status=parse_run_status(item_map.get("status")),
                conclusion=parse_run_conclusion(item_map.get("conclusion")),
                created_at=_json_str(item_map, "createdAt"),
                display_title=_json_str(item_map, "displayTitle"),
            )
        )
    return tuple(runs)


# stringly: edge
def parse_annotations_json(payload: str) -> tuple[JobAnnotation, ...]:
    """Parse `repos/<repo>/check-runs/<id>/annotations` JSON."""
    raw: object = json.loads(payload or "[]")
    if not isinstance(raw, list):
        return ()
    annotations: list[JobAnnotation] = []
    for item in cast(list[object], raw):
        if not isinstance(item, dict):
            continue
        item_map = cast(dict[str, object], item)
        annotations.append(
            JobAnnotation(
                level=_json_str(item_map, "annotation_level"),
                title=_json_str(item_map, "title"),
                message=_json_str(item_map, "message"),
                path=_json_str(item_map, "path"),
                start_line=_json_int(item_map, "start_line"),
            )
        )
    return tuple(annotations)


# stringly: edge
def parse_failed_steps_json(payload: str) -> tuple[str, ...]:
    """Extract failing step names from `repos/<repo>/actions/jobs/<id>` JSON."""
    raw: object = json.loads(payload or "{}")
    if not isinstance(raw, dict):
        return ()
    steps_obj = cast(dict[str, object], raw).get("steps")
    if not isinstance(steps_obj, list):
        return ()
    failed: list[str] = []
    for step in cast(list[object], steps_obj):
        if not isinstance(step, dict):
            continue
        step_map = cast(dict[str, object], step)
        conclusion = parse_run_conclusion(step_map.get("conclusion"))
        if conclusion in FAILING_RUN_CONCLUSIONS:
            name = _json_str(step_map, "name")
            if name:
                failed.append(name)
    return tuple(failed)


def _failing_checks_for_pr(pr: PullRequestSnapshot) -> tuple[CheckEntry, ...]:
    return tuple(check for check in pr.checks if check.outcome is CheckOutcome.FAILING)


def _signature_for_failing_checks(
    failing_checks: Sequence[CheckEntry],
) -> tuple[str, ...]:
    unique_names = sorted({check.name for check in failing_checks})
    non_summary = tuple(name for name in unique_names if name != SUMMARY_CHECK_NAME)
    if non_summary:
        return non_summary
    return tuple(unique_names)


def evaluate_main_health(runs: Sequence[WorkflowRunSnapshot]) -> MainBranchHealth:
    """Evaluate `main` push and `merge_group` health from recent CI runs."""
    completed_pushes = [
        run
        for run in runs
        if run.event is WorkflowEvent.PUSH and run.status is RunStatus.COMPLETED
    ]
    latest_main_push = completed_pushes[0] if completed_pushes else None
    main_push_red = (
        latest_main_push is not None
        and latest_main_push.conclusion in FAILING_RUN_CONCLUSIONS
    )
    completed_mg = [
        run
        for run in runs
        if run.event is WorkflowEvent.MERGE_GROUP and run.status is RunStatus.COMPLETED
    ]
    mg_failures = sum(
        1 for run in completed_mg if run.conclusion in FAILING_RUN_CONCLUSIONS
    )
    return MainBranchHealth(
        latest_main_push=latest_main_push,
        main_push_red=main_push_red,
        merge_group_total=len(completed_mg),
        merge_group_failures=mg_failures,
        merge_group_red=mg_failures >= JAM.merge_group_red,
    )


def _is_stranded_green_ready(pr: PullRequestSnapshot) -> bool:
    if pr.is_draft or pr.has_auto_merge:
        return False
    failing = sum(1 for c in pr.checks if c.outcome is CheckOutcome.FAILING)
    pending = sum(1 for c in pr.checks if c.outcome is CheckOutcome.PENDING)
    passing = sum(1 for c in pr.checks if c.outcome is CheckOutcome.PASSING)
    return failing == 0 and pending == 0 and passing > 0


def _pick_representative_jobs(
    pr: PullRequestSnapshot,
    signature: tuple[str, ...],
    failing_checks: Sequence[CheckEntry],
) -> tuple[RepresentativeJob, ...]:
    sig_set = set(signature)
    chosen: list[RepresentativeJob] = []
    seen_names: set[str] = set()
    for check in failing_checks:
        if check.name not in sig_set or check.name in seen_names:
            continue
        seen_names.add(check.name)
        chosen.append(
            RepresentativeJob(
                pr_number=pr.number,
                check_name=check.name,
                run_id=check.run_id,
                job_id=check.job_id,
                details_url=check.details_url,
            )
        )
    return tuple(chosen)


def _group_failing_prs(
    prs: Sequence[PullRequestSnapshot],
) -> tuple[_ClusterBucket, ...]:
    ready_by_sig: dict[tuple[str, ...], list[int]] = {}
    draft_by_sig: dict[tuple[str, ...], list[int]] = {}
    jobs_by_sig: dict[tuple[str, ...], list[RepresentativeJob]] = {}

    for pr in prs:
        failing = _failing_checks_for_pr(pr)
        if not failing:
            continue
        signature = _signature_for_failing_checks(failing)
        if signature not in ready_by_sig:
            ready_by_sig[signature] = []
            draft_by_sig[signature] = []
            jobs_by_sig[signature] = []
        if pr.is_draft:
            draft_by_sig[signature].append(pr.number)
        else:
            ready_by_sig[signature].append(pr.number)
        jobs_by_sig[signature].extend(_pick_representative_jobs(pr, signature, failing))

    buckets: list[_ClusterBucket] = []
    for signature in ready_by_sig:
        buckets.append(
            _ClusterBucket(
                signature=signature,
                ready_pr_numbers=tuple(sorted(ready_by_sig[signature], reverse=True)),
                draft_pr_numbers=tuple(sorted(draft_by_sig[signature], reverse=True)),
                representative_jobs=tuple(jobs_by_sig[signature]),
            )
        )
    buckets.sort(
        key=lambda b: (
            -len(b.ready_pr_numbers),
            -(len(b.ready_pr_numbers) + len(b.draft_pr_numbers)),
            b.signature,
        )
    )
    return tuple(buckets)


def _evaluate_cluster_jam(bucket: _ClusterBucket, main_is_red: bool) -> _JamEvaluation:
    ready_count = len(bucket.ready_pr_numbers)
    total_count = ready_count + len(bucket.draft_pr_numbers)
    if ready_count >= JAM.ready:
        return _JamEvaluation(
            is_jam=True,
            reason=f"{ready_count} READY PRs share failing check signature",
        )
    if total_count >= JAM.total:
        return _JamEvaluation(
            is_jam=True,
            reason=f"{total_count} open PRs share failing check signature",
        )
    if main_is_red and total_count >= 1:
        return _JamEvaluation(
            is_jam=True,
            reason="main/merge_group is red alongside failing open PR(s)",
        )
    return _JamEvaluation(is_jam=False, reason="")


def _build_clusters(
    buckets: Sequence[_ClusterBucket],
    main_is_red: bool,
    inspections: Sequence[ClusterInspections],
) -> tuple[FailureCluster, ...]:
    inspections_by_sig: dict[tuple[str, ...], tuple[JobInspection, ...]] = {
        entry.signature: entry.inspections for entry in inspections
    }
    clusters: list[FailureCluster] = []
    for bucket in buckets:
        evaluation = _evaluate_cluster_jam(bucket, main_is_red)
        clusters.append(
            FailureCluster(
                signature=bucket.signature,
                ready_pr_numbers=bucket.ready_pr_numbers,
                draft_pr_numbers=bucket.draft_pr_numbers,
                is_jam=evaluation.is_jam,
                jam_reason=evaluation.reason,
                representative_jobs=bucket.representative_jobs[:4],
                inspections=inspections_by_sig.get(bucket.signature, ()),
            )
        )
    clusters.sort(
        key=lambda c: (
            not c.is_jam,
            -len(c.ready_pr_numbers),
            -c.total_prs,
            c.signature,
        )
    )
    return tuple(clusters)


def _decide_verdict(
    main_health: MainBranchHealth,
    clusters: Sequence[FailureCluster],
    stranded: Sequence[StrandedPr],
    probe_errors: Sequence[str],
) -> JamVerdict:
    if main_health.is_red or any(cluster.is_jam for cluster in clusters):
        return JamVerdict.JAMMED_STOP_THE_LINE
    if stranded or clusters or main_health.merge_group_failures > 0 or probe_errors:
        return JamVerdict.DEGRADED
    return JamVerdict.CLEAR


def classify_jam_report(
    repo: str,
    prs: Sequence[PullRequestSnapshot],
    runs: Sequence[WorkflowRunSnapshot],
    *,
    scanned_at: str = "",
    cluster_inspections: Sequence[ClusterInspections] = (),
    probe_errors: Sequence[str] = (),
) -> JamReport:
    """Pure, deterministic jam classification over typed PR and CI run snapshots."""
    main_health = evaluate_main_health(runs)
    buckets = _group_failing_prs(prs)
    clusters = _build_clusters(
        buckets,
        main_health.is_red,
        cluster_inspections,
    )
    stranded = tuple(
        StrandedPr(
            number=pr.number,
            title=pr.title,
            head_ref_name=pr.head_ref_name,
            head_ref_oid=pr.head_ref_oid,
            updated_at=pr.updated_at,
            passing_checks=sum(
                1 for c in pr.checks if c.outcome is CheckOutcome.PASSING
            ),
        )
        for pr in prs
        if _is_stranded_green_ready(pr)
    )
    verdict = _decide_verdict(main_health, clusters, stranded, probe_errors)
    ready_count = sum(1 for pr in prs if not pr.is_draft)
    draft_count = len(prs) - ready_count
    failing_count = sum(c.total_prs for c in clusters)
    timestamp = scanned_at or datetime.now(timezone.utc).strftime("%Y-%m-%dT%H:%M:%SZ")
    return JamReport(
        repo=repo,
        scanned_at=timestamp,
        verdict=verdict,
        open_pr_count=len(prs),
        ready_pr_count=ready_count,
        draft_pr_count=draft_count,
        failing_pr_count=failing_count,
        main_health=main_health,
        clusters=clusters,
        stranded_green_ready_prs=stranded,
        probe_errors=tuple(probe_errors),
    )


def _inspect_single_job(
    repo: str,
    job: RepresentativeJob,
    runner: CommandRunner,
    timeout: float,
) -> JobInspection:
    if job.job_id <= 0:
        return JobInspection(
            pr_number=job.pr_number,
            check_name=job.check_name,
            run_id=job.run_id,
            job_id=job.job_id,
            details_url=job.details_url,
            failed_steps=(),
            annotations=(),
            error="missing numeric job_id in check detailsUrl",
        )
    manifest = AsyncGitHubManifest(
        AsyncGhOptions(repo=RepoSlug.parse(repo), deadline_secs=timeout)
    )
    job_ref = CheckRunId(job.job_id)
    ann_plan = manifest.render_read(
        ApiListCheckRunAnnotationsRequest(check_run_id=job_ref)
    )
    job_plan = manifest.render_read(ApiGetJobRequest(job_id=job_ref))
    ann_proc = runner(ann_plan.argv, timeout)
    job_proc = runner(job_plan.argv, timeout)
    errors: list[str] = []
    annotations: tuple[JobAnnotation, ...] = ()
    failed_steps: tuple[str, ...] = ()
    if ann_proc.returncode == 0:
        annotations = parse_annotations_json(ann_proc.stdout)
    else:
        errors.append(f"annotations api failed: {ann_proc.stderr.strip()}")
    if job_proc.returncode == 0:
        failed_steps = parse_failed_steps_json(job_proc.stdout)
    else:
        errors.append(f"job api failed: {job_proc.stderr.strip()}")
    return JobInspection(
        pr_number=job.pr_number,
        check_name=job.check_name,
        run_id=job.run_id,
        job_id=job.job_id,
        details_url=job.details_url,
        failed_steps=failed_steps,
        annotations=annotations,
        error="; ".join(errors) if errors else None,
    )


def _inspect_jam_clusters(
    repo: str,
    clusters: Sequence[FailureCluster],
    runner: CommandRunner,
    timeout: float,
    max_per_cluster: int,
) -> tuple[ClusterInspections, ...]:
    inspections: list[ClusterInspections] = []
    targets = [c for c in clusters if c.is_jam][: INSPECTION.max_clusters]
    for cluster in targets:
        items: list[JobInspection] = []
        seen_jobs: set[int] = set()
        for rep in cluster.representative_jobs:
            if len(items) >= max_per_cluster:
                break
            if rep.job_id > 0 and rep.job_id in seen_jobs:
                continue
            if rep.job_id > 0:
                seen_jobs.add(rep.job_id)
            items.append(_inspect_single_job(repo, rep, runner, timeout))
        inspections.append(
            ClusterInspections(
                signature=cluster.signature,
                inspections=tuple(items),
            )
        )
    return tuple(inspections)


def scan_live(
    repo: str,
    *,
    pr_limit: int = DEFAULT_PR_LIMIT,
    run_limit: int = DEFAULT_RUN_LIMIT,
    inspect_logs: bool = False,
    max_inspect_per_cluster: int = INSPECTION.max_per_cluster,
    timeout: float = DEFAULT_TIMEOUT_SECS,
    runner: CommandRunner = default_runner,
) -> JamReport:
    """Fetch open PRs and recent CI runs via `gh` and classify any jams."""
    probe_errors: list[str] = []
    prs: tuple[PullRequestSnapshot, ...] = ()
    runs: tuple[WorkflowRunSnapshot, ...] = ()

    manifest = AsyncGitHubManifest(
        AsyncGhOptions(repo=RepoSlug.parse(repo), deadline_secs=timeout)
    )
    pr_plan = manifest.render_read(
        ListOpenPrsJsonRequest(
            limit=pr_limit,
            fields=(
                "number",
                "title",
                "isDraft",
                "headRefName",
                "headRefOid",
                "baseRefName",
                "updatedAt",
                "statusCheckRollup",
                "autoMergeRequest",
            ),
        )
    )
    pr_proc = runner(pr_plan.argv, timeout)
    if pr_proc.returncode == 0:
        try:
            prs = parse_pr_list_json(pr_proc.stdout)
        except (ValueError, json.JSONDecodeError) as exc:
            probe_errors.append(f"pr list parse error: {exc}")
    else:
        probe_errors.append(f"gh pr list failed: {pr_proc.stderr.strip()}")

    run_plan = manifest.render_read(
        ListWorkflowRunsJsonRequest(
            workflow="CI",
            limit=run_limit,
            fields=(
                "databaseId",
                "event",
                "headSha",
                "status",
                "conclusion",
                "createdAt",
                "displayTitle",
            ),
        )
    )
    run_proc = runner(run_plan.argv, timeout)
    if run_proc.returncode == 0:
        try:
            runs = parse_run_list_json(run_proc.stdout)
        except (ValueError, json.JSONDecodeError) as exc:
            probe_errors.append(f"run list parse error: {exc}")
    else:
        probe_errors.append(f"gh run list failed: {run_proc.stderr.strip()}")

    initial = classify_jam_report(repo, prs, runs, probe_errors=probe_errors)
    if not inspect_logs or not any(c.is_jam for c in initial.clusters):
        return initial

    inspections = _inspect_jam_clusters(
        repo,
        initial.clusters,
        runner,
        timeout,
        max(1, max_inspect_per_cluster),
    )
    return classify_jam_report(
        repo,
        prs,
        runs,
        scanned_at=initial.scanned_at,
        cluster_inspections=inspections,
        probe_errors=probe_errors,
    )


def _format_cluster_lines(cluster: FailureCluster) -> list[str]:
    tag = "JAM" if cluster.is_jam else "ISOLATED"
    sig = ", ".join(cluster.signature)
    ready_str = ", ".join(f"#{n}" for n in cluster.ready_pr_numbers) or "none"
    draft_str = ", ".join(f"#{n}" for n in cluster.draft_pr_numbers) or "none"
    reason = f" — {cluster.jam_reason}" if cluster.jam_reason else ""
    lines = [
        f"  [{tag}] ({cluster.total_prs} PRs) [{sig}]{reason}",
        f"        ready: {ready_str} | draft: {draft_str}",
    ]
    for insp in cluster.inspections:
        steps = ", ".join(insp.failed_steps) or "none"
        lines.append(
            f"        inspect PR #{insp.pr_number} job {insp.job_id} "
            f"({insp.check_name}): failed_steps=[{steps}] "
            f"annotations={len(insp.annotations)}"
        )
        for ann in insp.annotations[:2]:
            lines.append(f"          - [{ann.level}] {ann.title}: {ann.message[:140]}")
    return lines


# stringly: edge
def render_human_report(report: JamReport) -> str:
    """Format a concise human-readable jam report."""
    lines = [
        f"CI Jam Scan ({report.repo}) @ {report.scanned_at}",
        f"Verdict: {report.verdict.value} (exit {verdict_exit_code(report.verdict)})",
        (
            f"Open PRs: {report.open_pr_count} "
            f"(ready={report.ready_pr_count}, draft={report.draft_pr_count}, "
            f"failing={report.failing_pr_count})"
        ),
    ]
    push = report.main_health.latest_main_push
    push_desc = (
        f"run #{push.database_id} {push.conclusion.value} ({push.head_sha[:8]})"
        if push is not None
        else "none"
    )
    lines.append(
        f"Main health: push={push_desc} | "
        f"merge_group_failures={report.main_health.merge_group_failures}/"
        f"{report.main_health.merge_group_total}"
    )
    if report.clusters:
        lines.append("Failure clusters:")
        for cluster in report.clusters:
            lines.extend(_format_cluster_lines(cluster))
    else:
        lines.append("Failure clusters: none")

    if report.stranded_green_ready_prs:
        lines.append(
            f"Stranded green READY PRs without auto-merge "
            f"({len(report.stranded_green_ready_prs)}):"
        )
        for pr in report.stranded_green_ready_prs:
            lines.append(
                f"  - #{pr.number} ({pr.head_ref_name}, {pr.passing_checks} passing): "
                f"{pr.title}"
            )
    else:
        lines.append("Stranded green READY PRs: none")

    if report.probe_errors:
        lines.append("Probe errors:")
        for err in report.probe_errors:
            lines.append(f"  - {err}")
    return "\n".join(lines)


def _build_parser() -> argparse.ArgumentParser:
    parser = argparse.ArgumentParser(
        description="Deterministic cross-PR CI jam detector for forge-ci/soldr."
    )
    parser.add_argument("--repo", default=DEFAULT_REPO, help="GitHub owner/repo")
    parser.add_argument(
        "--pr-limit",
        type=int,
        default=DEFAULT_PR_LIMIT,
        help="Maximum open PRs to inspect",
    )
    parser.add_argument(
        "--run-limit",
        type=int,
        default=DEFAULT_RUN_LIMIT,
        help="Maximum recent CI workflow runs to inspect",
    )
    parser.add_argument(
        "--inspect-logs",
        action="store_true",
        help="Inspect bounded annotations and failed step names for jam clusters",
    )
    parser.add_argument(
        "--max-inspect-per-cluster",
        type=int,
        default=INSPECTION.max_per_cluster,
        help="Representative failing jobs to inspect per jam cluster",
    )
    parser.add_argument(
        "--timeout",
        type=float,
        default=DEFAULT_TIMEOUT_SECS,
        help="Per-command gh CLI timeout in seconds",
    )
    parser.add_argument(
        "--json",
        action="store_true",
        dest="emit_json",
        help="Emit structured JSON report",
    )
    return parser


def main(argv: Sequence[str] | None = None) -> int:
    args = _build_parser().parse_args(argv)
    report = scan_live(
        args.repo,
        pr_limit=args.pr_limit,
        run_limit=args.run_limit,
        inspect_logs=args.inspect_logs,
        max_inspect_per_cluster=args.max_inspect_per_cluster,
        timeout=args.timeout,
    )
    if args.emit_json:
        print(json.dumps(report.to_json_dict(), indent=2))
    else:
        print(render_human_report(report))
    return verdict_exit_code(report.verdict)


if __name__ == "__main__":
    raise SystemExit(main())
