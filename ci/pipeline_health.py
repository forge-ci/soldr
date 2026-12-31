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
import asyncio
import json
import re
import subprocess
import sys
from collections.abc import Callable, Mapping, Sequence
from dataclasses import dataclass
from datetime import datetime, timedelta, timezone
from enum import Enum
from pathlib import Path
from typing import NamedTuple, TypedDict, cast

_CI_DIR = Path(__file__).resolve().parent
_ROOT = _CI_DIR.parent
for _path in (_ROOT / "src", _CI_DIR):
    if str(_path) not in sys.path:
        sys.path.insert(0, str(_path))

import fleet_patch_lease as _lease  # noqa: E402  # pylint: disable=wrong-import-position
from _tools import (  # noqa: E402  # pylint: disable=wrong-import-position
    AsyncGhOptions,
    AsyncGitHubError,
    AsyncGitHubReadClient,
    CheckRunId,
    GitRef,
    IssueStateFilter,
    RepoSlug,
    RunConclusion,
    RunId,
    RunStatus,
    WorkflowEventFilter,
    WorkflowFile,
    async_transport_from_timed_runner,
    default_async_transport,
    parse_run_conclusion,
    parse_run_status,
)

from soldr._process import (  # noqa: E402  # pylint: disable=wrong-import-position
    run_captured,
)

DEFAULT_REPO = "forge-ci/soldr"
DEFAULT_TIMEOUT_SECS = 15.0
FAST_TIMEOUT_SECS = 5.0
MERGE_QUEUE_WINDOW_HOURS = 24


@dataclass(frozen=True)
class DegradedStreaks:
    daily: int = 3
    weekly: int = 2


DEGRADED_STREAK = DegradedStreaks()


@dataclass(frozen=True)
class ReleaseAlarms:
    blackout_red_hours: int = 24
    unpublished_version_hours: int = 48


RELEASE_ALARMS = ReleaseAlarms()


DRY_RUN_TITLE_PREFIX = "Release dry run"
RELEASE_ATTEMPT_PREFIX = "release attempt "


class PipelineVerdict(Enum):
    """Overall pipeline circuit-breaker verdict."""

    GREEN = "GREEN"
    DEGRADED = "DEGRADED"
    RED_STOP_THE_LINE = "RED_STOP_THE_LINE"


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


class WorkflowProbeState(Enum):
    """Classified evidence state for a single workflow probe."""

    PASSED = "passed"
    FAILED = "failed"
    PENDING = "pending"
    NO_APPLICABLE_RUN = "no_applicable_run"
    UNAVAILABLE = "unavailable"


class PayloadParseStatus(Enum):
    """Wire-boundary outcome of parsing a GitHub API JSON response."""

    OK = "ok"
    MALFORMED = "malformed"


class NextAction(Enum):
    """Typed remediation directive for callers of pipeline health probes."""

    NONE = "none"
    TRIAGE_RED_PIPELINE = "triage_red_pipeline"
    VERIFY_UNAVAILABLE_EVIDENCE = "verify_unavailable_evidence"
    WAIT_OR_VERIFY_PENDING = "wait_or_verify_pending"
    VERIFY_MISSING_APPLICABLE_RUN = "verify_missing_applicable_run"
    INSPECT_DEGRADED_SIGNAL = "inspect_degraded_signal"


class AnnotationLevel(Enum):
    """GitHub check-run annotation level."""

    FAILURE = "failure"
    WARNING = "warning"
    NOTICE = "notice"
    UNKNOWN = "unknown"


class CancellationKind(Enum):
    """Typed classification for a cancelled workflow job or run (soldr#5824)."""

    RUNNER_CAPACITY_STARVED = "runner_capacity_starved"
    SUPERSEDED_OR_SENTINEL = "superseded_or_sentinel"
    UNKNOWN = "unknown"


_SENTINEL_OR_JANITOR_SUBSTRINGS: tuple[str, ...] = (
    "cache janitor",
    "cache-janitor",
    "janitor",
    "cancel run (",
    "cancel-superseded",
    "cancel superseded",
    "cancel-on-",
    "sentinel",
)

_ACTIONS_RUN_JOB_URL_RE = re.compile(r"/actions/runs/(\d+)/job/(\d+)\b")


ACTIVE_RUN_STATUSES: frozenset[RunStatus] = frozenset(
    {
        RunStatus.IN_PROGRESS,
        RunStatus.QUEUED,
        RunStatus.WAITING,
        RunStatus.PENDING,
    }
)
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
    cancellation_kind: CancellationKind = CancellationKind.UNKNOWN


@dataclass(frozen=True)
class ScheduledSuiteReport:
    """Streak evaluation for one scheduled workflow."""

    spec: ScheduledWorkflowSpec
    latest_conclusion: RunConclusion
    failure_streak: int
    latest_url: str
    degraded: bool
    cancellation_kind: CancellationKind | None = None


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
    cancellation_kind: CancellationKind | None = None


@dataclass(frozen=True)
class WorkflowRunsParseResult:
    """Typed result of parsing workflow runs from a GitHub API JSON payload."""

    status: PayloadParseStatus
    runs: tuple[WorkflowRun, ...] = ()
    error: str | None = None


@dataclass(frozen=True)
class ReleaseIssuesParseResult:
    """Typed result of parsing open release-attempt issues from GitHub API JSON."""

    status: PayloadParseStatus
    issues: tuple[ReleaseAttemptIssue, ...] = ()
    error: str | None = None


@dataclass(frozen=True)
class RunJobsParseResult:
    """Typed result of parsing workflow run jobs from GitHub API JSON."""

    status: PayloadParseStatus
    jobs: tuple[RunJob, ...] = ()
    error: str | None = None


@dataclass(frozen=True)
class CheckAnnotationsParseResult:
    """Typed result of parsing check-run annotations from GitHub API JSON."""

    status: PayloadParseStatus
    annotations: tuple[CheckAnnotation, ...] = ()
    error: str | None = None


@dataclass(frozen=True)
class _GraphqlNodesResult:
    """Wire-boundary parse result for GraphQL repository.pullRequests.nodes."""

    status: PayloadParseStatus
    nodes: tuple[object, ...] = ()
    error: str | None = None


@dataclass(frozen=True)
class WorkflowProbeEvidence:
    """Typed evidence for a single workflow probe (e.g. main CI or Auto Release)."""

    label: str
    workflow_file: str
    state: WorkflowProbeState
    run: WorkflowRun | None = None
    detail: str = ""
    error: str | None = None


@dataclass(frozen=True)
class SignalReport:
    """Evaluated status of one circuit-breaker signal."""

    code: SignalCode
    title: str
    level: SignalLevel
    summary: str
    urls: tuple[str, ...] = ()
    evidence_state: WorkflowProbeState | None = None
    cancellation_kind: CancellationKind | None = None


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
    main_ci_error: str | None = None
    auto_release_error: str | None = None
    release_issues_error: str | None = None


@dataclass(frozen=True)
class ScheduledSuiteHistory:
    """Recent completed scheduled runs for one scheduled workflow."""

    spec: ScheduledWorkflowSpec
    runs: tuple[WorkflowRun, ...]
    latest_run_jobs: tuple[RunJob, ...] = ()
    cancellation_kind: CancellationKind | None = None


@dataclass(frozen=True)
class PipelineHealthReport:
    """Complete evaluated pipeline health report."""

    repo: str
    verdict: PipelineVerdict
    signals: tuple[SignalReport, ...]
    scheduled: tuple[ScheduledSuiteReport, ...]
    checked_at: str
    probe_errors: tuple[str, ...] = ()
    next_action: NextAction = NextAction.NONE
    remediation: str = ""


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
    main_evidence: WorkflowProbeEvidence | None = None
    auto_release_evidence: WorkflowProbeEvidence | None = None
    probe_errors: tuple[str, ...] = ()
    next_action: NextAction = NextAction.NONE
    remediation: str = ""


@dataclass(frozen=True)
class RunJob:
    """Typed summary of one Actions job within a workflow run."""

    job_id: int
    name: str
    status: RunStatus
    conclusion: RunConclusion
    html_url: str
    runner_id: int | None = None
    runner_name: str | None = None
    steps_count: int = 0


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


class _JsonMap(dict[str, object]):
    """Internal typed JSON object wrapper at the wire-decoding boundary (PY-002)."""


def _as_json_map(obj: object) -> _JsonMap | None:
    if not isinstance(obj, Mapping):
        return None
    return _JsonMap(cast(Mapping[str, object], obj))


# stringly: edge
def _json_str(obj: object, key: str) -> str:
    mapping = _as_json_map(obj)
    if mapping is None:
        return ""
    value = mapping.get(key)
    return value if isinstance(value, str) else ""


# stringly: edge
def _json_int(obj: object, key: str) -> int:
    mapping = _as_json_map(obj)
    if mapping is None:
        return 0
    value = mapping.get(key)
    if isinstance(value, bool):
        return 0
    return value if isinstance(value, int) else 0


# stringly: edge
def _json_optional_int(obj: object, key: str) -> int | None:
    mapping = _as_json_map(obj)
    if mapping is None:
        return None
    value = mapping.get(key)
    if isinstance(value, bool):
        return None
    return value if isinstance(value, int) else None


# stringly: edge
def _json_optional_str(obj: object, key: str) -> str | None:
    mapping = _as_json_map(obj)
    if mapping is None:
        return None
    value = mapping.get(key)
    if not isinstance(value, str):
        return None
    stripped = value.strip()
    return stripped if stripped else None


# stringly: edge
def _is_sentinel_or_janitor_job_name(name: str) -> bool:
    lowered = name.strip().lower()
    return any(marker in lowered for marker in _SENTINEL_OR_JANITOR_SUBSTRINGS)


# stringly: edge
def _cancellation_kind_wire(kind: CancellationKind) -> str:
    return kind.value


