#!/usr/bin/env python3
"""Read-only, typed circuit-breaker probe for forge-ci/soldr pipeline health (soldr#5413).

Evaluates five circuit-breaker signals (CB-1..CB-5):
  - CB-1: Latest completed `ci.yml` push run on `main`.
  - CB-2: `merge_group` runs and 24-hour `RemovedFromMergeQueueEvent` ejections.
  - CB-3: Latest completed non-dry-run `auto-release.yml` run and open
          `release attempt` issue count (duplicate-attempt detection).
  - CB-4: Open PRs carrying `CANCELLED` check runs (0-line annotation traps).
  - CB-5: Scheduled workflows with consecutive failure streaks
          (>= 3 daily or >= 2 weekly -> DEGRADED).

Also supports `--annotations <run-id>` to fetch
`repos/<repo>/check-runs/<job-id>/annotations` for every failed or cancelled
job in a workflow run before classifying a 0-line failure as a flake.

Exit codes:
  0 - GREEN
  1 - DEGRADED
  2 - RED_STOP_THE_LINE
"""

# pyright: strict, reportUnnecessaryComparison=error, reportUnnecessaryContains=error, reportMatchNotExhaustive=error

from __future__ import annotations

import argparse
import json
import subprocess
import sys
from collections.abc import Callable, Sequence
from dataclasses import dataclass
from datetime import datetime, timedelta, timezone
from enum import Enum
from pathlib import Path
from typing import cast

_CI_DIR = Path(__file__).resolve().parent
_ROOT = _CI_DIR.parent
for _path in (_ROOT / "src", _CI_DIR):
    if str(_path) not in sys.path:
        sys.path.insert(0, str(_path))

import fleet_patch_lease as _lease  # noqa: E402  # pylint: disable=wrong-import-position

from soldr._process import (  # noqa: E402  # pylint: disable=wrong-import-position
    run_captured,
)

DEFAULT_REPO = "forge-ci/soldr"
DEFAULT_TIMEOUT_SECS = 15.0
FAST_TIMEOUT_SECS = 5.0
MERGE_QUEUE_WINDOW_HOURS = 24
DAILY_DEGRADED_STREAK = 3
WEEKLY_DEGRADED_STREAK = 2
RELEASE_BLACKOUT_RED_HOURS = 24
UNPUBLISHED_VERSION_ALARM_HOURS = 48
DRY_RUN_TITLE_PREFIX = "Release dry run"
RELEASE_ATTEMPT_PREFIX = "release attempt "


class PipelineVerdict(Enum):
    """Overall pipeline circuit-breaker verdict."""

    GREEN = "GREEN"
    DEGRADED = "DEGRADED"
    RED_STOP_THE_LINE = "RED_STOP_THE_LINE"


class RunStatus(Enum):
    """GitHub Actions workflow run or job lifecycle state."""

    COMPLETED = "completed"
    IN_PROGRESS = "in_progress"
    QUEUED = "queued"
    WAITING = "waiting"
    PENDING = "pending"
    UNKNOWN = "unknown"


class RunConclusion(Enum):
    """GitHub Actions workflow run or job conclusion."""

    SUCCESS = "success"
    FAILURE = "failure"
    CANCELLED = "cancelled"
    TIMED_OUT = "timed_out"
    STARTUP_FAILURE = "startup_failure"
    ACTION_REQUIRED = "action_required"
    SKIPPED = "skipped"
    NEUTRAL = "neutral"
    STALE = "stale"
    NONE = ""
    UNKNOWN = "unknown"


class Cadence(Enum):
    """Schedule cadence for scheduled GitHub Actions workflows."""

    DAILY = "daily"
    WEEKLY = "weekly"


class SignalCode(Enum):
    """Circuit-breaker signal identifier."""

    CB1_MAIN_CI = "CB-1"
    CB2_MERGE_QUEUE = "CB-2"
    CB3_AUTO_RELEASE = "CB-3"
    CB4_CANCELLED_CHECKS = "CB-4"
    CB5_SCHEDULED_SUITES = "CB-5"
    CB6_RELEASE_BLACKOUT_OR_PATCH_LEASE = "CB-6"


CircuitBreakerId = SignalCode


class SignalLevel(Enum):
    """Per-signal health level."""

    OK = "OK"
    DEGRADED = "DEGRADED"
    RED = "RED"


class AnnotationLevel(Enum):
    """GitHub check-run annotation level."""

    FAILURE = "failure"
    WARNING = "warning"
    NOTICE = "notice"
    UNKNOWN = "unknown"


FAILING_CONCLUSIONS: frozenset[RunConclusion] = frozenset(
    {
        RunConclusion.FAILURE,
        RunConclusion.TIMED_OUT,
        RunConclusion.STARTUP_FAILURE,
        RunConclusion.ACTION_REQUIRED,
    }
)
ALARM_CONCLUSIONS: frozenset[RunConclusion] = FAILING_CONCLUSIONS | frozenset(
    {RunConclusion.CANCELLED}
)


@dataclass(frozen=True)
class CommandOutput:
    """Captured stdout/stderr/returncode from an external CLI call."""

    returncode: int
    stdout: str
    stderr: str


CommandRunner = Callable[[Sequence[str], float], CommandOutput]
Clock = Callable[[], datetime]


@dataclass(frozen=True)
class ScheduledWorkflowSpec:
    """One scheduled workflow tracked by CB-5."""

    workflow_file: str
    display_name: str
    cadence: Cadence


SCHEDULED_WORKFLOWS: tuple[ScheduledWorkflowSpec, ...] = (
    ScheduledWorkflowSpec("benchmark-stats.yml", "Benchmark Stats", Cadence.DAILY),
    ScheduledWorkflowSpec("cache-budget.yml", "Cache Budget", Cadence.DAILY),
    ScheduledWorkflowSpec("ci.yml", "CI (scheduled)", Cadence.DAILY),
    ScheduledWorkflowSpec(
        "dylint-cache-acceptance.yml", "Dylint Cache Acceptance", Cadence.WEEKLY
    ),
    ScheduledWorkflowSpec(
        "dylint-cook-acceptance.yml", "Dylint Cook Acceptance", Cadence.WEEKLY
    ),
    ScheduledWorkflowSpec("macos-recovery-replay.yml", "macOS Recovery", Cadence.DAILY),
    ScheduledWorkflowSpec(
        "nextest-cacheability.yml", "Nextest Cacheability", Cadence.WEEKLY
    ),
    ScheduledWorkflowSpec(
        "parent-cache-bench.yml", "Parent Cache Bench", Cadence.DAILY
    ),
    ScheduledWorkflowSpec("perf-matrix.yml", "Perf Matrix", Cadence.DAILY),
    ScheduledWorkflowSpec(
        "published-dylint-smoke.yml", "Published Dylint smoke", Cadence.WEEKLY
    ),
    ScheduledWorkflowSpec("settings-audit.yml", "Settings audit", Cadence.WEEKLY),
    ScheduledWorkflowSpec("win-gnu-smoke.yml", "win-gnu link smoke", Cadence.WEEKLY),
)


@dataclass(frozen=True)
class WorkflowRun:
    """Typed summary of one GitHub Actions workflow run."""

    run_id: int
    name: str
    workflow_file: str
    event: str
    head_branch: str
    head_sha: str
    status: RunStatus
    conclusion: RunConclusion
    html_url: str
    created_at: str
    display_title: str = ""


@dataclass(frozen=True)
class MergeQueueEjection:
    """One RemovedFromMergeQueueEvent on an open or recent PR."""

    pr_number: int
    created_at: str
    detail: str


@dataclass(frozen=True)
class ReleaseAttemptIssue:
    """One open `release attempt ...` tracking issue."""

    number: int
    title: str
    html_url: str


@dataclass(frozen=True)
class CancelledPrCheck:
    """An open PR whose head check run finished CANCELLED."""

    pr_number: int
    pr_title: str
    check_name: str
    check_run_id: int
    html_url: str


@dataclass(frozen=True)
class ScheduledSuiteReport:
    """Streak evaluation for one scheduled workflow."""

    spec: ScheduledWorkflowSpec
    latest_conclusion: RunConclusion
    failure_streak: int
    latest_url: str
    degraded: bool


@dataclass(frozen=True)
class CheckAnnotation:
    """One GitHub check-run annotation for a failed or cancelled job."""

    job_id: int
    job_name: str
    job_conclusion: RunConclusion
    level: AnnotationLevel
    title: str
    message: str
    path: str
    start_line: int


@dataclass(frozen=True)
class SignalReport:
    """Evaluated status of one circuit-breaker signal."""

    code: SignalCode
    title: str
    level: SignalLevel
    summary: str
    urls: tuple[str, ...] = ()


@dataclass(frozen=True)
class ReleaseBlackoutInput:
    """Eagerly parsed inputs for CB-6 release blackout and 48h patch-lease checks."""

    auto_release_runs: tuple[WorkflowRun, ...]
    fleet_patch_lease: _lease.LeaseEvaluationInput
    now: datetime
    cargo_version_unpublished_since: datetime | None = None


@dataclass(frozen=True)
class PipelineSnapshot:
    """Raw typed inputs gathered from GitHub APIs prior to evaluation."""

    repo: str
    main_ci_runs: tuple[WorkflowRun, ...]
    merge_group_runs: tuple[WorkflowRun, ...]
    merge_queue_ejections: tuple[MergeQueueEjection, ...]
    auto_release_runs: tuple[WorkflowRun, ...]
    release_attempt_issues: tuple[ReleaseAttemptIssue, ...]
    cancelled_pr_checks: tuple[CancelledPrCheck, ...]
    scheduled_runs: tuple[ScheduledSuiteHistory, ...]
    probe_errors: tuple[str, ...] = ()
    fleet_patch_lease: _lease.LeaseEvaluationInput | None = None
    cargo_version_unpublished_since: datetime | None = None


@dataclass(frozen=True)
class ScheduledSuiteHistory:
    """Recent completed scheduled runs for one scheduled workflow."""

    spec: ScheduledWorkflowSpec
    runs: tuple[WorkflowRun, ...]


@dataclass(frozen=True)
class PipelineHealthReport:
    """Complete evaluated pipeline health report."""

    repo: str
    verdict: PipelineVerdict
    signals: tuple[SignalReport, ...]
    scheduled: tuple[ScheduledSuiteReport, ...]
    checked_at: str
    probe_errors: tuple[str, ...] = ()


@dataclass(frozen=True)
class FastHealthReport:
    """Lightweight Stop-the-Line check for ./push and SessionStart banner."""

    repo: str
    verdict: PipelineVerdict
    main_ci: WorkflowRun | None
    auto_release: WorkflowRun | None
    failing_urls: tuple[str, ...]
    summary: str
    probe_error: str | None = None


@dataclass(frozen=True)
class RunJob:
    """Typed summary of one Actions job within a workflow run."""

    job_id: int
    name: str
    status: RunStatus
    conclusion: RunConclusion
    html_url: str


def default_clock() -> datetime:
    """Return current UTC time."""
    return datetime.now(timezone.utc)


def default_runner(args: Sequence[str], timeout: float) -> CommandOutput:
    """Execute a CLI command using regular-file capture (PY-003 safe)."""
    try:
        proc = run_captured(
            list(args),
            capture_output=True,
            text=True,
            timeout=timeout,
            check=False,
        )
    except subprocess.TimeoutExpired:
        return CommandOutput(
            returncode=124,
            stdout="",
            stderr=f"command timed out after {timeout:.1f}s",
        )
    except OSError as exc:
        return CommandOutput(returncode=127, stdout="", stderr=str(exc))
    return CommandOutput(
        returncode=proc.returncode,
        stdout=proc.stdout or "",
        stderr=proc.stderr or "",
    )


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
def parse_annotation_level(raw: object) -> AnnotationLevel:
    if not isinstance(raw, str):
        return AnnotationLevel.UNKNOWN
    cleaned = raw.strip().lower()
    for member in AnnotationLevel:
        if member.value == cleaned:
            return member
    return AnnotationLevel.UNKNOWN


# stringly: edge
def parse_timestamp(raw: str) -> datetime | None:
    text = raw.strip()
    if not text:
        return None
    try:
        parsed = datetime.fromisoformat(text.replace("Z", "+00:00"))
    except ValueError:
        return None
    if parsed.tzinfo is None:
        return parsed.replace(tzinfo=timezone.utc)
    return parsed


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
def _json_items(obj: object, key: str) -> tuple[object, ...]:
    if not isinstance(obj, dict):
        return ()
    value = cast(dict[str, object], obj).get(key)
    if not isinstance(value, list):
        return ()
    return tuple(cast(list[object], value))


# stringly: edge
def _json_root_list(text: str) -> tuple[object, ...]:
    try:
        parsed: object = json.loads(text)
    except json.JSONDecodeError:
        return ()
    if not isinstance(parsed, list):
        return ()
    return tuple(cast(list[object], parsed))


# stringly: edge
def _json_root_object(text: str) -> object:
    try:
        return json.loads(text)
    except json.JSONDecodeError:
        return None