def classify_job_cancellation(job: RunJob) -> CancellationKind:
    """Classify why a workflow job concluded CANCELLED (soldr#5824).

    Identifies zero-step unassigned cancelled jobs as hosted runner capacity
    starvation and sentinel/janitor cancels as superseded/sentinel.
    """
    if job.conclusion is not RunConclusion.CANCELLED:
        return CancellationKind.UNKNOWN
    if _is_sentinel_or_janitor_job_name(job.name):
        return CancellationKind.SUPERSEDED_OR_SENTINEL
    if not job.runner_name and job.runner_id in (None, 0) and job.steps_count == 0:
        return CancellationKind.RUNNER_CAPACITY_STARVED
    return CancellationKind.UNKNOWN


def classify_run_cancellations(jobs: Sequence[RunJob]) -> CancellationKind:
    """Aggregate cancellation classification across all cancelled jobs in a run."""
    cancelled_jobs = tuple(
        job for job in jobs if job.conclusion is RunConclusion.CANCELLED
    )
    if not cancelled_jobs:
        return CancellationKind.UNKNOWN
    kinds = {classify_job_cancellation(job) for job in cancelled_jobs}
    if CancellationKind.RUNNER_CAPACITY_STARVED in kinds:
        return CancellationKind.RUNNER_CAPACITY_STARVED
    if kinds == {CancellationKind.SUPERSEDED_OR_SENTINEL}:
        return CancellationKind.SUPERSEDED_OR_SENTINEL
    return CancellationKind.UNKNOWN


@dataclass(frozen=True)
class _RunJobRef:
    """Parsed workflow run_id + job_id pair from a GitHub Actions job URL."""

    run_id: int
    job_id: int


def _extract_run_and_job_id(url: str) -> _RunJobRef | None:
    match = _ACTIONS_RUN_JOB_URL_RE.search(url)
    if match is None:
        return None
    return _RunJobRef(run_id=int(match.group(1)), job_id=int(match.group(2)))


# stringly: edge
def _json_items(obj: object, key: str) -> tuple[object, ...]:
    mapping = _as_json_map(obj)
    if mapping is None:
        return ()
    value = mapping.get(key)
    if not isinstance(value, list):
        return ()
    return tuple(cast(list[object], value))


def _json_child(obj: object, key: str) -> object:
    mapping = _as_json_map(obj)
    return mapping.get(key) if mapping is not None else None


@dataclass(frozen=True)
class _RawRunsExtractResult:
    """Internal wire-boundary result extracting raw workflow_runs entries."""

    status: PayloadParseStatus
    items: tuple[object, ...] = ()
    error: str | None = None


# stringly: edge
def _status_wire(status: RunStatus) -> str:
    return status.value


# stringly: edge
def _conclusion_wire(conclusion: RunConclusion) -> str:
    return conclusion.value


# stringly: edge
def _extract_raw_workflow_runs(payload: str) -> _RawRunsExtractResult:
    if not payload.strip():
        return _RawRunsExtractResult(
            status=PayloadParseStatus.MALFORMED,
            error="empty workflow runs response",
        )
    try:
        root: object = json.loads(payload)
    except json.JSONDecodeError as exc:
        return _RawRunsExtractResult(
            status=PayloadParseStatus.MALFORMED,
            error=f"malformed workflow runs JSON ({exc.msg})",
        )
    if isinstance(root, list):
        return _RawRunsExtractResult(
            status=PayloadParseStatus.OK,
            items=tuple(cast(list[object], root)),
        )
    root_map = _as_json_map(root)
    if root_map is None:
        return _RawRunsExtractResult(
            status=PayloadParseStatus.MALFORMED,
            error=f"unexpected workflow runs JSON root ({type(root).__name__})",
        )
    if "workflow_runs" not in root_map:
        api_msg = _json_str(root_map, "message")
        suffix = f" (message: {api_msg})" if api_msg else ""
        return _RawRunsExtractResult(
            status=PayloadParseStatus.MALFORMED,
            error=f"workflow runs JSON missing 'workflow_runs' list{suffix}",
        )
    runs_obj = root_map.get("workflow_runs")
    if not isinstance(runs_obj, list):
        return _RawRunsExtractResult(
            status=PayloadParseStatus.MALFORMED,
            error="workflow runs JSON 'workflow_runs' field is not a list",
        )
    return _RawRunsExtractResult(
        status=PayloadParseStatus.OK,
        items=tuple(cast(list[object], runs_obj)),
    )


# stringly: edge
def parse_workflow_runs_strict(
    payload: str, workflow_file: str
) -> WorkflowRunsParseResult:
    """Strictly parse GitHub Actions workflow runs, surfacing malformed JSON."""
    extracted = _extract_raw_workflow_runs(payload)
    if extracted.status is PayloadParseStatus.MALFORMED:
        return WorkflowRunsParseResult(
            status=PayloadParseStatus.MALFORMED,
            error=extracted.error or "malformed workflow runs JSON",
        )
    runs: list[WorkflowRun] = []
    for item in extracted.items:
        m = _as_json_map(item)
        if m is None:
            return WorkflowRunsParseResult(
                status=PayloadParseStatus.MALFORMED,
                error="workflow runs JSON contains non-object entry",
            )
        run_id = _json_int(m, "id") or _json_int(m, "databaseId")
        run_status = parse_run_status(m.get("status"))
        if run_id <= 0 or run_status is RunStatus.OTHER:
            return WorkflowRunsParseResult(
                status=PayloadParseStatus.MALFORMED,
                error="workflow runs JSON entry missing valid id or status",
            )
        runs.append(
            WorkflowRun(
                run_id=run_id,
                name=_json_str(m, "name"),
                workflow_file=workflow_file,
                event=_json_str(m, "event"),
                head_branch=_json_str(m, "head_branch") or _json_str(m, "headBranch"),
                head_sha=_json_str(m, "head_sha") or _json_str(m, "headSha"),
                status=run_status,
                conclusion=parse_run_conclusion(m.get("conclusion")),
                html_url=_json_str(m, "html_url") or _json_str(m, "url"),
                created_at=_json_str(m, "created_at") or _json_str(m, "createdAt"),
                display_title=_json_str(m, "display_title")
                or _json_str(m, "displayTitle"),
            )
        )
    return WorkflowRunsParseResult(status=PayloadParseStatus.OK, runs=tuple(runs))


# stringly: edge
def parse_workflow_runs(payload: str, workflow_file: str) -> tuple[WorkflowRun, ...]:
    return parse_workflow_runs_strict(payload, workflow_file).runs


# stringly: edge
def parse_release_attempt_issues_strict(payload: str) -> ReleaseIssuesParseResult:
    if not payload.strip():
        return ReleaseIssuesParseResult(
            status=PayloadParseStatus.MALFORMED,
            error="empty issues response",
        )
    try:
        parsed: object = json.loads(payload)
    except json.JSONDecodeError as exc:
        return ReleaseIssuesParseResult(
            status=PayloadParseStatus.MALFORMED,
            error=f"malformed issues JSON ({exc.msg})",
        )
    if not isinstance(parsed, list):
        return ReleaseIssuesParseResult(
            status=PayloadParseStatus.MALFORMED,
            error=f"expected issues JSON list, got {type(parsed).__name__}",
        )
    issues: list[ReleaseAttemptIssue] = []
    for item in cast(list[object], parsed):
        mapping = _as_json_map(item)
        if mapping is None:
            return ReleaseIssuesParseResult(
                status=PayloadParseStatus.MALFORMED,
                error="issues JSON contains non-object entry",
            )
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
    return ReleaseIssuesParseResult(status=PayloadParseStatus.OK, issues=tuple(issues))


# stringly: edge
def parse_release_attempt_issues(payload: str) -> tuple[ReleaseAttemptIssue, ...]:
    return parse_release_attempt_issues_strict(payload).issues


# stringly: edge
def _parse_graphql_pr_nodes(payload: str, label: str) -> _GraphqlNodesResult:
    if not payload.strip():
        return _GraphqlNodesResult(
            status=PayloadParseStatus.MALFORMED,
            error=f"{label}: empty GraphQL response",
        )
    try:
        root: object = json.loads(payload)
    except json.JSONDecodeError as exc:
        return _GraphqlNodesResult(
            status=PayloadParseStatus.MALFORMED,
            error=f"{label}: malformed GraphQL JSON ({exc.msg})",
        )
    root_map = _as_json_map(root)
    if root_map is None:
        return _GraphqlNodesResult(
            status=PayloadParseStatus.MALFORMED,
            error=f"{label}: unexpected GraphQL JSON root ({type(root).__name__})",
        )
    raw_errors = root_map.get("errors")
    if isinstance(raw_errors, list) and raw_errors:
        return _GraphqlNodesResult(
            status=PayloadParseStatus.MALFORMED,
            error=f"{label}: GraphQL returned {len(cast(list[object], raw_errors))} error(s)",
        )
    prs_map = _as_json_map(
        _json_child(_json_child(root_map.get("data"), "repository"), "pullRequests")
    )
    if prs_map is None or not isinstance(prs_map.get("nodes"), list):
        return _GraphqlNodesResult(
            status=PayloadParseStatus.MALFORMED,
            error=f"{label}: GraphQL response missing repository.pullRequests.nodes",
        )
    return _GraphqlNodesResult(
        status=PayloadParseStatus.OK,
        nodes=_json_items(prs_map, "nodes"),
    )


class MergeQueueRemovalReason(Enum):
    """Typed classification of GitHub RemovedFromMergeQueueEvent.reason."""

    MERGED = "merged"
    FAILED_CHECKS = "failed_checks"
    MERGE_CONFLICT = "merge_conflict"
    MANUAL = "manual"
    OTHER = "other"