# stringly: edge
def parse_workflow_runs(payload: str, workflow_file: str) -> tuple[WorkflowRun, ...]:
    root = _json_root_object(payload)
    raw_runs = (
        _json_items(cast(dict[str, object], root), "workflow_runs")
        if isinstance(root, dict)
        else (tuple(cast(list[object], root)) if isinstance(root, list) else ())
    )
    runs: list[WorkflowRun] = []
    for item in raw_runs:
        if not isinstance(item, dict):
            continue
        m = cast(dict[str, object], item)
        runs.append(
            WorkflowRun(
                run_id=_json_int(m, "id") or _json_int(m, "databaseId"),
                name=_json_str(m, "name"),
                workflow_file=workflow_file,
                event=_json_str(m, "event"),
                head_branch=_json_str(m, "head_branch") or _json_str(m, "headBranch"),
                head_sha=_json_str(m, "head_sha") or _json_str(m, "headSha"),
                status=parse_run_status(m.get("status")),
                conclusion=parse_run_conclusion(m.get("conclusion")),
                html_url=_json_str(m, "html_url") or _json_str(m, "url"),
                created_at=_json_str(m, "created_at") or _json_str(m, "createdAt"),
                display_title=_json_str(m, "display_title")
                or _json_str(m, "displayTitle"),
            )
        )
    return tuple(runs)


# stringly: edge
def parse_release_attempt_issues(payload: str) -> tuple[ReleaseAttemptIssue, ...]:
    issues: list[ReleaseAttemptIssue] = []
    for item in _json_root_list(payload):
        if not isinstance(item, dict):
            continue
        mapping = cast(dict[str, object], item)
        if "pull_request" in mapping:
            continue
        title = _json_str(mapping, "title")
        if title.lower().startswith(RELEASE_ATTEMPT_PREFIX):
            issues.append(
                ReleaseAttemptIssue(
                    number=_json_int(mapping, "number"),
                    title=title,
                    html_url=_json_str(mapping, "html_url")
                    or _json_str(mapping, "url"),
                )
            )
    return tuple(issues)


# stringly: edge
def parse_merge_queue_ejections(
    payload: str,
) -> tuple[MergeQueueEjection, ...]:
    """Parse GraphQL timeline items for RemovedFromMergeQueueEvent entries."""
    root = _json_root_object(payload)
    if not isinstance(root, dict):
        return ()
    data = cast(dict[str, object], root).get("data")
    repo_obj = (
        cast(dict[str, object], data).get("repository")
        if isinstance(data, dict)
        else None
    )
    prs_obj = (
        cast(dict[str, object], repo_obj).get("pullRequests")
        if isinstance(repo_obj, dict)
        else None
    )
    ejections: list[MergeQueueEjection] = []
    for pr in _json_items(prs_obj, "nodes"):
        pr_number = _json_int(pr, "number")
        timeline = (
            cast(dict[str, object], pr).get("timelineItems")
            if isinstance(pr, dict)
            else None
        )
        for node in _json_items(timeline, "nodes"):
            created_at = _json_str(node, "createdAt")
            if not created_at:
                continue
            detail = _json_str(node, "reason") or "RemovedFromMergeQueueEvent"
            ejections.append(
                MergeQueueEjection(
                    pr_number=pr_number,
                    created_at=created_at,
                    detail=detail,
                )
            )
    return tuple(ejections)


# stringly: edge
def parse_cancelled_pr_checks(payload: str) -> tuple[CancelledPrCheck, ...]:
    """Parse GraphQL open-PR check-run query for CANCELLED check runs."""
    root = _json_root_object(payload)
    if not isinstance(root, dict):
        return ()
    data = cast(dict[str, object], root).get("data")
    repo_obj = (
        cast(dict[str, object], data).get("repository")
        if isinstance(data, dict)
        else None
    )
    prs_obj = (
        cast(dict[str, object], repo_obj).get("pullRequests")
        if isinstance(repo_obj, dict)
        else None
    )
    cancelled: list[CancelledPrCheck] = []
    for pr in _json_items(prs_obj, "nodes"):
        pr_number = _json_int(pr, "number")
        pr_title = _json_str(pr, "title")
        commits = (
            cast(dict[str, object], pr).get("commits") if isinstance(pr, dict) else None
        )
        for commit_node in _json_items(commits, "nodes"):
            commit = (
                cast(dict[str, object], commit_node).get("commit")
                if isinstance(commit_node, dict)
                else None
            )
            rollup = (
                cast(dict[str, object], commit).get("statusCheckRollup")
                if isinstance(commit, dict)
                else None
            )
            contexts = (
                cast(dict[str, object], rollup).get("contexts")
                if isinstance(rollup, dict)
                else None
            )
            for ctx in _json_items(contexts, "nodes"):
                if not isinstance(ctx, dict):
                    continue
                ctx_map = cast(dict[str, object], ctx)
                conclusion = parse_run_conclusion(ctx_map.get("conclusion"))
                if conclusion is not RunConclusion.CANCELLED:
                    continue
                cancelled.append(
                    CancelledPrCheck(
                        pr_number=pr_number,
                        pr_title=pr_title,
                        check_name=_json_str(ctx_map, "name"),
                        check_run_id=_json_int(ctx_map, "databaseId"),
                        html_url=_json_str(ctx_map, "detailsUrl"),
                    )
                )
    return tuple(cancelled)


# stringly: edge
def parse_run_jobs(payload: str) -> tuple[RunJob, ...]:
    root = _json_root_object(payload)
    jobs: list[RunJob] = []
    for item in _json_items(root, "jobs"):
        if not isinstance(item, dict):
            continue
        mapping = cast(dict[str, object], item)
        jobs.append(
            RunJob(
                job_id=_json_int(mapping, "id"),
                name=_json_str(mapping, "name"),
                status=parse_run_status(mapping.get("status")),
                conclusion=parse_run_conclusion(mapping.get("conclusion")),
                html_url=_json_str(mapping, "html_url"),
            )
        )
    return tuple(jobs)


# stringly: edge
def parse_check_annotations(payload: str, job: RunJob) -> tuple[CheckAnnotation, ...]:
    annotations: list[CheckAnnotation] = []
    for item in _json_root_list(payload):
        if not isinstance(item, dict):
            continue
        mapping = cast(dict[str, object], item)
        annotations.append(
            CheckAnnotation(
                job_id=job.job_id,
                job_name=job.name,
                job_conclusion=job.conclusion,
                level=parse_annotation_level(mapping.get("annotation_level")),
                title=_json_str(mapping, "title"),
                message=_json_str(mapping, "message"),
                path=_json_str(mapping, "path"),
                start_line=_json_int(mapping, "start_line"),
            )
        )
    return tuple(annotations)


def is_dry_run_release(run: WorkflowRun) -> bool:
    """Return True when an auto-release run is a dry run."""
    return run.display_title.startswith(DRY_RUN_TITLE_PREFIX)


def latest_completed(
    runs: Sequence[WorkflowRun], *, skip_dry_run: bool = False
) -> WorkflowRun | None:
    """Return the first completed run in newest-first order."""
    for run in runs:
        if run.status is not RunStatus.COMPLETED:
            continue
        if skip_dry_run and is_dry_run_release(run):
            continue
        return run
    return None


def consecutive_failure_streak(runs: Sequence[WorkflowRun]) -> int:
    """Count consecutive failing/cancelled completed runs starting from newest."""
    streak = 0
    for run in runs:
        if run.status is not RunStatus.COMPLETED:
            continue
        if run.conclusion in ALARM_CONCLUSIONS:
            streak += 1
        else:
            break
    return streak


def _cadence_threshold(cadence: Cadence) -> int:
    match cadence:
        case Cadence.DAILY:
            return DAILY_DEGRADED_STREAK
        case Cadence.WEEKLY:
            return WEEKLY_DEGRADED_STREAK


def evaluate_cb1_main_ci(runs: Sequence[WorkflowRun]) -> SignalReport:
    """Evaluate CB-1: latest completed `ci.yml` push on `main`."""
    latest = latest_completed(runs)
    if latest is None:
        return SignalReport(
            code=SignalCode.CB1_MAIN_CI,
            title="main CI",
            level=SignalLevel.OK,
            summary="no completed main push runs found",
        )
    if latest.conclusion in ALARM_CONCLUSIONS:
        return SignalReport(
            code=SignalCode.CB1_MAIN_CI,
            title="main CI",
            level=SignalLevel.RED,
            summary=f"latest main CI run #{latest.run_id} failed ({latest.head_sha[:12]})",
            urls=(latest.html_url,) if latest.html_url else (),
        )
    return SignalReport(
        code=SignalCode.CB1_MAIN_CI,
        title="main CI",
        level=SignalLevel.OK,
        summary=f"latest main CI run #{latest.run_id} passed ({latest.head_sha[:12]})",
        urls=(latest.html_url,) if latest.html_url else (),
    )


def _recent_ejections(
    ejections: Sequence[MergeQueueEjection], now: datetime
) -> tuple[MergeQueueEjection, ...]:
    cutoff = now - timedelta(hours=MERGE_QUEUE_WINDOW_HOURS)
    recent: list[MergeQueueEjection] = []
    for ejection in ejections:
        when = parse_timestamp(ejection.created_at)
        if when is not None and when >= cutoff:
            recent.append(ejection)
    return tuple(recent)


def evaluate_cb2_merge_queue(
    runs: Sequence[WorkflowRun],
    ejections: Sequence[MergeQueueEjection],
    now: datetime,
) -> SignalReport:
    """Evaluate CB-2: merge_group CI and 24h merge-queue ejections."""
    recent = _recent_ejections(ejections, now)
    latest = latest_completed(runs)
    urls = (latest.html_url,) if latest is not None and latest.html_url else ()
    if len(recent) >= 2:
        prs = ", ".join(f"#{e.pr_number}" for e in recent[:5])
        return SignalReport(
            code=SignalCode.CB2_MERGE_QUEUE,
            title="Merge Queue",
            level=SignalLevel.RED,
            summary=f"{len(recent)} merge-queue ejections in 24h ({prs})",
            urls=urls,
        )
    if latest is not None and latest.conclusion in ALARM_CONCLUSIONS:
        return SignalReport(
            code=SignalCode.CB2_MERGE_QUEUE,
            title="Merge Queue",
            level=SignalLevel.DEGRADED,
            summary=f"latest merge_group run #{latest.run_id} failed; {len(recent)} ejection(s) in 24h",
            urls=urls,
        )
    if len(recent) == 1:
        return SignalReport(
            code=SignalCode.CB2_MERGE_QUEUE,
            title="Merge Queue",
            level=SignalLevel.DEGRADED,
            summary=f"1 merge-queue ejection in 24h (#{recent[0].pr_number})",
            urls=urls,
        )
    return SignalReport(
        code=SignalCode.CB2_MERGE_QUEUE,
        title="Merge Queue",
        level=SignalLevel.OK,
        summary="0 merge-queue ejections in 24h",
        urls=urls,
    )


def evaluate_cb3_auto_release(
    runs: Sequence[WorkflowRun],
    attempt_issues: Sequence[ReleaseAttemptIssue],
) -> SignalReport:
    """Evaluate CB-3: non-dry-run Auto Release runs + open release attempt issues."""
    latest = latest_completed(runs, skip_dry_run=True)
    red_parts: list[str] = []
    urls: list[str] = []
    if latest is not None and latest.conclusion in ALARM_CONCLUSIONS:
        red_parts.append(f"Auto Release run #{latest.run_id} failed")
        if latest.html_url:
            urls.append(latest.html_url)
    if len(attempt_issues) >= 2:
        nums = ", ".join(f"#{issue.number}" for issue in attempt_issues)
        red_parts.append(
            f"{len(attempt_issues)} duplicate open release attempt issues ({nums})"
        )
        urls.extend(issue.html_url for issue in attempt_issues if issue.html_url)
    if red_parts:
        return SignalReport(
            code=SignalCode.CB3_AUTO_RELEASE,
            title="Auto Release",
            level=SignalLevel.RED,
            summary="; ".join(red_parts),
            urls=tuple(urls),
        )
    release_note = (
        f"latest Auto Release #{latest.run_id} passed"
        if latest is not None
        else "no completed non-dry-run Auto Release runs"
    )
    return SignalReport(
        code=SignalCode.CB3_AUTO_RELEASE,
        title="Auto Release",
        level=SignalLevel.OK,
        summary=f"{release_note}; {len(attempt_issues)} open release attempt issue(s)",
        urls=(latest.html_url,) if latest is not None and latest.html_url else (),
    )