# stringly: edge
def parse_merge_queue_removal_reason(raw: str) -> MergeQueueRemovalReason:
    cleaned = raw.strip().lower()
    if cleaned == MergeQueueRemovalReason.MERGED.value:
        return MergeQueueRemovalReason.MERGED
    if cleaned in (MergeQueueRemovalReason.FAILED_CHECKS.value, "checks_failed"):
        return MergeQueueRemovalReason.FAILED_CHECKS
    if cleaned == MergeQueueRemovalReason.MERGE_CONFLICT.value:
        return MergeQueueRemovalReason.MERGE_CONFLICT
    if cleaned == MergeQueueRemovalReason.MANUAL.value:
        return MergeQueueRemovalReason.MANUAL
    return MergeQueueRemovalReason.OTHER


# stringly: edge
def _ejections_from_pr_nodes(
    pr_nodes: Sequence[object],
) -> tuple[MergeQueueEjection, ...]:
    ejections: list[MergeQueueEjection] = []
    for pr in pr_nodes:
        pr_number = _json_int(pr, "number")
        timeline = _json_child(pr, "timelineItems")
        for node in _json_items(timeline, "nodes"):
            created_at = _json_str(node, "createdAt")
            if not created_at:
                continue
            raw_reason = _json_str(node, "reason")
            if (
                parse_merge_queue_removal_reason(raw_reason)
                is MergeQueueRemovalReason.MERGED
            ):
                continue
            detail = raw_reason or "RemovedFromMergeQueueEvent"
            ejections.append(
                MergeQueueEjection(
                    pr_number=pr_number,
                    created_at=created_at,
                    detail=detail,
                )
            )
    return tuple(ejections)


# stringly: edge
def parse_merge_queue_ejections(
    payload: str,
) -> tuple[MergeQueueEjection, ...]:
    """Parse GraphQL timeline items for RemovedFromMergeQueueEvent entries."""
    parsed = _parse_graphql_pr_nodes(payload, "merge-queue-events")
    if parsed.status is PayloadParseStatus.MALFORMED:
        return ()
    return _ejections_from_pr_nodes(parsed.nodes)


# stringly: edge
def _cancelled_from_pr_nodes(
    pr_nodes: Sequence[object],
) -> tuple[CancelledPrCheck, ...]:
    cancelled: list[CancelledPrCheck] = []
    for pr in pr_nodes:
        pr_number = _json_int(pr, "number")
        pr_title = _json_str(pr, "title")
        commits = _json_child(pr, "commits")
        for commit_node in _json_items(commits, "nodes"):
            contexts = _json_child(
                _json_child(_json_child(commit_node, "commit"), "statusCheckRollup"),
                "contexts",
            )
            for ctx in _json_items(contexts, "nodes"):
                ctx_map = _as_json_map(ctx)
                if ctx_map is None:
                    continue
                conclusion = parse_run_conclusion(ctx_map.get("conclusion"))
                if conclusion is not RunConclusion.CANCELLED:
                    continue
                check_name = _json_str(ctx_map, "name")
                cancel_kind = (
                    CancellationKind.SUPERSEDED_OR_SENTINEL
                    if _is_sentinel_or_janitor_job_name(check_name)
                    else CancellationKind.UNKNOWN
                )
                cancelled.append(
                    CancelledPrCheck(
                        pr_number=pr_number,
                        pr_title=pr_title,
                        check_name=check_name,
                        check_run_id=_json_int(ctx_map, "databaseId"),
                        html_url=_json_str(ctx_map, "detailsUrl"),
                        cancellation_kind=cancel_kind,
                    )
                )
    return tuple(cancelled)


# stringly: edge
def parse_cancelled_pr_checks(payload: str) -> tuple[CancelledPrCheck, ...]:
    """Parse GraphQL open-PR check-run query for CANCELLED check runs."""
    parsed = _parse_graphql_pr_nodes(payload, "open-pr-cancelled-checks")
    if parsed.status is PayloadParseStatus.MALFORMED:
        return ()
    return _cancelled_from_pr_nodes(parsed.nodes)


# stringly: edge
def parse_run_jobs_strict(payload: str) -> RunJobsParseResult:
    if not payload.strip():
        return RunJobsParseResult(
            status=PayloadParseStatus.MALFORMED,
            error="empty jobs response",
        )
    try:
        root: object = json.loads(payload)
    except json.JSONDecodeError as exc:
        return RunJobsParseResult(
            status=PayloadParseStatus.MALFORMED,
            error=f"malformed jobs JSON ({exc.msg})",
        )
    root_map = _as_json_map(root)
    if root_map is None or not isinstance(root_map.get("jobs"), list):
        return RunJobsParseResult(
            status=PayloadParseStatus.MALFORMED,
            error="jobs JSON missing 'jobs' list",
        )
    jobs: list[RunJob] = []
    for item in _json_items(root_map, "jobs"):
        mapping = _as_json_map(item)
        if mapping is None:
            return RunJobsParseResult(
                status=PayloadParseStatus.MALFORMED,
                error="jobs JSON contains non-object entry",
            )
        jobs.append(
            RunJob(
                job_id=_json_int(mapping, "id"),
                name=_json_str(mapping, "name"),
                status=parse_run_status(mapping.get("status")),
                conclusion=parse_run_conclusion(mapping.get("conclusion")),
                html_url=_json_str(mapping, "html_url"),
                runner_id=_json_optional_int(mapping, "runner_id"),
                runner_name=_json_optional_str(mapping, "runner_name"),
                steps_count=len(_json_items(mapping, "steps")),
            )
        )
    return RunJobsParseResult(status=PayloadParseStatus.OK, jobs=tuple(jobs))


# stringly: edge
def parse_run_jobs(payload: str) -> tuple[RunJob, ...]:
    return parse_run_jobs_strict(payload).jobs


# stringly: edge
def parse_check_annotations_strict(
    payload: str, job: RunJob
) -> CheckAnnotationsParseResult:
    if not payload.strip():
        return CheckAnnotationsParseResult(
            status=PayloadParseStatus.MALFORMED,
            error="empty annotations response",
        )
    try:
        parsed: object = json.loads(payload)
    except json.JSONDecodeError as exc:
        return CheckAnnotationsParseResult(
            status=PayloadParseStatus.MALFORMED,
            error=f"malformed annotations JSON ({exc.msg})",
        )
    if not isinstance(parsed, list):
        return CheckAnnotationsParseResult(
            status=PayloadParseStatus.MALFORMED,
            error=f"expected annotations JSON list, got {type(parsed).__name__}",
        )
    cancel_kind = (
        classify_job_cancellation(job)
        if job.conclusion is RunConclusion.CANCELLED
        else None
    )
    annotations: list[CheckAnnotation] = []
    for item in cast(list[object], parsed):
        mapping = _as_json_map(item)
        if mapping is None:
            return CheckAnnotationsParseResult(
                status=PayloadParseStatus.MALFORMED,
                error="annotations JSON contains non-object entry",
            )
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
                cancellation_kind=cancel_kind,
            )
        )
    return CheckAnnotationsParseResult(
        status=PayloadParseStatus.OK, annotations=tuple(annotations)
    )


# stringly: edge
def parse_check_annotations(payload: str, job: RunJob) -> tuple[CheckAnnotation, ...]:
    return parse_check_annotations_strict(payload, job).annotations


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
            return DEGRADED_STREAK.daily
        case Cadence.WEEKLY:
            return DEGRADED_STREAK.weekly


def _classify_completed_run(
    label: str, workflow_file: str, latest: WorkflowRun
) -> WorkflowProbeEvidence:
    if latest.conclusion in ALARM_CONCLUSIONS:
        return WorkflowProbeEvidence(
            label=label,
            workflow_file=workflow_file,
            state=WorkflowProbeState.FAILED,
            run=latest,
            detail=(
                f"run #{latest.run_id} failed ({_conclusion_wire(latest.conclusion)})"
            ),
        )
    if latest.conclusion is RunConclusion.SUCCESS:
        return WorkflowProbeEvidence(
            label=label,
            workflow_file=workflow_file,
            state=WorkflowProbeState.PASSED,
            run=latest,
            detail="passing",
        )
    if latest.conclusion in (RunConclusion.EMPTY, RunConclusion.OTHER):
        err = (
            f"{label}: completed run #{latest.run_id} has unrecognized "
            f"conclusion ({_conclusion_wire(latest.conclusion) or 'empty'})"
        )
        return WorkflowProbeEvidence(
            label=label,
            workflow_file=workflow_file,
            state=WorkflowProbeState.UNAVAILABLE,
            run=latest,
            detail=f"unavailable ({err})",
            error=err,
        )
    return WorkflowProbeEvidence(
        label=label,
        workflow_file=workflow_file,
        state=WorkflowProbeState.NO_APPLICABLE_RUN,
        run=latest,
        detail=(
            f"no passing run (latest completed run #{latest.run_id} "
            f"concluded {_conclusion_wire(latest.conclusion)})"
        ),
    )


def classify_workflow_evidence(
    label: str,
    workflow_file: str,
    runs: Sequence[WorkflowRun],
    *,
    skip_dry_run: bool = False,
    probe_error: str | None = None,
) -> WorkflowProbeEvidence:
    """Classify workflow evidence into passed, failed, pending, no applicable run, or unavailable."""
    if probe_error is not None:
        return WorkflowProbeEvidence(
            label=label,
            workflow_file=workflow_file,
            state=WorkflowProbeState.UNAVAILABLE,
            run=None,
            detail=f"unavailable ({probe_error})",
            error=probe_error,
        )

    eligible = (
        tuple(run for run in runs if not is_dry_run_release(run))
        if skip_dry_run
        else tuple(runs)
    )
    dry_run_count = len(runs) - len(eligible)

    latest = latest_completed(eligible)
    if latest is not None:
        return _classify_completed_run(label, workflow_file, latest)

    active = next(
        (run for run in eligible if run.status in ACTIVE_RUN_STATUSES),
        None,
    )
    if active is not None:
        return WorkflowProbeEvidence(
            label=label,
            workflow_file=workflow_file,
            state=WorkflowProbeState.PENDING,
            run=active,
            detail=(
                f"pending (run #{active.run_id} is {_status_wire(active.status)}; "
                "no completed run yet)"
            ),
        )

    if skip_dry_run and dry_run_count > 0:
        return WorkflowProbeEvidence(
            label=label,
            workflow_file=workflow_file,
            state=WorkflowProbeState.NO_APPLICABLE_RUN,
            run=None,
            detail=(
                f"no applicable non-dry-run release "
                f"({dry_run_count} dry-run release(s) only)"
            ),
        )

    return WorkflowProbeEvidence(
        label=label,
        workflow_file=workflow_file,
        state=WorkflowProbeState.NO_APPLICABLE_RUN,
        run=None,
        detail="no applicable completed runs found",
    )