def evaluate_cb4_cancelled_checks(
    cancelled: Sequence[CancelledPrCheck],
) -> SignalReport:
    """Evaluate CB-4: open PRs with CANCELLED check runs."""
    if not cancelled:
        return SignalReport(
            code=SignalCode.CB4_CANCELLED_CHECKS,
            title="Cancelled PR Checks",
            level=SignalLevel.OK,
            summary="no open PRs with CANCELLED check runs",
        )
    sample = ", ".join(
        f"PR #{item.pr_number} ({item.check_name})" for item in cancelled[:4]
    )
    urls = tuple(item.html_url for item in cancelled[:4] if item.html_url)
    return SignalReport(
        code=SignalCode.CB4_CANCELLED_CHECKS,
        title="Cancelled PR Checks",
        level=SignalLevel.DEGRADED,
        summary=(
            f"{len(cancelled)} CANCELLED check run(s) on open PRs: {sample} "
            "(inspect with --annotations <run-id> before calling a flake)"
        ),
        urls=urls,
    )


def evaluate_scheduled_suites(
    histories: Sequence[ScheduledSuiteHistory],
) -> tuple[ScheduledSuiteReport, ...]:
    """Evaluate streak degradation for every scheduled workflow."""
    reports: list[ScheduledSuiteReport] = []
    for history in histories:
        latest = latest_completed(history.runs)
        streak = consecutive_failure_streak(history.runs)
        threshold = _cadence_threshold(history.spec.cadence)
        reports.append(
            ScheduledSuiteReport(
                spec=history.spec,
                latest_conclusion=(
                    latest.conclusion if latest is not None else RunConclusion.NONE
                ),
                failure_streak=streak,
                latest_url=latest.html_url if latest is not None else "",
                degraded=streak >= threshold,
            )
        )
    return tuple(reports)


def evaluate_cb5_scheduled_suites(
    suite_reports: Sequence[ScheduledSuiteReport],
) -> SignalReport:
    """Evaluate CB-5: degraded scheduled workflow streaks."""
    degraded = tuple(report for report in suite_reports if report.degraded)
    if not degraded:
        return SignalReport(
            code=SignalCode.CB5_SCHEDULED_SUITES,
            title="Scheduled Suites",
            level=SignalLevel.OK,
            summary=f"all {len(suite_reports)} scheduled workflows below streak threshold",
        )
    names = ", ".join(
        f"{item.spec.display_name} ({item.failure_streak}x)" for item in degraded
    )
    urls = tuple(item.latest_url for item in degraded if item.latest_url)
    return SignalReport(
        code=SignalCode.CB5_SCHEDULED_SUITES,
        title="Scheduled Suites",
        level=SignalLevel.DEGRADED,
        summary=f"{len(degraded)} degraded scheduled suite(s): {names}",
        urls=urls,
    )


def compute_verdict(signals: Sequence[SignalReport]) -> PipelineVerdict:
    """Combine per-signal levels into a single PipelineVerdict."""
    if any(signal.level is SignalLevel.RED for signal in signals):
        return PipelineVerdict.RED_STOP_THE_LINE
    if any(signal.level is SignalLevel.DEGRADED for signal in signals):
        return PipelineVerdict.DEGRADED
    return PipelineVerdict.GREEN


def verdict_exit_code(verdict: PipelineVerdict) -> int:
    """Map a PipelineVerdict to its CLI exit code."""
    match verdict:
        case PipelineVerdict.GREEN:
            return 0
        case PipelineVerdict.DEGRADED:
            return 1
        case PipelineVerdict.RED_STOP_THE_LINE:
            return 2


@dataclass(frozen=True)
class _RedReleaseStreak:
    first_red_run_id: int
    latest_url: str
    hours: float | None


def _contiguous_red_release_streak(
    runs: Sequence[WorkflowRun], now: datetime
) -> _RedReleaseStreak | None:
    completed_non_dry = [
        run
        for run in runs
        if run.status is RunStatus.COMPLETED and not is_dry_run_release(run)
    ]
    if (
        not completed_non_dry
        or completed_non_dry[0].conclusion not in ALARM_CONCLUSIONS
    ):
        return None
    first_red = completed_non_dry[0]
    for run in completed_non_dry[1:]:
        if run.conclusion in ALARM_CONCLUSIONS:
            first_red = run
        else:
            break
    first_ts = parse_timestamp(first_red.created_at)
    hours = (
        max(0.0, (now - first_ts).total_seconds() / 3600.0)
        if first_ts is not None
        else None
    )
    return _RedReleaseStreak(
        first_red_run_id=first_red.run_id,
        latest_url=completed_non_dry[0].html_url,
        hours=hours,
    )


def evaluate_cb6_release_blackout(inp: ReleaseBlackoutInput) -> SignalReport:
    """Evaluate CB-6: >= 24h continuous red Auto Release, >= 48h unpublished
    Cargo.toml version, or expired/invalid 48h ci/fleet-patch-lease.toml.
    """
    red_reasons: list[str] = []
    ok_notes: list[str] = []
    urls: list[str] = []

    streak = _contiguous_red_release_streak(inp.auto_release_runs, inp.now)
    if streak is None:
        ok_notes.append("no active >=24h Auto Release blackout")
    elif streak.hours is None:
        ok_notes.append("Auto Release red timestamp unavailable")
    elif streak.hours >= RELEASE_BLACKOUT_RED_HOURS:
        red_reasons.append(
            f"Auto Release continuously red for {streak.hours:.1f}h "
            f"(>= {RELEASE_BLACKOUT_RED_HOURS}h threshold; since run #{streak.first_red_run_id})"
        )
        if streak.latest_url:
            urls.append(streak.latest_url)
    else:
        ok_notes.append(
            f"Auto Release red {streak.hours:.1f}h (< {RELEASE_BLACKOUT_RED_HOURS}h blackout alarm)"
        )

    if inp.cargo_version_unpublished_since is not None:
        unpublished_hours = max(
            0.0,
            (inp.now - inp.cargo_version_unpublished_since).total_seconds() / 3600.0,
        )
        if unpublished_hours >= UNPUBLISHED_VERSION_ALARM_HOURS:
            red_reasons.append(
                f"Cargo.toml version unpublished for {unpublished_hours:.1f}h "
                f"(>= {UNPUBLISHED_VERSION_ALARM_HOURS}h threshold)"
            )
        else:
            ok_notes.append(
                f"unpublished Cargo.toml age {unpublished_hours:.1f}h "
                f"(< {UNPUBLISHED_VERSION_ALARM_HOURS}h)"
            )

    lease_eval = _lease.evaluate_fleet_patch_lease(inp.fleet_patch_lease)
    if lease_eval.is_violation:
        red_reasons.append(lease_eval.summary)
    else:
        ok_notes.append(lease_eval.summary)

    level = SignalLevel.RED if red_reasons else SignalLevel.OK
    summary = "; ".join(red_reasons if red_reasons else ok_notes)
    return SignalReport(
        code=SignalCode.CB6_RELEASE_BLACKOUT_OR_PATCH_LEASE,
        title="Release Blackout / Patch Lease",
        level=level,
        summary=summary,
        urls=tuple(urls),
    )


def evaluate_snapshot(
    snapshot: PipelineSnapshot,
    *,
    now: datetime | None = None,
) -> PipelineHealthReport:
    """Pure evaluation of a PipelineSnapshot into a PipelineHealthReport."""
    current = now if now is not None else default_clock()
    scheduled_reports = evaluate_scheduled_suites(snapshot.scheduled_runs)
    lease_input = (
        snapshot.fleet_patch_lease
        if snapshot.fleet_patch_lease is not None
        else _lease.LeaseEvaluationInput(
            present=False, lease=None, parse_error=None, now=current
        )
    )
    signals = (
        evaluate_cb1_main_ci(snapshot.main_ci_runs),
        evaluate_cb2_merge_queue(
            snapshot.merge_group_runs, snapshot.merge_queue_ejections, current
        ),
        evaluate_cb3_auto_release(
            snapshot.auto_release_runs, snapshot.release_attempt_issues
        ),
        evaluate_cb4_cancelled_checks(snapshot.cancelled_pr_checks),
        evaluate_cb5_scheduled_suites(scheduled_reports),
        evaluate_cb6_release_blackout(
            ReleaseBlackoutInput(
                auto_release_runs=snapshot.auto_release_runs,
                fleet_patch_lease=lease_input,
                now=current,
                cargo_version_unpublished_since=snapshot.cargo_version_unpublished_since,
            )
        ),
    )
    return PipelineHealthReport(
        repo=snapshot.repo,
        verdict=compute_verdict(signals),
        signals=signals,
        scheduled=scheduled_reports,
        checked_at=current.strftime("%Y-%m-%dT%H:%M:%SZ"),
        probe_errors=snapshot.probe_errors,
    )


def _gh_api(
    runner: CommandRunner,
    endpoint: str,
    timeout: float,
    *,
    gh_bin: str = "gh",
    extra_args: Sequence[str] = (),
) -> CommandOutput:
    return runner([gh_bin, "api", endpoint, *extra_args], timeout)


@dataclass(frozen=True)
class _RepoSlug:
    owner: str
    name: str


def _split_repo(repo: str) -> _RepoSlug:
    owner, _, name = repo.partition("/")
    return _RepoSlug(owner=owner, name=name)


_MERGE_QUEUE_GRAPHQL = """
query($owner: String!, $name: String!) {
  repository(owner: $owner, name: $name) {
    pullRequests(last: 25, states: [OPEN, MERGED, CLOSED]) {
      nodes {
        number
        timelineItems(last: 10, itemTypes: [REMOVED_FROM_MERGE_QUEUE_EVENT]) {
          nodes {
            ... on RemovedFromMergeQueueEvent {
              createdAt
              reason
            }
          }
        }
      }
    }
  }
}
""".strip()

_CANCELLED_CHECKS_GRAPHQL = """
query($owner: String!, $name: String!) {
  repository(owner: $owner, name: $name) {
    pullRequests(first: 25, states: [OPEN], orderBy: {field: UPDATED_AT, direction: DESC}) {
      nodes {
        number
        title
        commits(last: 1) {
          nodes {
            commit {
              statusCheckRollup {
                contexts(first: 50) {
                  nodes {
                    ... on CheckRun {
                      name
                      conclusion
                      databaseId
                      detailsUrl
                    }
                  }
                }
              }
            }
          }
        }
      }
    }
  }
}
""".strip()


def _fetch_workflow_runs(
    runner: CommandRunner,
    repo: str,
    workflow_file: str,
    query: str,
    timeout: float,
    errors: list[str],
    *,
    gh_bin: str = "gh",
) -> tuple[WorkflowRun, ...]:
    endpoint = f"repos/{repo}/actions/workflows/{workflow_file}/runs?{query}"
    out = _gh_api(runner, endpoint, timeout, gh_bin=gh_bin)
    if out.returncode != 0:
        errors.append(
            f"{workflow_file} ({query}): {(out.stderr or out.stdout).strip() or 'gh api error'}"
        )
        return ()
    return parse_workflow_runs(out.stdout, workflow_file)


def _fetch_graphql(
    runner: CommandRunner,
    repo: str,
    query: str,
    label: str,
    timeout: float,
    errors: list[str],
    *,
    gh_bin: str = "gh",
) -> str | None:
    slug = _split_repo(repo)
    owner, name = slug.owner, slug.name
    out = _gh_api(
        runner,
        "graphql",
        timeout,
        gh_bin=gh_bin,
        extra_args=(
            "-f",
            f"query={query}",
            "-f",
            f"owner={owner}",
            "-f",
            f"name={name}",
        ),
    )
    if out.returncode != 0:
        errors.append(
            f"{label}: {(out.stderr or out.stdout).strip() or 'graphql error'}"
        )
        return None
    return out.stdout