async def _probe_workflow_evidence(
    gh: AsyncGitHubReadClient,
    *,
    label: str,
    workflow_file: str,
    branch: GitRef | None = None,
    event: WorkflowEventFilter | None = None,
    per_page: int = 10,
    skip_dry_run: bool = False,
) -> WorkflowProbeEvidence:
    """Query workflow runs via typed ``AsyncGitHubReadClient`` into ``WorkflowProbeEvidence``."""
    try:
        raw = await gh.api_list_workflow_runs_text(
            WorkflowFile(workflow_file),
            branch=branch,
            event=event,
            per_page=per_page,
        )
    except AsyncGitHubError as exc:
        return classify_workflow_evidence(
            label,
            workflow_file,
            (),
            skip_dry_run=skip_dry_run,
            probe_error=f"{label}: {exc.detail}",
        )
    parsed = parse_workflow_runs_strict(raw, workflow_file)
    if parsed.status is PayloadParseStatus.MALFORMED:
        err = parsed.error or "malformed workflow runs JSON"
        return classify_workflow_evidence(
            label,
            workflow_file,
            (),
            skip_dry_run=skip_dry_run,
            probe_error=f"{label}: {err}",
        )
    return classify_workflow_evidence(
        label,
        workflow_file,
        parsed.runs,
        skip_dry_run=skip_dry_run,
    )


def evaluate_cb1_main_ci(
    runs: Sequence[WorkflowRun],
    *,
    probe_error: str | None = None,
) -> SignalReport:
    """Evaluate CB-1: latest completed `ci.yml` push on `main`."""
    evidence = classify_workflow_evidence(
        "main CI",
        "ci.yml",
        runs,
        probe_error=probe_error,
    )
    run = evidence.run
    urls = (run.html_url,) if run is not None and run.html_url else ()
    match evidence.state:
        case WorkflowProbeState.PASSED:
            assert run is not None
            return SignalReport(
                code=SignalCode.CB1_MAIN_CI,
                title="main CI",
                level=SignalLevel.OK,
                summary=f"latest main CI run #{run.run_id} passed ({run.head_sha[:12]})",
                urls=urls,
                evidence_state=evidence.state,
            )
        case WorkflowProbeState.FAILED:
            assert run is not None
            return SignalReport(
                code=SignalCode.CB1_MAIN_CI,
                title="main CI",
                level=SignalLevel.RED,
                summary=f"latest main CI run #{run.run_id} failed ({run.head_sha[:12]})",
                urls=urls,
                evidence_state=evidence.state,
            )
        case (
            WorkflowProbeState.PENDING
            | WorkflowProbeState.NO_APPLICABLE_RUN
            | WorkflowProbeState.UNAVAILABLE
        ):
            return SignalReport(
                code=SignalCode.CB1_MAIN_CI,
                title="main CI",
                level=SignalLevel.DEGRADED,
                summary=f"main CI {evidence.detail}",
                urls=urls,
                evidence_state=evidence.state,
            )


def _recent_ejections(
    ejections: Sequence[MergeQueueEjection], now: datetime
) -> tuple[MergeQueueEjection, ...]:
    cutoff = now - timedelta(hours=MERGE_QUEUE_WINDOW_HOURS)
    recent: list[MergeQueueEjection] = []
    for ejection in ejections:
        if (
            parse_merge_queue_removal_reason(ejection.detail)
            is MergeQueueRemovalReason.MERGED
        ):
            continue
        when = parse_timestamp(ejection.created_at)
        if when is not None and when >= cutoff:
            recent.append(ejection)
    return tuple(recent)


@dataclass(frozen=True)
class _PartitionedEjections:
    """24h merge-queue ejections split by whether a newer merge_group run passed."""

    active: tuple[MergeQueueEjection, ...]
    recovered: tuple[MergeQueueEjection, ...]


def _partition_ejections_by_recovery(
    recent: Sequence[MergeQueueEjection],
    latest: WorkflowRun | None,
) -> _PartitionedEjections:
    if latest is None or latest.conclusion is not RunConclusion.SUCCESS:
        return _PartitionedEjections(active=tuple(recent), recovered=())
    latest_ts = parse_timestamp(latest.created_at)
    if latest_ts is None:
        return _PartitionedEjections(active=tuple(recent), recovered=())
    active: list[MergeQueueEjection] = []
    recovered: list[MergeQueueEjection] = []
    for ejection in recent:
        when = parse_timestamp(ejection.created_at)
        if when is not None and when <= latest_ts:
            recovered.append(ejection)
        else:
            active.append(ejection)
    return _PartitionedEjections(active=tuple(active), recovered=tuple(recovered))


def evaluate_cb2_merge_queue(
    runs: Sequence[WorkflowRun],
    ejections: Sequence[MergeQueueEjection],
    now: datetime,
) -> SignalReport:
    """Evaluate CB-2: merge_group CI and 24h merge-queue ejections."""
    recent = _recent_ejections(ejections, now)
    latest = latest_completed(runs)
    urls = (latest.html_url,) if latest is not None and latest.html_url else ()
    partitioned = _partition_ejections_by_recovery(recent, latest)
    active = partitioned.active
    recovered = partitioned.recovered

    if len(active) >= 2:
        prs = ", ".join(f"#{e.pr_number}" for e in active[:5])
        suffix = (
            f"; latest merge_group run #{latest.run_id} failed"
            if latest is not None and latest.conclusion in ALARM_CONCLUSIONS
            else ""
        )
        return SignalReport(
            code=SignalCode.CB2_MERGE_QUEUE,
            title="Merge Queue",
            level=SignalLevel.RED,
            summary=f"{len(active)} merge-queue ejections in 24h ({prs}){suffix}",
            urls=urls,
        )
    if latest is not None and latest.conclusion in ALARM_CONCLUSIONS:
        if len(active) == 1:
            return SignalReport(
                code=SignalCode.CB2_MERGE_QUEUE,
                title="Merge Queue",
                level=SignalLevel.RED,
                summary=(
                    f"latest merge_group run #{latest.run_id} failed with active "
                    f"ejection in 24h (#{active[0].pr_number})"
                ),
                urls=urls,
            )
        return SignalReport(
            code=SignalCode.CB2_MERGE_QUEUE,
            title="Merge Queue",
            level=SignalLevel.DEGRADED,
            summary=(
                f"latest merge_group run #{latest.run_id} failed; "
                f"{len(active)} ejection(s) in 24h"
            ),
            urls=urls,
        )
    if len(active) == 1:
        recovery_note = (
            f" ({len(recovered)} prior recovered by run #{latest.run_id})"
            if recovered and latest is not None
            else ""
        )
        return SignalReport(
            code=SignalCode.CB2_MERGE_QUEUE,
            title="Merge Queue",
            level=SignalLevel.DEGRADED,
            summary=(
                f"1 merge-queue ejection in 24h (#{active[0].pr_number}){recovery_note}"
            ),
            urls=urls,
        )
    if recovered and latest is not None:
        prs = ", ".join(f"#{e.pr_number}" for e in recovered[:5])
        return SignalReport(
            code=SignalCode.CB2_MERGE_QUEUE,
            title="Merge Queue",
            level=SignalLevel.DEGRADED,
            summary=(
                f"recovered: latest merge_group run #{latest.run_id} passed; "
                f"{len(recovered)} prior merge-queue ejection(s) in 24h ({prs})"
            ),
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
    *,
    probe_error: str | None = None,
    issues_probe_error: str | None = None,
) -> SignalReport:
    """Evaluate CB-3: non-dry-run Auto Release runs + open release attempt issues."""
    evidence = classify_workflow_evidence(
        "Auto Release",
        "auto-release.yml",
        runs,
        skip_dry_run=True,
        probe_error=probe_error,
    )
    red_parts: list[str] = []
    urls: list[str] = []
    if evidence.state is WorkflowProbeState.FAILED and evidence.run is not None:
        red_parts.append(f"Auto Release run #{evidence.run.run_id} failed")
        if evidence.run.html_url:
            urls.append(evidence.run.html_url)
    if len(attempt_issues) >= 2:
        nums = ", ".join(f"#{issue.number}" for issue in attempt_issues)
        red_parts.append(
            f"{len(attempt_issues)} duplicate open release attempt issues ({nums})"
        )
        urls.extend(issue.html_url for issue in attempt_issues if issue.html_url)
    if red_parts:
        if probe_error is not None:
            red_parts.append(f"Auto Release probe unavailable ({probe_error})")
        if issues_probe_error is not None:
            red_parts.append(f"issues probe unavailable ({issues_probe_error})")
        return SignalReport(
            code=SignalCode.CB3_AUTO_RELEASE,
            title="Auto Release",
            level=SignalLevel.RED,
            summary="; ".join(red_parts),
            urls=tuple(urls),
            evidence_state=evidence.state,
        )

    issues_note = (
        f"issues unavailable ({issues_probe_error})"
        if issues_probe_error is not None
        else f"{len(attempt_issues)} open release attempt issue(s)"
    )
    run_urls = (
        (evidence.run.html_url,)
        if evidence.run is not None and evidence.run.html_url
        else ()
    )
    if evidence.state is WorkflowProbeState.PASSED and issues_probe_error is None:
        assert evidence.run is not None
        return SignalReport(
            code=SignalCode.CB3_AUTO_RELEASE,
            title="Auto Release",
            level=SignalLevel.OK,
            summary=f"latest Auto Release #{evidence.run.run_id} passed; {issues_note}",
            urls=run_urls,
            evidence_state=evidence.state,
        )

    release_note = (
        f"latest Auto Release #{evidence.run.run_id} passed"
        if evidence.state is WorkflowProbeState.PASSED and evidence.run is not None
        else f"Auto Release {evidence.detail}"
    )
    return SignalReport(
        code=SignalCode.CB3_AUTO_RELEASE,
        title="Auto Release",
        level=SignalLevel.DEGRADED,
        summary=f"{release_note}; {issues_note}",
        urls=run_urls,
        evidence_state=evidence.state,
    )