def collect_snapshot(
    *,
    repo: str = DEFAULT_REPO,
    runner: CommandRunner = default_runner,
    timeout: float = DEFAULT_TIMEOUT_SECS,
    gh_bin: str = "gh",
    scheduled_workflows: Sequence[ScheduledWorkflowSpec] = SCHEDULED_WORKFLOWS,
    lease_path: Path = _lease.DEFAULT_LEASE_PATH,
    now: datetime | None = None,
) -> PipelineSnapshot:
    """Query GitHub APIs via `gh api` and return a typed PipelineSnapshot."""
    errors: list[str] = []
    main_ci = _fetch_workflow_runs(
        runner,
        repo,
        "ci.yml",
        "branch=main&event=push&per_page=10",
        timeout,
        errors,
        gh_bin=gh_bin,
    )
    merge_group = _fetch_workflow_runs(
        runner,
        repo,
        "ci.yml",
        "event=merge_group&per_page=10",
        timeout,
        errors,
        gh_bin=gh_bin,
    )
    auto_release = _fetch_workflow_runs(
        runner,
        repo,
        "auto-release.yml",
        "per_page=10",
        timeout,
        errors,
        gh_bin=gh_bin,
    )

    issues_out = _gh_api(
        runner, f"repos/{repo}/issues?state=open&per_page=100", timeout, gh_bin=gh_bin
    )
    if issues_out.returncode == 0:
        attempt_issues = parse_release_attempt_issues(issues_out.stdout)
    else:
        errors.append(
            f"issues: {(issues_out.stderr or issues_out.stdout).strip() or 'gh api error'}"
        )
        attempt_issues = ()

    mq_raw = _fetch_graphql(
        runner,
        repo,
        _MERGE_QUEUE_GRAPHQL,
        "merge-queue-events",
        timeout,
        errors,
        gh_bin=gh_bin,
    )
    ejections = parse_merge_queue_ejections(mq_raw) if mq_raw is not None else ()

    cancelled_raw = _fetch_graphql(
        runner,
        repo,
        _CANCELLED_CHECKS_GRAPHQL,
        "open-pr-cancelled-checks",
        timeout,
        errors,
        gh_bin=gh_bin,
    )
    cancelled = (
        parse_cancelled_pr_checks(cancelled_raw) if cancelled_raw is not None else ()
    )

    scheduled_histories: list[ScheduledSuiteHistory] = []
    for spec in scheduled_workflows:
        runs = _fetch_workflow_runs(
            runner,
            repo,
            spec.workflow_file,
            "event=schedule&per_page=10",
            timeout,
            errors,
            gh_bin=gh_bin,
        )
        scheduled_histories.append(ScheduledSuiteHistory(spec=spec, runs=runs))

    return PipelineSnapshot(
        repo=repo,
        main_ci_runs=main_ci,
        merge_group_runs=merge_group,
        merge_queue_ejections=ejections,
        auto_release_runs=auto_release,
        release_attempt_issues=attempt_issues,
        cancelled_pr_checks=cancelled,
        scheduled_runs=tuple(scheduled_histories),
        probe_errors=tuple(errors),
        fleet_patch_lease=_lease.load_lease_input(lease_path, now=now),
    )


def probe_pipeline_health(
    *,
    repo: str = DEFAULT_REPO,
    runner: CommandRunner = default_runner,
    clock: Clock = default_clock,
    timeout: float = DEFAULT_TIMEOUT_SECS,
    gh_bin: str = "gh",
    scheduled_workflows: Sequence[ScheduledWorkflowSpec] = SCHEDULED_WORKFLOWS,
    lease_path: Path = _lease.DEFAULT_LEASE_PATH,
) -> PipelineHealthReport:
    """Collect live GitHub pipeline state and evaluate CB-1..CB-6."""
    current = clock()
    snapshot = collect_snapshot(
        repo=repo,
        runner=runner,
        timeout=timeout,
        gh_bin=gh_bin,
        scheduled_workflows=scheduled_workflows,
        lease_path=lease_path,
        now=current,
    )
    return evaluate_snapshot(snapshot, now=current)


def probe_stop_the_line_fast(
    *,
    repo: str = DEFAULT_REPO,
    runner: CommandRunner = default_runner,
    timeout: float = FAST_TIMEOUT_SECS,
    gh_bin: str = "gh",
    lease_path: Path = _lease.DEFAULT_LEASE_PATH,
    clock: Clock = default_clock,
) -> FastHealthReport:
    """Fast 2-call Stop-the-Line check (main CI + Auto Release + 48h patch lease)."""
    lease_eval = _lease.evaluate_fleet_patch_lease(
        _lease.load_lease_input(lease_path, now=clock())
    )
    if lease_eval.is_violation:
        return FastHealthReport(
            repo=repo,
            verdict=PipelineVerdict.RED_STOP_THE_LINE,
            main_ci=None,
            auto_release=None,
            failing_urls=(),
            summary=f"CB-6: {lease_eval.summary}",
        )

    main_out = _gh_api(
        runner,
        f"repos/{repo}/actions/workflows/ci.yml/runs?branch=main&event=push&per_page=5",
        timeout,
        gh_bin=gh_bin,
    )
    if main_out.returncode != 0:
        err = (main_out.stderr or main_out.stdout).strip() or "gh api failed"
        return FastHealthReport(
            repo=repo,
            verdict=PipelineVerdict.GREEN,
            main_ci=None,
            auto_release=None,
            failing_urls=(),
            summary="unable to query main CI (fail-open)",
            probe_error=err,
        )

    release_out = _gh_api(
        runner,
        f"repos/{repo}/actions/workflows/auto-release.yml/runs?per_page=10",
        timeout,
        gh_bin=gh_bin,
    )
    if release_out.returncode != 0:
        err = (release_out.stderr or release_out.stdout).strip() or "gh api failed"
        return FastHealthReport(
            repo=repo,
            verdict=PipelineVerdict.GREEN,
            main_ci=latest_completed(parse_workflow_runs(main_out.stdout, "ci.yml")),
            auto_release=None,
            failing_urls=(),
            summary="unable to query Auto Release (fail-open)",
            probe_error=err,
        )

    main_latest = latest_completed(parse_workflow_runs(main_out.stdout, "ci.yml"))
    rel_latest = latest_completed(
        parse_workflow_runs(release_out.stdout, "auto-release.yml"),
        skip_dry_run=True,
    )

    reasons: list[str] = []
    urls: list[str] = []
    if main_latest is not None and main_latest.conclusion in ALARM_CONCLUSIONS:
        reasons.append(f"main CI run #{main_latest.run_id} is red")
        if main_latest.html_url:
            urls.append(main_latest.html_url)
    if rel_latest is not None and rel_latest.conclusion in ALARM_CONCLUSIONS:
        reasons.append(f"Auto Release run #{rel_latest.run_id} is red")
        if rel_latest.html_url:
            urls.append(rel_latest.html_url)

    if reasons:
        return FastHealthReport(
            repo=repo,
            verdict=PipelineVerdict.RED_STOP_THE_LINE,
            main_ci=main_latest,
            auto_release=rel_latest,
            failing_urls=tuple(urls),
            summary="; ".join(reasons),
        )
    return FastHealthReport(
        repo=repo,
        verdict=PipelineVerdict.GREEN,
        main_ci=main_latest,
        auto_release=rel_latest,
        failing_urls=(),
        summary="main CI: passing | Auto Release: passing",
    )


def fetch_run_annotations(
    run_id: int,
    *,
    repo: str = DEFAULT_REPO,
    runner: CommandRunner = default_runner,
    timeout: float = DEFAULT_TIMEOUT_SECS,
    gh_bin: str = "gh",
) -> tuple[CheckAnnotation, ...]:
    """Fetch check-run annotations for every failed or cancelled job in a run."""
    jobs_out = _gh_api(
        runner,
        f"repos/{repo}/actions/runs/{run_id}/jobs?per_page=100",
        timeout,
        gh_bin=gh_bin,
    )
    if jobs_out.returncode != 0:
        raise RuntimeError(
            f"failed to fetch jobs for run {run_id}: "
            f"{(jobs_out.stderr or jobs_out.stdout).strip()}"
        )
    results: list[CheckAnnotation] = []
    for job in parse_run_jobs(jobs_out.stdout):
        if job.conclusion not in ALARM_CONCLUSIONS:
            continue
        ann_out = _gh_api(
            runner,
            f"repos/{repo}/check-runs/{job.job_id}/annotations",
            timeout,
            gh_bin=gh_bin,
        )
        if ann_out.returncode != 0:
            results.append(
                CheckAnnotation(
                    job_id=job.job_id,
                    job_name=job.name,
                    job_conclusion=job.conclusion,
                    level=AnnotationLevel.WARNING,
                    title="annotations-fetch-failed",
                    message=(ann_out.stderr or ann_out.stdout).strip(),
                    path="",
                    start_line=0,
                )
            )
            continue
        parsed = parse_check_annotations(ann_out.stdout, job)
        if parsed:
            results.extend(parsed)
        else:
            results.append(
                CheckAnnotation(
                    job_id=job.job_id,
                    job_name=job.name,
                    job_conclusion=job.conclusion,
                    level=AnnotationLevel.NOTICE,
                    title="no-annotations",
                    message="job had no check-run annotations",
                    path="",
                    start_line=0,
                )
            )
    return tuple(results)


# stringly: edge
def format_health_table(report: PipelineHealthReport) -> str:
    lines = [
        f"Pipeline Health ({report.repo}) @ {report.checked_at}",
        f"VERDICT: {report.verdict.value}",
        "",
        "SIGNAL  LEVEL     SUMMARY",
        "------  --------  ------------------------------------------------------",
    ]
    for signal in report.signals:
        lines.append(
            f"{signal.code.value:<6}  {signal.level.value:<8}  {signal.summary}"
        )
        for url in signal.urls:
            lines.append(f"                  -> {url}")
    degraded_suites = [s for s in report.scheduled if s.degraded]
    if degraded_suites:
        lines.append("")
        lines.append("Degraded Scheduled Workflows:")
        for suite in degraded_suites:
            lines.append(
                f"  - {suite.spec.display_name} ({suite.spec.cadence.value}): "
                f"streak={suite.failure_streak} latest={suite.latest_conclusion.value} "
                f"{suite.latest_url}".rstrip()
            )
    if report.probe_errors:
        lines.append("")
        lines.append("Probe warnings:")
        for err in report.probe_errors:
            lines.append(f"  - {err}")
    return "\n".join(lines)


# stringly: edge
def format_health_json(report: PipelineHealthReport) -> str:
    payload = {
        "repo": report.repo,
        "verdict": report.verdict.value,
        "exit_code": verdict_exit_code(report.verdict),
        "checked_at": report.checked_at,
        "signals": [
            {
                "code": signal.code.value,
                "title": signal.title,
                "level": signal.level.value,
                "summary": signal.summary,
                "urls": list(signal.urls),
            }
            for signal in report.signals
        ],
        "scheduled": [
            {
                "workflow_file": suite.spec.workflow_file,
                "display_name": suite.spec.display_name,
                "cadence": suite.spec.cadence.value,
                "latest_conclusion": suite.latest_conclusion.value,
                "failure_streak": suite.failure_streak,
                "latest_url": suite.latest_url,
                "degraded": suite.degraded,
            }
            for suite in report.scheduled
        ],
        "probe_errors": list(report.probe_errors),
    }
    return json.dumps(payload, indent=2)


# stringly: edge
def format_annotations_table(
    run_id: int, annotations: Sequence[CheckAnnotation]
) -> str:
    if not annotations:
        return f"Run #{run_id}: no failed or cancelled jobs found."
    lines = [
        f"Check-Run Annotations for run #{run_id}",
        "JOB_ID       CONCLUSION  LEVEL    JOB / MESSAGE",
        "-----------  ----------  -------  --------------------------------------",
    ]
    for ann in annotations:
        loc = f" ({ann.path}:{ann.start_line})" if ann.path else ""
        title = f"[{ann.title}] " if ann.title else ""
        lines.append(
            f"{ann.job_id:<11}  {ann.job_conclusion.value:<10}  "
            f"{ann.level.value:<7}  {ann.job_name}{loc}: {title}{ann.message}"
        )
    return "\n".join(lines)


# stringly: edge
def format_annotations_json(run_id: int, annotations: Sequence[CheckAnnotation]) -> str:
    payload = {
        "run_id": run_id,
        "annotations": [
            {
                "job_id": ann.job_id,
                "job_name": ann.job_name,
                "job_conclusion": ann.job_conclusion.value,
                "level": ann.level.value,
                "title": ann.title,
                "message": ann.message,
                "path": ann.path,
                "start_line": ann.start_line,
            }
            for ann in annotations
        ],
    }
    return json.dumps(payload, indent=2)


def main(
    argv: Sequence[str] | None = None,
    *,
    runner: CommandRunner = default_runner,
    clock: Clock = default_clock,
) -> int:
    parser = argparse.ArgumentParser(
        description=(__doc__ or "").splitlines()[0],
        formatter_class=argparse.RawDescriptionHelpFormatter,
    )
    parser.add_argument("--repo", default=DEFAULT_REPO, help="owner/repo to inspect")
    parser.add_argument(
        "--timeout",
        type=float,
        default=DEFAULT_TIMEOUT_SECS,
        help="per-query timeout in seconds",
    )
    parser.add_argument(
        "--annotations",
        type=int,
        default=None,
        metavar="RUN_ID",
        help="fetch check-run annotations for all failed/cancelled jobs in RUN_ID",
    )
    parser.add_argument(
        "--json",
        action="store_true",
        dest="emit_json",
        help="emit machine-readable JSON",
    )
    args = parser.parse_args(list(argv) if argv is not None else None)

    if args.annotations is not None:
        try:
            annotations = fetch_run_annotations(
                args.annotations,
                repo=args.repo,
                runner=runner,
                timeout=args.timeout,
            )
        except RuntimeError as exc:
            print(f"pipeline_health: {exc}", file=sys.stderr)
            return 2
        if args.emit_json:
            print(format_annotations_json(args.annotations, annotations))
        else:
            print(format_annotations_table(args.annotations, annotations))
        return 0

    report = probe_pipeline_health(
        repo=args.repo,
        runner=runner,
        clock=clock,
        timeout=args.timeout,
    )
    if args.emit_json:
        print(format_health_json(report))
    else:
        print(format_health_table(report))
    return verdict_exit_code(report.verdict)


if __name__ == "__main__":
    raise SystemExit(main())