def _aggregate_cancellation_kind(
    kinds: Sequence[CancellationKind],
) -> CancellationKind | None:
    if not kinds:
        return None
    if CancellationKind.RUNNER_CAPACITY_STARVED in kinds:
        return CancellationKind.RUNNER_CAPACITY_STARVED
    if all(kind is CancellationKind.SUPERSEDED_OR_SENTINEL for kind in kinds):
        return CancellationKind.SUPERSEDED_OR_SENTINEL
    return CancellationKind.UNKNOWN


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
    signal_kind = _aggregate_cancellation_kind(
        tuple(item.cancellation_kind for item in cancelled)
    )
    sample = ", ".join(
        f"PR #{item.pr_number} ({item.check_name} "
        f"[{_cancellation_kind_wire(item.cancellation_kind)}])"
        for item in cancelled[:4]
    )
    urls = tuple(item.html_url for item in cancelled[:4] if item.html_url)
    if signal_kind is CancellationKind.RUNNER_CAPACITY_STARVED:
        note = (
            "(hosted runner capacity starvation: unproven, not a main code "
            "regression; inspect with --annotations <run-id>)"
        )
    elif signal_kind is CancellationKind.SUPERSEDED_OR_SENTINEL:
        note = (
            "(superseded/sentinel cancellation; inspect with "
            "--annotations <run-id> before calling a flake)"
        )
    else:
        note = "(inspect with --annotations <run-id> before calling a flake)"
    return SignalReport(
        code=SignalCode.CB4_CANCELLED_CHECKS,
        title="Cancelled PR Checks",
        level=SignalLevel.DEGRADED,
        summary=f"{len(cancelled)} CANCELLED check run(s) on open PRs: {sample} {note}",
        urls=urls,
        cancellation_kind=signal_kind,
    )


@dataclass(frozen=True, order=True)
class _RunSortKey:
    """Ordered sort key for merging workflow runs newest-first."""

    timestamp: float
    run_id: int


def merge_scheduled_and_dispatch_runs(
    scheduled_runs: Sequence[WorkflowRun],
    dispatch_runs: Sequence[WorkflowRun],
) -> tuple[WorkflowRun, ...]:
    """Merge scheduled and main-branch workflow_dispatch runs newest-first.

    Only completed ``workflow_dispatch`` runs with a decisive conclusion
    (``SUCCESS`` or an alarm conclusion) participate so a ``skipped`` or
    in-progress manual dispatch can never falsely clear a scheduled streak.
    """
    eligible_dispatches = (
        run
        for run in dispatch_runs
        if run.status is RunStatus.COMPLETED
        and (
            run.conclusion is RunConclusion.SUCCESS
            or run.conclusion in ALARM_CONCLUSIONS
        )
    )
    by_id: dict[int, WorkflowRun] = {}
    for run in (*scheduled_runs, *eligible_dispatches):
        by_id[run.run_id] = run

    def _sort_key(run: WorkflowRun) -> _RunSortKey:
        ts = parse_timestamp(run.created_at)
        return _RunSortKey(
            timestamp=ts.timestamp() if ts is not None else float("-inf"),
            run_id=run.run_id,
        )

    return tuple(sorted(by_id.values(), key=_sort_key, reverse=True))


def evaluate_scheduled_suites(
    histories: Sequence[ScheduledSuiteHistory],
) -> tuple[ScheduledSuiteReport, ...]:
    """Evaluate streak degradation for every scheduled workflow."""
    reports: list[ScheduledSuiteReport] = []
    for history in histories:
        latest = latest_completed(history.runs)
        streak = consecutive_failure_streak(history.runs)
        threshold = _cadence_threshold(history.spec.cadence)
        cancel_kind: CancellationKind | None
        if history.cancellation_kind is not None:
            cancel_kind = history.cancellation_kind
        elif latest is not None and latest.conclusion is RunConclusion.CANCELLED:
            cancel_kind = (
                classify_run_cancellations(history.latest_run_jobs)
                if history.latest_run_jobs
                else CancellationKind.UNKNOWN
            )
        else:
            cancel_kind = None
        reports.append(
            ScheduledSuiteReport(
                spec=history.spec,
                latest_conclusion=(
                    latest.conclusion if latest is not None else RunConclusion.EMPTY
                ),
                failure_streak=streak,
                latest_url=latest.html_url if latest is not None else "",
                degraded=streak >= threshold,
                cancellation_kind=cancel_kind,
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
    signal_kind = _aggregate_cancellation_kind(
        tuple(
            item.cancellation_kind
            for item in degraded
            if item.cancellation_kind is not None
        )
    )
    names = ", ".join(
        (
            f"{item.spec.display_name} ({item.failure_streak}x, "
            f"{_cancellation_kind_wire(item.cancellation_kind)})"
            if item.cancellation_kind is not None
            else f"{item.spec.display_name} ({item.failure_streak}x)"
        )
        for item in degraded
    )
    urls = tuple(item.latest_url for item in degraded if item.latest_url)
    suffix = ""
    if signal_kind is CancellationKind.RUNNER_CAPACITY_STARVED:
        suffix = (
            "; hosted runner capacity starvation detected "
            "(unproven, not a main code regression)"
        )
    elif signal_kind is CancellationKind.SUPERSEDED_OR_SENTINEL:
        suffix = "; superseded/sentinel cancellation detected"
    return SignalReport(
        code=SignalCode.CB5_SCHEDULED_SUITES,
        title="Scheduled Suites",
        level=SignalLevel.DEGRADED,
        summary=f"{len(degraded)} degraded scheduled suite(s): {names}{suffix}",
        urls=urls,
        cancellation_kind=signal_kind,
    )


def compute_verdict(
    signals: Sequence[SignalReport],
    *,
    probe_errors: Sequence[str] = (),
) -> PipelineVerdict:
    """Combine per-signal levels and probe errors into a single PipelineVerdict."""
    if any(signal.level is SignalLevel.RED for signal in signals):
        return PipelineVerdict.RED_STOP_THE_LINE
    if probe_errors or any(signal.level is SignalLevel.DEGRADED for signal in signals):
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
    elif streak.hours >= RELEASE_ALARMS.blackout_red_hours:
        red_reasons.append(
            f"Auto Release continuously red for {streak.hours:.1f}h "
            f"(>= {RELEASE_ALARMS.blackout_red_hours}h threshold; since run #{streak.first_red_run_id})"
        )
        if streak.latest_url:
            urls.append(streak.latest_url)
    else:
        ok_notes.append(
            f"Auto Release red {streak.hours:.1f}h (< {RELEASE_ALARMS.blackout_red_hours}h blackout alarm)"
        )

    if inp.cargo_version_unpublished_since is not None:
        unpublished_hours = max(
            0.0,
            (inp.now - inp.cargo_version_unpublished_since).total_seconds() / 3600.0,
        )
        if unpublished_hours >= RELEASE_ALARMS.unpublished_version_hours:
            red_reasons.append(
                f"Cargo.toml version unpublished for {unpublished_hours:.1f}h "
                f"(>= {RELEASE_ALARMS.unpublished_version_hours}h threshold)"
            )
        else:
            ok_notes.append(
                f"unpublished Cargo.toml age {unpublished_hours:.1f}h "
                f"(< {RELEASE_ALARMS.unpublished_version_hours}h)"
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


@dataclass(frozen=True)
class _Guidance:
    """Paired typed next-action enum and concrete human remediation text."""

    action: NextAction
    remediation: str


def _build_health_guidance(
    verdict: PipelineVerdict,
    signals: Sequence[SignalReport],
    probe_errors: Sequence[str],
) -> _Guidance:
    match verdict:
        case PipelineVerdict.GREEN:
            return _Guidance(action=NextAction.NONE, remediation="")
        case PipelineVerdict.RED_STOP_THE_LINE:
            first_url = next(
                (
                    url
                    for signal in signals
                    if signal.level is SignalLevel.RED
                    for url in signal.urls
                ),
                "",
            )
            if first_url:
                return _Guidance(
                    action=NextAction.TRIAGE_RED_PIPELINE,
                    remediation=(
                        f"Stop the line: inspect {first_url} (use `uv run --no-project "
                        "python ci/pipeline_health.py --annotations <run-id>` for "
                        "0-line/cancelled failures) and fix the red pipeline before "
                        "feature PRs."
                    ),
                )
            return _Guidance(
                action=NextAction.TRIAGE_RED_PIPELINE,
                remediation=(
                    "Stop the line: fix the red circuit-breaker signal(s) above "
                    "before opening or enqueuing feature PRs."
                ),
            )
        case PipelineVerdict.DEGRADED:
            if probe_errors:
                return _Guidance(
                    action=NextAction.VERIFY_UNAVAILABLE_EVIDENCE,
                    remediation=(
                        "Pipeline evidence is incomplete (DEGRADED, not green): "
                        "check gh auth/network and re-run "
                        "`uv run --no-project python ci/pipeline_health.py`."
                    ),
                )
            states = tuple(
                signal.evidence_state
                for signal in signals
                if signal.evidence_state is not None
            )
            if WorkflowProbeState.PENDING in states:
                return _Guidance(
                    action=NextAction.WAIT_OR_VERIFY_PENDING,
                    remediation=(
                        "Wait for active workflow runs to finish or run "
                        "`uv run --no-project python ci/pipeline_health.py` to "
                        "verify completed status."
                    ),
                )
            if WorkflowProbeState.NO_APPLICABLE_RUN in states:
                return _Guidance(
                    action=NextAction.VERIFY_MISSING_APPLICABLE_RUN,
                    remediation=(
                        "Run `uv run --no-project python ci/pipeline_health.py` "
                        "to inspect workflow history and verify completed runs."
                    ),
                )
            return _Guidance(
                action=NextAction.INSPECT_DEGRADED_SIGNAL,
                remediation=(
                    "Inspect the degraded signal(s) above (and run "
                    "`--annotations <run-id>` on cancelled checks) before adding "
                    "merge-queue risk."
                ),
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
        evaluate_cb1_main_ci(snapshot.main_ci_runs, probe_error=snapshot.main_ci_error),
        evaluate_cb2_merge_queue(
            snapshot.merge_group_runs, snapshot.merge_queue_ejections, current
        ),
        evaluate_cb3_auto_release(
            snapshot.auto_release_runs,
            snapshot.release_attempt_issues,
            probe_error=snapshot.auto_release_error,
            issues_probe_error=snapshot.release_issues_error,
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
    verdict = compute_verdict(signals, probe_errors=snapshot.probe_errors)
    guidance = _build_health_guidance(verdict, signals, snapshot.probe_errors)
    return PipelineHealthReport(
        repo=snapshot.repo,
        verdict=verdict,
        signals=signals,
        scheduled=scheduled_reports,
        checked_at=current.strftime("%Y-%m-%dT%H:%M:%SZ"),
        probe_errors=snapshot.probe_errors,
        next_action=guidance.action,
        remediation=guidance.remediation,
    )


def _make_gh_client(
    repo: str,
    runner: CommandRunner,
    timeout: float,
) -> AsyncGitHubReadClient:
    transport = (
        default_async_transport
        if runner is default_runner
        else async_transport_from_timed_runner(runner, default_timeout=timeout)
    )
    return AsyncGitHubReadClient(
        AsyncGhOptions(repo=RepoSlug.parse(repo), deadline_secs=timeout),
        transport=transport,
    )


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


@dataclass(frozen=True)
class _WorkflowFetchResult:
    """Typed outcome of fetching and strictly parsing workflow runs."""

    runs: tuple[WorkflowRun, ...] = ()
    error: str | None = None


async def _fetch_workflow_runs(
    gh: AsyncGitHubReadClient,
    workflow_file: str,
    query_label: str,
    errors: list[str],
    *,
    branch: GitRef | None = None,
    event: WorkflowEventFilter | None = None,
    per_page: int = 10,
) -> _WorkflowFetchResult:
    try:
        raw = await gh.api_list_workflow_runs_text(
            WorkflowFile(workflow_file),
            branch=branch,
            event=event,
            per_page=per_page,
        )
    except AsyncGitHubError as exc:
        err = f"{workflow_file} ({query_label}): {exc.detail or 'gh api error'}"
        errors.append(err)
        return _WorkflowFetchResult(error=err)
    parsed = parse_workflow_runs_strict(raw, workflow_file)
    if parsed.status is PayloadParseStatus.MALFORMED:
        err = f"{workflow_file} ({query_label}): {parsed.error or 'malformed JSON'}"
        errors.append(err)
        return _WorkflowFetchResult(error=err)
    return _WorkflowFetchResult(runs=parsed.runs)


async def _fetch_graphql(
    gh: AsyncGitHubReadClient,
    query: str,
    label: str,
    errors: list[str],
) -> str | None:
    try:
        return await gh.api_graphql_repo_query_text(query)
    except AsyncGitHubError as exc:
        errors.append(f"{label}: {exc.detail or 'graphql error'}")
        return None


async def _fetch_release_issues(
    gh: AsyncGitHubReadClient,
    errors: list[str],
) -> ReleaseIssuesParseResult:
    try:
        raw = await gh.api_list_issues_text(state=IssueStateFilter.OPEN, per_page=100)
    except AsyncGitHubError as exc:
        err = f"issues: {exc.detail or 'gh api error'}"
        errors.append(err)
        return ReleaseIssuesParseResult(
            status=PayloadParseStatus.MALFORMED,
            error=err,
        )
    parsed = parse_release_attempt_issues_strict(raw)
    if parsed.status is PayloadParseStatus.MALFORMED:
        err = f"issues: {parsed.error or 'malformed JSON'}"
        errors.append(err)
        return ReleaseIssuesParseResult(
            status=PayloadParseStatus.MALFORMED,
            error=err,
        )
    return parsed


def _parse_graphql_with_errors(
    raw: str | None,
    label: str,
    errors: list[str],
) -> tuple[object, ...]:
    if raw is None:
        return ()
    parsed = _parse_graphql_pr_nodes(raw, label)
    if parsed.status is PayloadParseStatus.MALFORMED:
        errors.append(parsed.error or f"{label}: malformed GraphQL JSON")
        return ()
    return parsed.nodes


async def _fetch_run_jobs_best_effort(
    gh: AsyncGitHubReadClient, run_id: int
) -> tuple[RunJob, ...]:
    """Fetch and parse jobs for a cancelled run without failing the parent probe."""
    try:
        raw = await gh.api_list_run_jobs_text(RunId(run_id), per_page=100)
    except AsyncGitHubError:
        return ()
    parsed = parse_run_jobs_strict(raw)
    if parsed.status is PayloadParseStatus.MALFORMED:
        return ()
    return parsed.jobs


async def _enrich_cancelled_pr_checks(
    gh: AsyncGitHubReadClient,
    cancelled: Sequence[CancelledPrCheck],
) -> tuple[CancelledPrCheck, ...]:
    """Classify cancelled PR check runs using Actions job metadata when available."""
    jobs_by_run: dict[int, tuple[RunJob, ...]] = {}
    enriched: list[CancelledPrCheck] = []
    for item in cancelled:
        if item.cancellation_kind is not CancellationKind.UNKNOWN:
            enriched.append(item)
            continue
        run_and_job = _extract_run_and_job_id(item.html_url)
        if run_and_job is None:
            enriched.append(item)
            continue
        run_id = run_and_job.run_id
        url_job_id = run_and_job.job_id
        if run_id not in jobs_by_run:
            jobs_by_run[run_id] = await _fetch_run_jobs_best_effort(gh, run_id)
        matched = next(
            (
                job
                for job in jobs_by_run[run_id]
                if job.job_id in (url_job_id, item.check_run_id)
            ),
            None,
        )
        if matched is None:
            enriched.append(item)
            continue
        enriched.append(
            CancelledPrCheck(
                pr_number=item.pr_number,
                pr_title=item.pr_title,
                check_name=item.check_name,
                check_run_id=item.check_run_id,
                html_url=item.html_url,
                cancellation_kind=classify_job_cancellation(matched),
            )
        )
    return tuple(enriched)


async def collect_snapshot_async(
    *,
    repo: str = DEFAULT_REPO,
    runner: CommandRunner = default_runner,
    timeout: float = DEFAULT_TIMEOUT_SECS,
    scheduled_workflows: Sequence[ScheduledWorkflowSpec] = SCHEDULED_WORKFLOWS,
    lease_path: Path = _lease.DEFAULT_LEASE_PATH,
    now: datetime | None = None,
) -> PipelineSnapshot:
    """Query GitHub APIs via typed ``AsyncGitHubReadClient`` and return a ``PipelineSnapshot``."""
    gh = _make_gh_client(repo, runner, timeout)
    errors: list[str] = []
    main_fetch = await _fetch_workflow_runs(
        gh,
        "ci.yml",
        "branch=main&event=push&per_page=10",
        errors,
        branch=GitRef("main"),
        event=WorkflowEventFilter.PUSH,
        per_page=10,
    )
    merge_group_fetch = await _fetch_workflow_runs(
        gh,
        "ci.yml",
        "event=merge_group&per_page=10",
        errors,
        event=WorkflowEventFilter.MERGE_GROUP,
        per_page=10,
    )
    auto_release_fetch = await _fetch_workflow_runs(
        gh,
        "auto-release.yml",
        "per_page=10",
        errors,
        per_page=10,
    )
    issues_fetch = await _fetch_release_issues(gh, errors)

    mq_raw = await _fetch_graphql(
        gh,
        _MERGE_QUEUE_GRAPHQL,
        "merge-queue-events",
        errors,
    )
    mq_nodes = _parse_graphql_with_errors(mq_raw, "merge-queue-events", errors)
    ejections = _ejections_from_pr_nodes(mq_nodes) if mq_nodes else ()

    cancelled_raw = await _fetch_graphql(
        gh,
        _CANCELLED_CHECKS_GRAPHQL,
        "open-pr-cancelled-checks",
        errors,
    )
    cancelled_nodes = _parse_graphql_with_errors(
        cancelled_raw, "open-pr-cancelled-checks", errors
    )
    raw_cancelled = _cancelled_from_pr_nodes(cancelled_nodes) if cancelled_nodes else ()
    cancelled = (
        await _enrich_cancelled_pr_checks(gh, raw_cancelled) if raw_cancelled else ()
    )

    scheduled_histories: list[ScheduledSuiteHistory] = []
    for spec in scheduled_workflows:
        sched_fetch = await _fetch_workflow_runs(
            gh,
            spec.workflow_file,
            "event=schedule&per_page=10",
            errors,
            event=WorkflowEventFilter.SCHEDULE,
            per_page=10,
        )
        runs = sched_fetch.runs
        if consecutive_failure_streak(runs) >= _cadence_threshold(spec.cadence):
            dispatch_fetch = await _fetch_workflow_runs(
                gh,
                spec.workflow_file,
                "branch=main&event=workflow_dispatch&per_page=5",
                errors,
                branch=GitRef("main"),
                event=WorkflowEventFilter.WORKFLOW_DISPATCH,
                per_page=5,
            )
            if dispatch_fetch.runs:
                runs = merge_scheduled_and_dispatch_runs(runs, dispatch_fetch.runs)
        latest_sched = latest_completed(runs)
        latest_jobs: tuple[RunJob, ...] = ()
        if (
            latest_sched is not None
            and latest_sched.conclusion is RunConclusion.CANCELLED
        ):
            latest_jobs = await _fetch_run_jobs_best_effort(gh, latest_sched.run_id)
        scheduled_histories.append(
            ScheduledSuiteHistory(
                spec=spec,
                runs=runs,
                latest_run_jobs=latest_jobs,
            )
        )

    return PipelineSnapshot(
        repo=repo,
        main_ci_runs=main_fetch.runs,
        merge_group_runs=merge_group_fetch.runs,
        merge_queue_ejections=ejections,
        auto_release_runs=auto_release_fetch.runs,
        release_attempt_issues=issues_fetch.issues,
        cancelled_pr_checks=cancelled,
        scheduled_runs=tuple(scheduled_histories),
        probe_errors=tuple(errors),
        fleet_patch_lease=_lease.load_lease_input(lease_path, now=now),
        main_ci_error=main_fetch.error,
        auto_release_error=auto_release_fetch.error,
        release_issues_error=issues_fetch.error,
    )


def collect_snapshot(
    *,
    repo: str = DEFAULT_REPO,
    runner: CommandRunner = default_runner,
    timeout: float = DEFAULT_TIMEOUT_SECS,
    scheduled_workflows: Sequence[ScheduledWorkflowSpec] = SCHEDULED_WORKFLOWS,
    lease_path: Path = _lease.DEFAULT_LEASE_PATH,
    now: datetime | None = None,
) -> PipelineSnapshot:
    return asyncio.run(
        collect_snapshot_async(
            repo=repo,
            runner=runner,
            timeout=timeout,
            scheduled_workflows=scheduled_workflows,
            lease_path=lease_path,
            now=now,
        )
    )


async def probe_pipeline_health_async(
    *,
    repo: str = DEFAULT_REPO,
    runner: CommandRunner = default_runner,
    clock: Clock = default_clock,
    timeout: float = DEFAULT_TIMEOUT_SECS,
    scheduled_workflows: Sequence[ScheduledWorkflowSpec] = SCHEDULED_WORKFLOWS,
    lease_path: Path = _lease.DEFAULT_LEASE_PATH,
) -> PipelineHealthReport:
    """Collect live GitHub pipeline state and evaluate CB-1..CB-6."""
    current = clock()
    snapshot = await collect_snapshot_async(
        repo=repo,
        runner=runner,
        timeout=timeout,
        scheduled_workflows=scheduled_workflows,
        lease_path=lease_path,
        now=current,
    )
    return evaluate_snapshot(snapshot, now=current)


def probe_pipeline_health(
    *,
    repo: str = DEFAULT_REPO,
    runner: CommandRunner = default_runner,
    clock: Clock = default_clock,
    timeout: float = DEFAULT_TIMEOUT_SECS,
    scheduled_workflows: Sequence[ScheduledWorkflowSpec] = SCHEDULED_WORKFLOWS,
    lease_path: Path = _lease.DEFAULT_LEASE_PATH,
) -> PipelineHealthReport:
    return asyncio.run(
        probe_pipeline_health_async(
            repo=repo,
            runner=runner,
            clock=clock,
            timeout=timeout,
            scheduled_workflows=scheduled_workflows,
            lease_path=lease_path,
        )
    )


def _degraded_guidance(
    main_evidence: WorkflowProbeEvidence,
    auto_release_evidence: WorkflowProbeEvidence,
) -> _Guidance:
    states = (main_evidence.state, auto_release_evidence.state)
    if WorkflowProbeState.UNAVAILABLE in states:
        return _Guidance(
            action=NextAction.VERIFY_UNAVAILABLE_EVIDENCE,
            remediation=(
                "Verify gh auth/network and run `uv run --no-project python "
                "ci/pipeline_health.py` to confirm main CI and Auto Release health."
            ),
        )
    if WorkflowProbeState.PENDING in states:
        return _Guidance(
            action=NextAction.WAIT_OR_VERIFY_PENDING,
            remediation=(
                "Wait for active workflow runs to finish or run `uv run --no-project "
                "python ci/pipeline_health.py` to verify completed status."
            ),
        )
    return _Guidance(
        action=NextAction.VERIFY_MISSING_APPLICABLE_RUN,
        remediation=(
            "Run `uv run --no-project python ci/pipeline_health.py` to inspect "
            "workflow history and verify completed main CI and non-dry-run Auto Release runs."
        ),
    )


def _completed_run_or_none(evidence: WorkflowProbeEvidence) -> WorkflowRun | None:
    if evidence.state in (WorkflowProbeState.PASSED, WorkflowProbeState.FAILED):
        return evidence.run
    return None


def _red_guidance(failing_urls: Sequence[str]) -> _Guidance:
    if failing_urls:
        return _Guidance(
            action=NextAction.TRIAGE_RED_PIPELINE,
            remediation=(
                f"Stop the line: inspect {failing_urls[0]} and run `uv run --no-project "
                "python ci/pipeline_health.py` before pushing feature work."
            ),
        )
    return _Guidance(
        action=NextAction.TRIAGE_RED_PIPELINE,
        remediation=(
            "Stop the line: run `uv run --no-project python ci/pipeline_health.py` "
            "to triage the red pipeline before pushing feature work."
        ),
    )


def evaluate_fast_health(
    *,
    repo: str,
    main_evidence: WorkflowProbeEvidence,
    auto_release_evidence: WorkflowProbeEvidence,
    lease_eval: _lease.LeaseEvaluation | None = None,
) -> FastHealthReport:
    """Pure evaluation combining main CI, Auto Release, and CB-6 lease evidence."""
    completed_main = _completed_run_or_none(main_evidence)
    completed_release = _completed_run_or_none(auto_release_evidence)
    probe_errors = tuple(
        ev.error
        for ev in (main_evidence, auto_release_evidence)
        if ev.error is not None
    )
    probe_error = "; ".join(probe_errors) if probe_errors else None

    red_reasons: list[str] = []
    failing_urls: list[str] = []
    if lease_eval is not None and lease_eval.is_violation:
        red_reasons.append(f"CB-6: {lease_eval.summary}")
    for ev in (main_evidence, auto_release_evidence):
        if ev.state is WorkflowProbeState.FAILED:
            if ev.run is not None:
                red_reasons.append(f"{ev.label} run #{ev.run.run_id} is red")
                if ev.run.html_url:
                    failing_urls.append(ev.run.html_url)
            else:
                red_reasons.append(f"{ev.label} is red ({ev.detail})")

    if red_reasons:
        incomplete_notes = [
            f"{ev.label}: {ev.detail}"
            for ev in (main_evidence, auto_release_evidence)
            if ev.state
            in (
                WorkflowProbeState.UNAVAILABLE,
                WorkflowProbeState.PENDING,
                WorkflowProbeState.NO_APPLICABLE_RUN,
            )
        ]
        guidance = _red_guidance(failing_urls)
        return FastHealthReport(
            repo=repo,
            verdict=PipelineVerdict.RED_STOP_THE_LINE,
            main_ci=completed_main,
            auto_release=completed_release,
            failing_urls=tuple(failing_urls),
            summary="; ".join([*red_reasons, *incomplete_notes]),
            probe_error=probe_error,
            main_evidence=main_evidence,
            auto_release_evidence=auto_release_evidence,
            probe_errors=probe_errors,
            next_action=guidance.action,
            remediation=guidance.remediation,
        )

    if (
        main_evidence.state is WorkflowProbeState.PASSED
        and auto_release_evidence.state is WorkflowProbeState.PASSED
    ):
        return FastHealthReport(
            repo=repo,
            verdict=PipelineVerdict.GREEN,
            main_ci=completed_main,
            auto_release=completed_release,
            failing_urls=(),
            summary="main CI: passing | Auto Release: passing",
            probe_error=None,
            main_evidence=main_evidence,
            auto_release_evidence=auto_release_evidence,
            probe_errors=(),
            next_action=NextAction.NONE,
            remediation="",
        )

    guidance = _degraded_guidance(main_evidence, auto_release_evidence)
    return FastHealthReport(
        repo=repo,
        verdict=PipelineVerdict.DEGRADED,
        main_ci=completed_main,
        auto_release=completed_release,
        failing_urls=(),
        summary=(
            f"main CI: {main_evidence.detail} | "
            f"Auto Release: {auto_release_evidence.detail}"
        ),
        probe_error=probe_error,
        main_evidence=main_evidence,
        auto_release_evidence=auto_release_evidence,
        probe_errors=probe_errors,
        next_action=guidance.action,
        remediation=guidance.remediation,
    )


async def probe_stop_the_line_fast_async(
    *,
    repo: str = DEFAULT_REPO,
    runner: CommandRunner = default_runner,
    timeout: float = FAST_TIMEOUT_SECS,
    lease_path: Path = _lease.DEFAULT_LEASE_PATH,
    clock: Clock = default_clock,
) -> FastHealthReport:
    """Fast 2-call Stop-the-Line check (main CI + Auto Release + 48h patch lease)."""
    lease_eval = _lease.evaluate_fleet_patch_lease(
        _lease.load_lease_input(lease_path, now=clock())
    )
    if lease_eval.is_violation:
        guidance = _red_guidance(())
        return FastHealthReport(
            repo=repo,
            verdict=PipelineVerdict.RED_STOP_THE_LINE,
            main_ci=None,
            auto_release=None,
            failing_urls=(),
            summary=f"CB-6: {lease_eval.summary}",
            next_action=guidance.action,
            remediation=guidance.remediation,
        )

    gh = _make_gh_client(repo, runner, timeout)
    main_evidence = await _probe_workflow_evidence(
        gh,
        label="main CI",
        workflow_file="ci.yml",
        branch=GitRef("main"),
        event=WorkflowEventFilter.PUSH,
        per_page=5,
        skip_dry_run=False,
    )
    auto_release_evidence = await _probe_workflow_evidence(
        gh,
        label="Auto Release",
        workflow_file="auto-release.yml",
        per_page=10,
        skip_dry_run=True,
    )
    return evaluate_fast_health(
        repo=repo,
        main_evidence=main_evidence,
        auto_release_evidence=auto_release_evidence,
        lease_eval=lease_eval,
    )


def probe_stop_the_line_fast(
    *,
    repo: str = DEFAULT_REPO,
    runner: CommandRunner = default_runner,
    timeout: float = FAST_TIMEOUT_SECS,
    lease_path: Path = _lease.DEFAULT_LEASE_PATH,
    clock: Clock = default_clock,
) -> FastHealthReport:
    return asyncio.run(
        probe_stop_the_line_fast_async(
            repo=repo,
            runner=runner,
            timeout=timeout,
            lease_path=lease_path,
            clock=clock,
        )
    )


async def fetch_run_annotations_async(
    run_id: int,
    *,
    repo: str = DEFAULT_REPO,
    runner: CommandRunner = default_runner,
    timeout: float = DEFAULT_TIMEOUT_SECS,
) -> tuple[CheckAnnotation, ...]:
    """Fetch check-run annotations for every failed or cancelled job in a run."""
    gh = _make_gh_client(repo, runner, timeout)
    try:
        jobs_raw = await gh.api_list_run_jobs_text(RunId(run_id), per_page=100)
    except AsyncGitHubError as exc:
        raise RuntimeError(
            f"failed to fetch jobs for run {run_id}: {exc.detail}"
        ) from exc
    jobs_parsed = parse_run_jobs_strict(jobs_raw)
    if jobs_parsed.status is PayloadParseStatus.MALFORMED:
        raise RuntimeError(
            f"failed to parse jobs for run {run_id}: "
            f"{jobs_parsed.error or 'malformed JSON'}"
        )
    results: list[CheckAnnotation] = []
    for job in jobs_parsed.jobs:
        if job.conclusion not in ALARM_CONCLUSIONS:
            continue
        cancel_kind = (
            classify_job_cancellation(job)
            if job.conclusion is RunConclusion.CANCELLED
            else None
        )
        try:
            ann_raw = await gh.api_list_check_run_annotations_text(
                CheckRunId(job.job_id)
            )
        except AsyncGitHubError as exc:
            results.append(
                CheckAnnotation(
                    job_id=job.job_id,
                    job_name=job.name,
                    job_conclusion=job.conclusion,
                    level=AnnotationLevel.WARNING,
                    title="annotations-fetch-failed",
                    message=exc.detail,
                    path="",
                    start_line=0,
                    cancellation_kind=cancel_kind,
                )
            )
            continue
        parsed = parse_check_annotations_strict(ann_raw, job)
        if parsed.status is PayloadParseStatus.MALFORMED:
            results.append(
                CheckAnnotation(
                    job_id=job.job_id,
                    job_name=job.name,
                    job_conclusion=job.conclusion,
                    level=AnnotationLevel.WARNING,
                    title="annotations-parse-failed",
                    message=parsed.error or "malformed annotations JSON",
                    path="",
                    start_line=0,
                    cancellation_kind=cancel_kind,
                )
            )
        elif parsed.annotations:
            results.extend(parsed.annotations)
        else:
            no_ann_msg = (
                "job had no check-run annotations (runner_capacity_starved: "
                "zero-step unassigned cancellation, not a main code regression)"
                if cancel_kind is CancellationKind.RUNNER_CAPACITY_STARVED
                else "job had no check-run annotations"
            )
            results.append(
                CheckAnnotation(
                    job_id=job.job_id,
                    job_name=job.name,
                    job_conclusion=job.conclusion,
                    level=AnnotationLevel.NOTICE,
                    title="no-annotations",
                    message=no_ann_msg,
                    path="",
                    start_line=0,
                    cancellation_kind=cancel_kind,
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
            cancel_note = (
                f" cancellation_kind={suite.cancellation_kind.value}"
                if suite.cancellation_kind is not None
                else ""
            )
            lines.append(
                f"  - {suite.spec.display_name} ({suite.spec.cadence.value}): "
                f"streak={suite.failure_streak} latest={suite.latest_conclusion.value}"
                f"{cancel_note} {suite.latest_url}".rstrip()
            )
    if report.probe_errors:
        lines.append("")
        lines.append("Probe warnings:")
        for err in report.probe_errors:
            lines.append(f"  - {err}")
    if report.remediation:
        lines.append("")
        lines.append(f"Next action: {report.remediation}")
    return "\n".join(lines)


class _SignalJsonEntry(TypedDict):
    code: SignalCode
    title: str
    level: SignalLevel
    summary: str
    urls: list[str]
    evidence_state: WorkflowProbeState | None
    cancellation_kind: CancellationKind | None


class _ScheduledJsonEntry(TypedDict):
    workflow_file: str
    display_name: str
    cadence: Cadence
    latest_conclusion: RunConclusion
    failure_streak: int
    latest_url: str
    degraded: bool
    cancellation_kind: CancellationKind | None


class _HealthJsonPayload(TypedDict):
    repo: str
    verdict: PipelineVerdict
    exit_code: int
    checked_at: str
    signals: list[_SignalJsonEntry]
    scheduled: list[_ScheduledJsonEntry]
    probe_errors: list[str]
    next_action: NextAction
    remediation: str


class _AnnotationJsonEntry(TypedDict):
    job_id: int
    job_name: str
    job_conclusion: RunConclusion
    level: AnnotationLevel
    title: str
    message: str
    path: str
    start_line: int
    cancellation_kind: CancellationKind | None


class _AnnotationsJsonPayload(TypedDict):
    run_id: int
    annotations: list[_AnnotationJsonEntry]


# stringly: edge
def _json_enum_default(obj: object) -> str:
    if isinstance(obj, Enum):
        return str(obj.value)
    raise TypeError(f"object of type {type(obj).__name__} is not JSON serializable")


# stringly: edge
def format_health_json(report: PipelineHealthReport) -> str:
    payload: _HealthJsonPayload = {
        "repo": report.repo,
        "verdict": report.verdict,
        "exit_code": verdict_exit_code(report.verdict),
        "checked_at": report.checked_at,
        "signals": [
            {
                "code": signal.code,
                "title": signal.title,
                "level": signal.level,
                "summary": signal.summary,
                "urls": list(signal.urls),
                "evidence_state": signal.evidence_state,
                "cancellation_kind": signal.cancellation_kind,
            }
            for signal in report.signals
        ],
        "scheduled": [
            {
                "workflow_file": suite.spec.workflow_file,
                "display_name": suite.spec.display_name,
                "cadence": suite.spec.cadence,
                "latest_conclusion": suite.latest_conclusion,
                "failure_streak": suite.failure_streak,
                "latest_url": suite.latest_url,
                "degraded": suite.degraded,
                "cancellation_kind": suite.cancellation_kind,
            }
            for suite in report.scheduled
        ],
        "probe_errors": list(report.probe_errors),
        "next_action": report.next_action,
        "remediation": report.remediation,
    }
    return json.dumps(payload, default=_json_enum_default, indent=2)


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
        cancel = (
            f"[{ann.cancellation_kind.value}] "
            if ann.cancellation_kind is not None
            else ""
        )
        title = f"[{ann.title}] " if ann.title else ""
        lines.append(
            f"{ann.job_id:<11}  {ann.job_conclusion.value:<10}  "
            f"{ann.level.value:<7}  {ann.job_name}{loc}: {cancel}{title}{ann.message}"
        )
    return "\n".join(lines)


# stringly: edge
def format_annotations_json(run_id: int, annotations: Sequence[CheckAnnotation]) -> str:
    payload: _AnnotationsJsonPayload = {
        "run_id": run_id,
        "annotations": [
            {
                "job_id": ann.job_id,
                "job_name": ann.job_name,
                "job_conclusion": ann.job_conclusion,
                "level": ann.level,
                "title": ann.title,
                "message": ann.message,
                "path": ann.path,
                "start_line": ann.start_line,
                "cancellation_kind": ann.cancellation_kind,
            }
            for ann in annotations
        ],
    }
    return json.dumps(payload, default=_json_enum_default, indent=2)


class _CliArgs(NamedTuple):
    repo: str
    timeout: float
    annotations: int | None
    emit_json: bool


def _parse_cli_args(
    parser: argparse.ArgumentParser, argv: list[str] | None
) -> _CliArgs:
    raw = parser.parse_args(argv)
    if (
        not isinstance(raw.repo, str)
        or not isinstance(raw.timeout, float)
        or not isinstance(raw.annotations, int | None)
        or not isinstance(raw.emit_json, bool)
    ):
        raise ValueError("Invalid parsed command-line arguments")
    return _CliArgs(
        repo=raw.repo,
        timeout=raw.timeout,
        annotations=raw.annotations,
        emit_json=raw.emit_json,
    )


async def _main_async(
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
    args = _parse_cli_args(parser, list(argv) if argv is not None else None)

    if args.annotations is not None:
        try:
            annotations = await fetch_run_annotations_async(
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

    report = await probe_pipeline_health_async(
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


def main(
    argv: Sequence[str] | None = None,
    *,
    runner: CommandRunner = default_runner,
    clock: Clock = default_clock,
) -> int:
    return asyncio.run(_main_async(argv, runner=runner, clock=clock))


if __name__ == "__main__":
    raise SystemExit(main())
