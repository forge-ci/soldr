#!/usr/bin/env python3
"""Causal diagnostics for required-job skips, missing needs, and cancellations.

Shared helper for `.github/scripts/ci_summary.py` (soldr#5446, #5447, #5448).
Turns bare states like ``build-linux-x64: skipped`` or ``python-tests: missing``
into first-screen explanations answering:
  1. What broke (required job, state, candidate identity)
  2. Why it happened (planner -> gate -> prerequisite trace, or first causal
     failure before sentinel cancellation)
  3. What to do next (concrete workflow/wiring check and actionable job/attempt
     links — never blaming a runner or fetching logs for a job that never ran)
"""

# pyright: strict, reportUnnecessaryComparison=error, reportUnnecessaryContains=error, reportMatchNotExhaustive=error

from __future__ import annotations

import re
import sys
from collections.abc import Callable, Mapping, Sequence
from dataclasses import dataclass
from enum import Enum
from typing import NewType, TypeAlias, TypedDict, cast

JsonValue: TypeAlias = (
    str | int | float | bool | None | list["JsonValue"] | dict[str, "JsonValue"]
)

STDLIB_PYTHON_FLOOR = (3, 10)
if sys.version_info < STDLIB_PYTHON_FLOOR:  # pragma: no cover - old runner image
    sys.exit(
        f"ci_summary_diagnostics.py needs Python >= "
        f"{'.'.join(map(str, STDLIB_PYTHON_FLOOR))}, got {sys.version.split()[0]}"
    )

_SECRET_PATTERNS: tuple[re.Pattern[str], ...] = (
    re.compile(r"(?i)bearer\s+[A-Za-z0-9._~+/=-]+"),
    re.compile(r"\bgh[pousr]_[A-Za-z0-9_]{10,}\b"),
    re.compile(r"\bgithub_pat_[A-Za-z0-9_]{10,}\b"),
    re.compile(r"(https?://)[^/\s:@]+:[^/\s@]+@"),
)


class CandidateKind(Enum):
    """Distinguish a PR head commit from a merge-group queue tree or branch commit."""

    PR_HEAD = "pr_head"
    MERGE_GROUP_TREE = "merge_group_tree"
    BRANCH_COMMIT = "branch_commit"
    DISPATCH_COMMIT = "dispatch_commit"
    SCHEDULED_COMMIT = "scheduled_commit"
    OTHER = "other"


class JobOutcomeKind(Enum):
    """Normalized outcome of a job in `needs` or the run-attempt API."""

    SUCCESS = "success"
    FAILURE = "failure"
    SKIPPED = "skipped"
    CANCELLED = "cancelled"
    ABANDONED = "abandoned"
    TIMED_OUT = "timed_out"
    STARTUP_FAILURE = "startup_failure"
    ACTION_REQUIRED = "action_required"
    NEUTRAL = "neutral"
    QUEUED = "queued"
    IN_PROGRESS = "in_progress"
    MISSING = "missing"
    OTHER = "other"


class SkipCause(Enum):
    """Root-cause classification for a non-green required job."""

    SKIPPED_ANCESTOR_GUARD = "skipped_ancestor_guard"
    UPSTREAM_FAILED = "upstream_failed"
    UPSTREAM_CANCELLED = "upstream_cancelled"
    GATE_DENIED = "gate_denied"
    MISSING_PLANNER_OUTPUT = "missing_planner_output"
    MISSING_FROM_NEEDS = "missing_from_needs"
    QUEUED_OR_IN_PROGRESS = "queued_or_in_progress"
    SKIPPED_UNKNOWN = "skipped_unknown"
    CONCLUDED_FAILURE = "concluded_failure"
    CONCLUDED_CANCELLED = "concluded_cancelled"
    RUNNER_CAPACITY_CANCELLED = "runner_capacity_cancelled"
    CONCLUDED_OTHER = "concluded_other"


class CiJobId(Enum):
    """Canonical job identifiers in `.github/workflows/ci.yml` (verified by `ci_workflow_spec.py`)."""

    CI_PRE = "ci-pre"
    CANCEL_SUPERSEDED = "cancel-superseded"
    CI_MODE = "ci-mode"
    LINT_DOCS = "lint-docs"
    LINT_POOL = "lint-pool"
    LINT = "lint"
    SIGNED_LINT = "signed-lint"
    SIGNED_REUSED_LINT = "signed-reused-lint"
    PR_ATTEST = "pr-attest"
    PYTHON_TESTS = "python-tests"
    BUILD_LINUX_X64 = "build-linux-x64"
    BUILD_LINUX_X64_MQ = "build-linux-x64-mq"
    PEP517_DAEMON_SMOKE = "pep517-daemon-smoke"
    E2E_LINUX_X64 = "e2e-linux-x64"
    WINDOWS_E2E_POLICY = "windows-e2e-policy"
    E2E_CROSS_BOOTSTRAP_SOLDR = "e2e-cross-bootstrap-soldr"
    E2E_LINUX_X64_GNU_BUILD = "e2e-linux-x64-gnu-build"
    E2E_LINUX_ARM64_BUILD = "e2e-linux-arm64-build"
    E2E_LINUX_ARM64 = "e2e-linux-arm64"
    E2E_LINUX_X64_MUSL_BUILD = "e2e-linux-x64-musl-build"
    E2E_LINUX_X64_MUSL = "e2e-linux-x64-musl"
    E2E_LINUX_ARM64_MUSL_BUILD = "e2e-linux-arm64-musl-build"
    E2E_LINUX_ARM64_MUSL = "e2e-linux-arm64-musl"
    E2E_MACOS_X64_BUILD = "e2e-macos-x64-build"
    E2E_MACOS_X64 = "e2e-macos-x64"
    E2E_MACOS_ARM64_BUILD = "e2e-macos-arm64-build"
    E2E_MACOS_ARM64 = "e2e-macos-arm64"
    E2E_WINDOWS_X64_BUILD = "e2e-windows-x64-build"
    E2E_WINDOWS_X64 = "e2e-windows-x64"
    E2E_WINDOWS_X64_GNU_BUILD = "e2e-windows-x64-gnu-build"
    E2E_WINDOWS_X64_GNU = "e2e-windows-x64-gnu"
    E2E_WINDOWS_ARM64_BUILD = "e2e-windows-arm64-build"
    E2E_WINDOWS_ARM64 = "e2e-windows-arm64"
    WHEEL_CROSS_POLICY = "wheel-cross-policy"
    WHEEL_CROSS_VERIFY = "wheel-cross-verify"
    RELD_DOGFOOD_PROOF_LINUX = "reld-dogfood-proof-linux"
    RELD_LIVE_FETCH_WINDOWS_X64 = "reld-live-fetch-windows-x64"
    SETUP_SOLDR_ACTION = "setup-soldr-action"
    COOK_SIZE_GATE = "cook-size-gate"
    MACOS_RECOVERY_REPLAY = "macos-recovery-replay"
    FULL_COVERAGE = "full-coverage"
    CI_SUMMARY = "ci-summary"
    CANCEL_ON_BOOTSTRAP_FAILURE = "cancel-on-bootstrap-failure"
    CANCEL_ON_E2E_LINUX_X64_FAILURE = "cancel-on-e2e-linux-x64-failure"
    QUEUE_CACHE_JANITOR = "queue-cache-janitor"


class LegacyCiJobId(Enum):
    """Retired historical `ci.yml` job IDs retained for historical run/fixture diagnostics."""

    ROUTE = "route"
    PATH_SELECTION = "path-selection"
    GATE_BUILD_LINUX_X64 = "gate-build-linux-x64"


# stringly: edge
def ci_job_wire(job: CiJobId | LegacyCiJobId) -> str:
    return job.value


# stringly: edge
def ci_workflow_job_ids() -> frozenset[str]:
    """Return the canonical set of active `ci.yml` job IDs for spec parity checks."""
    return frozenset(member.value for member in CiJobId)


# stringly: edge
def parse_ci_job_id(job_id: str) -> CiJobId | LegacyCiJobId | None:
    for member in CiJobId:
        if member.value == job_id:
            return member
    for legacy in LegacyCiJobId:
        if legacy.value == job_id:
            return legacy
    return None


class KnownJobRole(Enum):
    """Well-known workflow job IDs referenced during planner -> gate -> consumer tracing."""

    CI_MODE = "ci-mode"
    GATE_LINUX = "gate-build-linux-x64"
    LINT = "lint"
    BUILD_LINUX = "build-linux-x64"
    BUILD_LINUX_MQ = "build-linux-x64-mq"
    OTHER = "other"


# stringly: edge
def parse_known_job_role(job_id: str) -> KnownJobRole:
    for member in KnownJobRole:
        if member is not KnownJobRole.OTHER and member.value == job_id:
            return member
    return KnownJobRole.OTHER


# stringly: edge
def parse_candidate_kind(event_name: str) -> CandidateKind:
    cleaned = event_name.strip().lower()
    if cleaned == "pull_request":
        return CandidateKind.PR_HEAD
    if cleaned == "merge_group":
        return CandidateKind.MERGE_GROUP_TREE
    if cleaned == "push":
        return CandidateKind.BRANCH_COMMIT
    if cleaned == "workflow_dispatch":
        return CandidateKind.DISPATCH_COMMIT
    if cleaned == "schedule":
        return CandidateKind.SCHEDULED_COMMIT
    return CandidateKind.OTHER


# stringly: edge
def candidate_kind_wire(kind: CandidateKind) -> str:
    return kind.value


# stringly: edge
def parse_outcome_kind(raw: object) -> JobOutcomeKind:
    if not isinstance(raw, str):
        return JobOutcomeKind.MISSING
    cleaned = raw.strip().lower()
    if not cleaned:
        return JobOutcomeKind.MISSING
    for member in JobOutcomeKind:
        if member is not JobOutcomeKind.OTHER and member.value == cleaned:
            return member
    return JobOutcomeKind.OTHER


# stringly: edge
def outcome_kind_wire(kind: JobOutcomeKind) -> str:
    return kind.value


# stringly: edge
def skip_cause_wire(cause: SkipCause) -> str:
    return cause.value


# stringly: edge
@dataclass(frozen=True)
class _AttemptJob:
    """Typed boundary projection of one GitHub Actions attempt job object."""

    name: str
    job_id: int | None
    html_url: str
    status: JobOutcomeKind
    is_completed: bool
    conclusion: JobOutcomeKind
    completed_at: str
    started_at: str
    failed_step: str
    runner_assigned: bool | None
    labels: tuple[str, ...] = ()
    runner_capacity_cancelled: bool = False
    runner_capacity_strict: bool = False


# stringly: edge
@dataclass(frozen=True)
class _NeedsEntry:
    """Typed boundary projection of one GitHub Actions `needs.<job>` object."""

    job_id: str
    result: JobOutcomeKind
    outputs: Mapping[str, JsonValue]


# stringly: edge
@dataclass(frozen=True)
class _WorkflowRunRecord:
    """Typed boundary projection of one GitHub Actions workflow run object."""

    run_id: int
    event: str
    html_url: str
    head_sha: str


# stringly: edge
def _parse_attempt_job(raw_job: object) -> _AttemptJob | None:
    if isinstance(raw_job, _AttemptJob):
        return raw_job
    if not isinstance(raw_job, Mapping):
        return None
    job_map = cast(Mapping[str, object], raw_job)
    raw_id = job_map.get("id")
    job_id = (
        raw_id if isinstance(raw_id, int) and not isinstance(raw_id, bool) else None
    )
    raw_url = job_map.get("html_url")
    html_url = raw_url.strip() if isinstance(raw_url, str) and raw_url.strip() else ""
    raw_status = job_map.get("status")
    is_completed = raw_status == "completed"
    raw_steps = job_map.get("steps")
    failed_step = ""
    has_steps = False
    if isinstance(raw_steps, list):
        step_items = cast(list[object], raw_steps)
        has_steps = len(step_items) > 0
        for raw_step in step_items:
            if not isinstance(raw_step, Mapping):
                continue
            step_map = cast(Mapping[str, object], raw_step)
            if step_map.get("conclusion") == "failure" and not failed_step:
                failed_step = str(step_map.get("name", ""))
    runner_name = job_map.get("runner_name")
    runner_id = job_map.get("runner_id")
    raw_labels = job_map.get("labels")
    labels: tuple[str, ...] = (
        tuple(
            item.strip()
            for item in cast(list[object], raw_labels)
            if isinstance(item, str) and item.strip()
        )
        if isinstance(raw_labels, list)
        else ()
    )
    runner_assigned: bool | None
    if (
        (isinstance(runner_name, str) and runner_name.strip())
        or (
            isinstance(runner_id, int)
            and not isinstance(runner_id, bool)
            and runner_id > 0
        )
        or has_steps
    ):
        runner_assigned = True
    elif "runner_name" in job_map or "runner_id" in job_map or "steps" in job_map:
        runner_assigned = False
    else:
        runner_assigned = None
    conclusion = parse_outcome_kind(job_map.get("conclusion"))
    has_empty_steps = "steps" in job_map and job_map.get("steps") == []
    has_runner_id_key = "runner_id" in job_map
    has_runner_name_key = "runner_name" in job_map
    runner_id_unassigned = runner_id is None or (
        isinstance(runner_id, int)
        and not isinstance(runner_id, bool)
        and runner_id == 0
    )
    runner_name_unassigned = runner_name is None or (
        isinstance(runner_name, str) and not runner_name.strip()
    )
    zero_step_unassigned_cancelled = (
        is_completed
        and conclusion is JobOutcomeKind.CANCELLED
        and has_empty_steps
        and runner_id_unassigned
        and runner_name_unassigned
    )
    runner_capacity_cancelled = zero_step_unassigned_cancelled and (
        has_runner_id_key or has_runner_name_key
    )
    runner_capacity_strict = (
        zero_step_unassigned_cancelled and has_runner_id_key and has_runner_name_key
    )
    return _AttemptJob(
        name=str(job_map.get("name", "")),
        job_id=job_id,
        html_url=html_url,
        status=parse_outcome_kind(raw_status),
        is_completed=is_completed,
        conclusion=conclusion,
        completed_at=str(job_map.get("completed_at") or ""),
        started_at=str(job_map.get("started_at") or ""),
        failed_step=failed_step,
        runner_assigned=runner_assigned,
        labels=labels,
        runner_capacity_cancelled=runner_capacity_cancelled,
        runner_capacity_strict=runner_capacity_strict,
    )


def is_runner_capacity_cancelled(
    raw_job: object, *, require_all_fields: bool = False
) -> bool:
    """Return True iff `raw_job` concluded cancelled with zero steps and no runner assigned."""
    parsed = _parse_attempt_job(raw_job)
    if parsed is None:
        return False
    return (
        parsed.runner_capacity_strict
        if require_all_fields
        else parsed.runner_capacity_cancelled
    )


# stringly: edge
def _parse_needs_entry(needs: object, job_id: str) -> _NeedsEntry | None:
    if not isinstance(needs, Mapping):
        return None
    entry = cast(Mapping[str, object], needs).get(job_id)
    if not isinstance(entry, Mapping):
        return None
    entry_map = cast(Mapping[str, object], entry)
    raw_out = entry_map.get("outputs")
    outputs: Mapping[str, JsonValue] = (
        cast(Mapping[str, JsonValue], raw_out) if isinstance(raw_out, Mapping) else {}
    )
    return _NeedsEntry(
        job_id=job_id,
        result=parse_outcome_kind(entry_map.get("result")),
        outputs=outputs,
    )


# stringly: edge
def _parse_needs_items(needs: object) -> tuple[_NeedsEntry, ...]:
    if not isinstance(needs, Mapping):
        return ()
    needs_map = cast(Mapping[str, object], needs)
    parsed: list[_NeedsEntry] = []
    for job_id in needs_map:
        entry = _parse_needs_entry(needs_map, job_id)
        if entry is not None:
            parsed.append(entry)
    return tuple(parsed)


# stringly: edge
def _parse_workflow_run(raw_run: object) -> _WorkflowRunRecord | None:
    if not isinstance(raw_run, Mapping):
        return None
    run = cast(Mapping[str, object], raw_run)
    rid = run.get("id")
    if not isinstance(rid, int) or isinstance(rid, bool):
        return None
    url = run.get("html_url")
    if not isinstance(url, str) or not url.strip():
        return None
    event = run.get("event")
    head_sha = run.get("head_sha")
    return _WorkflowRunRecord(
        run_id=rid,
        event=event if isinstance(event, str) else "",
        html_url=url.strip(),
        head_sha=head_sha if isinstance(head_sha, str) else "",
    )


# stringly: edge
def _bool_output(outputs: object, key: str) -> bool | None:
    if not isinstance(outputs, Mapping):
        return None
    raw = cast(Mapping[str, object], outputs).get(key)
    if not isinstance(raw, str):
        return None
    cleaned = raw.strip().lower()
    if cleaned == "true":
        return True
    if cleaned == "false":
        return False
    return None


# stringly: edge
def _str_output(outputs: object, key: str) -> str:
    if not isinstance(outputs, Mapping):
        return ""
    raw = cast(Mapping[str, object], outputs).get(key)
    return raw.strip() if isinstance(raw, str) else ""


# stringly: edge
def _is_expected_skipped(raw: str) -> bool:
    return raw.strip().lower() == "skipped"


# stringly: edge
def _is_expected_never(raw: str) -> bool:
    return raw.strip().lower() == "never"


# stringly: edge
def _is_cancel_sentinel_name(name: str) -> bool:
    return name.startswith("Cancel run (")


def sanitize_diagnostic_text(text: str, *, secrets: tuple[str, ...] = ()) -> str:
    """Redact credentials and bearer tokens from diagnostic output."""
    cleaned = text
    for secret in secrets:
        if secret and len(secret) >= 4:
            cleaned = cleaned.replace(secret, "[REDACTED]")
    for pattern in _SECRET_PATTERNS:
        if pattern.groups:
            cleaned = pattern.sub(r"\1[REDACTED]@", cleaned)
        else:
            cleaned = pattern.sub("[REDACTED]", cleaned)
    return cleaned


@dataclass(frozen=True)
class CandidateIdentity:
    """Explicit candidate commit identity separating PR heads from merge-group trees."""

    kind: CandidateKind
    expected_sha: str
    selected_sha: str
    pr_number: int | None = None
    ref: str = ""

    def label(self) -> str:
        short = self.expected_sha[:12] if self.expected_sha else "unknown"
        if self.kind is CandidateKind.PR_HEAD:
            prefix = f"PR #{self.pr_number} head" if self.pr_number else "PR head"
            return f"{prefix} {short}"
        if self.kind is CandidateKind.MERGE_GROUP_TREE:
            return f"merge-group tree {short}"
        if self.kind is CandidateKind.BRANCH_COMMIT:
            return f"branch commit {short}"
        if self.kind is CandidateKind.DISPATCH_COMMIT:
            return f"dispatch candidate {short}"
        if self.kind is CandidateKind.SCHEDULED_COMMIT:
            return f"scheduled commit {short}"
        return f"candidate {short}"


@dataclass(frozen=True)
class RunContext:
    """GitHub Actions run-attempt identity used to construct exact attempt/job links."""

    repository: str
    run_id: str
    run_attempt: str
    server_url: str = "https://github.com"

    def attempt_url(self) -> str:
        base = self.server_url.rstrip("/") or "https://github.com"
        if not self.repository or not self.run_id:
            return ""
        if self.run_attempt:
            return f"{base}/{self.repository}/actions/runs/{self.run_id}/attempts/{self.run_attempt}"
        return f"{base}/{self.repository}/actions/runs/{self.run_id}"

    def job_url_for_id(self, job_id: int) -> str:
        base = self.server_url.rstrip("/") or "https://github.com"
        if not self.repository or not self.run_id:
            return ""
        return f"{base}/{self.repository}/actions/runs/{self.run_id}/job/{job_id}"


@dataclass(frozen=True)
class PrerequisiteState:
    """Observed state of one upstream prerequisite job."""

    job_id: str
    outcome: JobOutcomeKind
    url: str = ""


@dataclass(frozen=True)
class DiagnosticLink:
    """One labeled actionable URL for a job or run attempt."""

    label: str
    url: str


@dataclass(frozen=True)
class ReasonPair:
    """One failed job display name paired with its rendered diagnostic cause."""

    job: str
    detail: str


@dataclass(frozen=True)
class RequiredJobDiagnostic:
    """Structured causal diagnosis for one non-green required job."""

    job_id: str
    display_name: str
    outcome: JobOutcomeKind
    cause: SkipCause
    summary: str
    next_step: str
    prerequisites: tuple[PrerequisiteState, ...]
    links: tuple[DiagnosticLink, ...]
    runner_assigned: bool | None = None

    def format_error_line(self) -> str:
        links_text = " · ".join(f"{link.label} {link.url}" for link in self.links)
        tail = f" {links_text}" if links_text else ""
        return (
            f"{self.job_id}: {outcome_kind_wire(self.outcome)} -- "
            f"{self.summary} Next: {self.next_step}{tail}"
        )

    def to_json_obj(self) -> object:
        return {
            "job": self.job_id,
            "display_name": self.display_name,
            "outcome": outcome_kind_wire(self.outcome),
            "cause": skip_cause_wire(self.cause),
            "summary": self.summary,
            "next_step": self.next_step,
            "runner_assigned": self.runner_assigned,
            "prerequisites": [
                {
                    "job": pre.job_id,
                    "outcome": outcome_kind_wire(pre.outcome),
                    "url": pre.url,
                }
                for pre in self.prerequisites
            ],
            "links": [{"label": link.label, "url": link.url} for link in self.links],
        }


class RunnerCapacityCancellationJson(TypedDict):
    """Typed JSON serialization of `RunnerCapacityCancellation`."""

    job: str
    job_id: int | None
    cause: str
    runner_assigned: bool
    runner_labels: list[str]
    url: str
    guidance: str


@dataclass(frozen=True)
class RunnerCapacityCancellation:
    """Structured metadata for a zero-step unassigned cancelled job (#5827)."""

    job: str
    job_id: int | None
    runner_labels: tuple[str, ...]
    url: str
    guidance: str

    def to_json_obj(self) -> RunnerCapacityCancellationJson:
        payload: RunnerCapacityCancellationJson = {
            "job": self.job,
            "job_id": self.job_id,
            "cause": skip_cause_wire(SkipCause.RUNNER_CAPACITY_CANCELLED),
            "runner_assigned": False,
            "runner_labels": list(self.runner_labels),
            "url": self.url,
            "guidance": self.guidance,
        }
        return payload


def _runner_capacity_guidance(
    runner_labels: tuple[str, ...], run_ctx: RunContext
) -> str:
    label_clause = (
        f" for runner label(s) [{', '.join(runner_labels)}]" if runner_labels else ""
    )
    if run_ctx.run_id:
        rerun_cmd = f"`gh run rerun {run_ctx.run_id} --failed`"
    else:
        rerun_cmd = "the failed jobs"
    return (
        f"Check runner pool capacity{label_clause} and rerun {rerun_cmd} "
        "once runner capacity recovers (coverage remains fail-closed until executed)."
    )


def collect_runner_capacity_cancellations(
    attempt_jobs: Sequence[object],
    *,
    run_ctx: RunContext,
    exempt_prefixes: tuple[str, ...],
    supersedable_jobs: frozenset[str],
    secrets: tuple[str, ...] = (),
) -> tuple[RunnerCapacityCancellation, ...]:
    """Collect structured metadata for zero-step unassigned cancelled jobs (#5827)."""
    found: list[RunnerCapacityCancellation] = []
    for raw_job in attempt_jobs:
        parsed = _parse_attempt_job(raw_job)
        if parsed is None or not parsed.runner_capacity_cancelled:
            continue
        if (
            _is_cancel_sentinel_name(parsed.name)
            or parsed.name.startswith(exempt_prefixes)
            or parsed.name in supersedable_jobs
        ):
            continue
        guidance = sanitize_diagnostic_text(
            _runner_capacity_guidance(parsed.labels, run_ctx), secrets=secrets
        )
        found.append(
            RunnerCapacityCancellation(
                job=parsed.name,
                job_id=parsed.job_id,
                runner_labels=parsed.labels,
                url=_url_from_job(parsed, run_ctx),
                guidance=guidance,
            )
        )
    return tuple(found)


@dataclass(frozen=True)
class FailedJobRecord:
    """One primary failing or unfinished job discovered during cancellation/audit."""

    name: str
    job_id: str
    outcome: JobOutcomeKind
    completed_at: str
    started_at: str
    step_name: str
    url: str
    is_unfinished: bool = False


@dataclass(frozen=True)
class CancellationAnalysis:
    """Separates first causal failure from downstream cancelled siblings (#5448)."""

    primary_failures: tuple[FailedJobRecord, ...]
    cancelled_siblings: tuple[str, ...]
    cancel_sentinels: tuple[str, ...]

    @property
    def has_primary_failure(self) -> bool:
        return bool(self.primary_failures)

    @property
    def first_cause(self) -> FailedJobRecord | None:
        return self.primary_failures[0] if self.primary_failures else None


_JOB_DISPLAY_NAMES: dict[CiJobId | LegacyCiJobId, str] = {
    CiJobId.CI_PRE: "CI Pre",
    CiJobId.CANCEL_SUPERSEDED: "Cancel superseded queue runs",
    CiJobId.CI_MODE: "CI mode",
    LegacyCiJobId.ROUTE: "Route runners",
    LegacyCiJobId.PATH_SELECTION: "CI path selection",
    CiJobId.LINT: "Lint",
    CiJobId.LINT_POOL: "Select Lint runner",
    CiJobId.LINT_DOCS: "Lint (docs no-op)",
    CiJobId.SIGNED_LINT: "Signed lint attestations",
    CiJobId.SIGNED_REUSED_LINT: "Sign verified queue lint receipts",
    CiJobId.PR_ATTEST: "pr-attest",
    CiJobId.PYTHON_TESTS: "Python tests",
    LegacyCiJobId.GATE_BUILD_LINUX_X64: "Gate Linux x64",
    CiJobId.BUILD_LINUX_X64: "Linux x64",
    CiJobId.BUILD_LINUX_X64_MQ: "Linux x64 (merge queue)",
    CiJobId.PEP517_DAEMON_SMOKE: "pep517-daemon-smoke",
    CiJobId.E2E_LINUX_X64: "build",
    CiJobId.E2E_CROSS_BOOTSTRAP_SOLDR: "bootstrap soldr for darwin/msvc cross-builds",
    CiJobId.E2E_LINUX_X64_GNU_BUILD: "native-build x86_64-unknown-linux-gnu (glibc floor)",
    CiJobId.E2E_LINUX_ARM64_BUILD: "cross-build aarch64-unknown-linux-gnu (linux host)",
    CiJobId.E2E_LINUX_ARM64: "target-run aarch64-unknown-linux-gnu",
    CiJobId.E2E_LINUX_X64_MUSL_BUILD: "cross-build x86_64-unknown-linux-musl (linux host)",
    CiJobId.E2E_LINUX_X64_MUSL: "target-run x86_64-unknown-linux-musl",
    CiJobId.E2E_LINUX_ARM64_MUSL_BUILD: "cross-build aarch64-unknown-linux-musl (linux host)",
    CiJobId.E2E_LINUX_ARM64_MUSL: "target-run aarch64-unknown-linux-musl",
    CiJobId.E2E_MACOS_X64_BUILD: "cross-build x86_64-apple-darwin (linux host)",
    CiJobId.E2E_MACOS_X64: "run x86_64-apple-darwin archive (macOS Intel)",
    CiJobId.E2E_MACOS_ARM64_BUILD: "cross-build aarch64-apple-darwin (linux host)",
    CiJobId.E2E_MACOS_ARM64: "run aarch64-apple-darwin archive (macOS ARM)",
    CiJobId.E2E_WINDOWS_X64_BUILD: "cross-build x86_64-pc-windows-msvc (linux host)",
    CiJobId.E2E_WINDOWS_X64: "target-run x86_64-pc-windows-msvc",
    CiJobId.E2E_WINDOWS_X64_GNU_BUILD: "cross-build x86_64-pc-windows-gnu (linux host)",
    CiJobId.E2E_WINDOWS_X64_GNU: "target-run x86_64-pc-windows-gnu",
    CiJobId.E2E_WINDOWS_ARM64_BUILD: "cross-build aarch64-pc-windows-msvc (linux host)",
    CiJobId.E2E_WINDOWS_ARM64: "target-run aarch64-pc-windows-msvc",
    CiJobId.WINDOWS_E2E_POLICY: "Windows E2E policy",
    CiJobId.WHEEL_CROSS_POLICY: "wheel lane policy",
    CiJobId.WHEEL_CROSS_VERIFY: "soldr wheel --target ${{ matrix.target }} (tag vs bytes)",
    CiJobId.RELD_DOGFOOD_PROOF_LINUX: "reld dogfood proof (linux x64)",
    CiJobId.RELD_LIVE_FETCH_WINDOWS_X64: "reld live fetch (windows x64)",
    CiJobId.SETUP_SOLDR_ACTION: "Setup soldr action smoke",
    CiJobId.COOK_SIZE_GATE: "Cook size gate",
    CiJobId.MACOS_RECOVERY_REPLAY: "macOS Recovery replay",
    CiJobId.FULL_COVERAGE: "Full coverage",
    CiJobId.CI_SUMMARY: "CI summary",
    CiJobId.CANCEL_ON_BOOTSTRAP_FAILURE: "Cancel run (bootstrap soldr failed)",
    CiJobId.CANCEL_ON_E2E_LINUX_X64_FAILURE: "Cancel run (e2e-linux-x64 build failed)",
    CiJobId.QUEUE_CACHE_JANITOR: "End-of-queue cache janitor",
}

_MATRIX_SUFFIX_JOBS: frozenset[CiJobId] = frozenset({CiJobId.PEP517_DAEMON_SMOKE})
_EXPR_PLACEHOLDER_RE = re.compile(r"\$\{\{[^}]+\}\}")

_JOB_PREREQUISITES: dict[CiJobId, tuple[CiJobId | LegacyCiJobId, ...]] = {
    CiJobId.BUILD_LINUX_X64: (
        CiJobId.CI_MODE,
        LegacyCiJobId.ROUTE,
        LegacyCiJobId.PATH_SELECTION,
        CiJobId.LINT_POOL,
        CiJobId.LINT,
        LegacyCiJobId.GATE_BUILD_LINUX_X64,
    ),
    CiJobId.BUILD_LINUX_X64_MQ: (
        CiJobId.CI_MODE,
        LegacyCiJobId.ROUTE,
        LegacyCiJobId.PATH_SELECTION,
    ),
    CiJobId.LINT: (CiJobId.CI_MODE, LegacyCiJobId.ROUTE, CiJobId.LINT_POOL),
    CiJobId.LINT_POOL: (CiJobId.CI_MODE,),
    CiJobId.SIGNED_LINT: (CiJobId.CI_MODE, CiJobId.LINT),
    CiJobId.SIGNED_REUSED_LINT: (CiJobId.CI_MODE,),
    CiJobId.LINT_DOCS: (CiJobId.CI_MODE,),
    CiJobId.PR_ATTEST: (CiJobId.CI_MODE,),
    CiJobId.PYTHON_TESTS: (CiJobId.CI_MODE,),
    CiJobId.PEP517_DAEMON_SMOKE: (CiJobId.CI_MODE, CiJobId.BUILD_LINUX_X64),
    CiJobId.E2E_LINUX_X64: (CiJobId.CI_MODE, CiJobId.BUILD_LINUX_X64),
    CiJobId.WINDOWS_E2E_POLICY: (CiJobId.CI_MODE, CiJobId.BUILD_LINUX_X64),
    CiJobId.E2E_CROSS_BOOTSTRAP_SOLDR: (CiJobId.CI_MODE, CiJobId.BUILD_LINUX_X64),
    CiJobId.E2E_LINUX_X64_GNU_BUILD: (
        CiJobId.CI_MODE,
        CiJobId.E2E_CROSS_BOOTSTRAP_SOLDR,
    ),
    CiJobId.E2E_LINUX_ARM64_BUILD: (
        CiJobId.CI_MODE,
        CiJobId.E2E_CROSS_BOOTSTRAP_SOLDR,
        CiJobId.WINDOWS_E2E_POLICY,
    ),
    CiJobId.E2E_LINUX_ARM64: (
        CiJobId.CI_MODE,
        CiJobId.E2E_LINUX_ARM64_BUILD,
        CiJobId.WINDOWS_E2E_POLICY,
    ),
    CiJobId.E2E_LINUX_X64_MUSL_BUILD: (
        CiJobId.CI_MODE,
        CiJobId.E2E_CROSS_BOOTSTRAP_SOLDR,
        CiJobId.WINDOWS_E2E_POLICY,
    ),
    CiJobId.E2E_LINUX_X64_MUSL: (
        CiJobId.CI_MODE,
        CiJobId.E2E_LINUX_X64_MUSL_BUILD,
        CiJobId.WINDOWS_E2E_POLICY,
    ),
    CiJobId.E2E_LINUX_ARM64_MUSL_BUILD: (
        CiJobId.CI_MODE,
        CiJobId.E2E_CROSS_BOOTSTRAP_SOLDR,
        CiJobId.WINDOWS_E2E_POLICY,
    ),
    CiJobId.E2E_LINUX_ARM64_MUSL: (
        CiJobId.CI_MODE,
        CiJobId.E2E_LINUX_ARM64_MUSL_BUILD,
        CiJobId.WINDOWS_E2E_POLICY,
    ),
    CiJobId.E2E_MACOS_ARM64_BUILD: (
        CiJobId.CI_MODE,
        CiJobId.E2E_CROSS_BOOTSTRAP_SOLDR,
    ),
    CiJobId.E2E_MACOS_ARM64: (CiJobId.CI_MODE, CiJobId.E2E_MACOS_ARM64_BUILD),
    CiJobId.E2E_MACOS_X64_BUILD: (
        CiJobId.CI_MODE,
        CiJobId.E2E_CROSS_BOOTSTRAP_SOLDR,
        CiJobId.WINDOWS_E2E_POLICY,
    ),
    CiJobId.E2E_MACOS_X64: (CiJobId.CI_MODE, CiJobId.E2E_MACOS_X64_BUILD),
    CiJobId.E2E_WINDOWS_X64_BUILD: (
        CiJobId.CI_MODE,
        CiJobId.E2E_CROSS_BOOTSTRAP_SOLDR,
        CiJobId.WINDOWS_E2E_POLICY,
    ),
    CiJobId.E2E_WINDOWS_X64: (CiJobId.CI_MODE, CiJobId.E2E_WINDOWS_X64_BUILD),
    CiJobId.E2E_WINDOWS_X64_GNU_BUILD: (
        CiJobId.CI_MODE,
        CiJobId.E2E_CROSS_BOOTSTRAP_SOLDR,
        CiJobId.WINDOWS_E2E_POLICY,
    ),
    CiJobId.E2E_WINDOWS_X64_GNU: (
        CiJobId.CI_MODE,
        CiJobId.E2E_WINDOWS_X64_GNU_BUILD,
    ),
    CiJobId.E2E_WINDOWS_ARM64_BUILD: (
        CiJobId.CI_MODE,
        CiJobId.E2E_CROSS_BOOTSTRAP_SOLDR,
        CiJobId.WINDOWS_E2E_POLICY,
    ),
    CiJobId.E2E_WINDOWS_ARM64: (CiJobId.CI_MODE, CiJobId.E2E_WINDOWS_ARM64_BUILD),
    CiJobId.WHEEL_CROSS_POLICY: (CiJobId.CI_MODE, CiJobId.BUILD_LINUX_X64),
    CiJobId.WHEEL_CROSS_VERIFY: (
        CiJobId.CI_MODE,
        CiJobId.WHEEL_CROSS_POLICY,
        CiJobId.E2E_CROSS_BOOTSTRAP_SOLDR,
    ),
    CiJobId.RELD_DOGFOOD_PROOF_LINUX: (CiJobId.CI_MODE, CiJobId.BUILD_LINUX_X64),
    CiJobId.RELD_LIVE_FETCH_WINDOWS_X64: (
        CiJobId.CI_MODE,
        CiJobId.E2E_WINDOWS_X64_BUILD,
    ),
    CiJobId.SETUP_SOLDR_ACTION: (CiJobId.CI_MODE, CiJobId.BUILD_LINUX_X64),
    CiJobId.COOK_SIZE_GATE: (CiJobId.CI_MODE, CiJobId.BUILD_LINUX_X64),
    CiJobId.MACOS_RECOVERY_REPLAY: (CiJobId.CI_MODE,),
    CiJobId.FULL_COVERAGE: (
        CiJobId.CI_MODE,
        CiJobId.LINT,
        CiJobId.BUILD_LINUX_X64,
        CiJobId.PYTHON_TESTS,
    ),
}

_PRIMARY_FAILURE_OUTCOMES: frozenset[JobOutcomeKind] = frozenset(
    {
        JobOutcomeKind.FAILURE,
        JobOutcomeKind.TIMED_OUT,
        JobOutcomeKind.STARTUP_FAILURE,
        JobOutcomeKind.ACTION_REQUIRED,
        JobOutcomeKind.NEUTRAL,
    }
)


def display_name_for_job(job_id: str) -> str:
    parsed = parse_ci_job_id(job_id)
    if parsed is None:
        return job_id
    return _JOB_DISPLAY_NAMES.get(parsed, job_id)


def _first_matching_job(
    attempt_jobs: Sequence[object], matcher: Callable[[str], bool]
) -> _AttemptJob | None:
    for raw_job in attempt_jobs:
        parsed = _parse_attempt_job(raw_job)
        if parsed is None:
            continue
        if matcher(parsed.name):
            return parsed
    return None


def _find_attempt_job(
    job_id: str, attempt_jobs: Sequence[object]
) -> _AttemptJob | None:
    display = display_name_for_job(job_id)
    candidates = (display, job_id)
    found = _first_matching_job(attempt_jobs, lambda name: name in candidates)
    if found is not None:
        return found
    prefix = f"{display} /"
    found = _first_matching_job(attempt_jobs, lambda name: name.startswith(prefix))
    if found is not None:
        return found
    if "${{" in display:
        parts = _EXPR_PLACEHOLDER_RE.split(display)
        pattern = re.compile(
            ".+".join(re.escape(part) for part in parts) + r"(?: / .+)?"
        )
        found = _first_matching_job(
            attempt_jobs, lambda name: pattern.fullmatch(name) is not None
        )
        if found is not None:
            return found
    if parse_ci_job_id(job_id) in _MATRIX_SUFFIX_JOBS:
        matrix_prefix = f"{display} ("
        return _first_matching_job(
            attempt_jobs, lambda name: name.startswith(matrix_prefix)
        )
    return None


def _url_from_job(job: _AttemptJob | None, run_ctx: RunContext) -> str:
    if job is None:
        return ""
    if job.html_url:
        return job.html_url
    if job.job_id is not None:
        return run_ctx.job_url_for_id(job.job_id)
    return ""


def resolve_job_url(
    job_id: str, attempt_jobs: Sequence[object], run_ctx: RunContext
) -> str:
    return _url_from_job(_find_attempt_job(job_id, attempt_jobs), run_ctx)


def _needs_outputs(needs: object, job_id: str) -> object:
    entry = _parse_needs_entry(needs, job_id)
    return entry.outputs if entry is not None else {}


def _needs_outcome(needs: object, job_id: str) -> JobOutcomeKind:
    entry = _parse_needs_entry(needs, job_id)
    return entry.result if entry is not None else JobOutcomeKind.MISSING


def _collect_prerequisites(
    job_id: str,
    needs: object,
    attempt_jobs: Sequence[object],
    run_ctx: RunContext,
) -> tuple[PrerequisiteState, ...]:
    needs_by_id = {entry.job_id: entry for entry in _parse_needs_items(needs)}
    if not needs_by_id:
        return ()
    parsed_job = parse_ci_job_id(job_id)
    prereq_enums: tuple[CiJobId | LegacyCiJobId, ...] = (
        _JOB_PREREQUISITES.get(parsed_job, (CiJobId.CI_MODE,))
        if isinstance(parsed_job, CiJobId)
        else (CiJobId.CI_MODE,)
    )
    items: list[PrerequisiteState] = []
    for prereq_enum in prereq_enums:
        pid = ci_job_wire(prereq_enum)
        entry = needs_by_id.get(pid)
        if entry is None:
            continue
        items.append(
            PrerequisiteState(
                job_id=pid,
                outcome=entry.result,
                url=resolve_job_url(pid, attempt_jobs, run_ctx),
            )
        )
    return tuple(items)


def _format_prereq_states(prereqs: tuple[PrerequisiteState, ...]) -> str:
    if not prereqs:
        return "none recorded"
    return ", ".join(
        f"{pre.job_id}={outcome_kind_wire(pre.outcome)}" for pre in prereqs
    )


def _build_links(
    *,
    job_id: str,
    prereqs: tuple[PrerequisiteState, ...],
    attempt_jobs: Sequence[object],
    run_ctx: RunContext,
) -> tuple[DiagnosticLink, ...]:
    links: list[DiagnosticLink] = []
    seen_urls: set[str] = set()

    def add(label: str, url: str) -> None:
        if url and url not in seen_urls:
            seen_urls.add(url)
            links.append(DiagnosticLink(label=label, url=url))

    for pre in prereqs:
        role = parse_known_job_role(pre.job_id)
        if role is KnownJobRole.GATE_LINUX:
            add("Gate log", pre.url)
        elif pre.outcome in _PRIMARY_FAILURE_OUTCOMES:
            add(f"Failed {pre.job_id}", pre.url)
        elif role is KnownJobRole.CI_MODE:
            add("CI mode", pre.url)
    add("Consumer", resolve_job_url(job_id, attempt_jobs, run_ctx))
    if not links:
        add("Attempt", run_ctx.attempt_url())
    return tuple(links)


def _diagnose_missing_job(
    *,
    job_id: str,
    display: str,
    prereqs: tuple[PrerequisiteState, ...],
    attempt_jobs: Sequence[object],
    links: tuple[DiagnosticLink, ...],
) -> RequiredJobDiagnostic:
    matched = _find_attempt_job(job_id, attempt_jobs)
    if matched is not None and not matched.is_completed:
        api_status = matched.status
        return RequiredJobDiagnostic(
            job_id=job_id,
            display_name=display,
            outcome=api_status,
            cause=SkipCause.QUEUED_OR_IN_PROGRESS,
            summary=(
                f"Required {display} ({job_id}) is absent from ci-summary needs and "
                f"is still {outcome_kind_wire(api_status)} in the run attempt "
                "(not skipped)."
            ),
            next_step=(
                f"Add '{job_id}' to jobs.ci-summary.needs in .github/workflows/ci.yml "
                "so CI summary waits for it to finish before judging merge readiness."
            ),
            prerequisites=prereqs,
            links=links,
            runner_assigned=matched.runner_assigned,
        )
    if matched is not None:
        api_conclusion = matched.conclusion
        return RequiredJobDiagnostic(
            job_id=job_id,
            display_name=display,
            outcome=JobOutcomeKind.MISSING,
            cause=SkipCause.MISSING_FROM_NEEDS,
            summary=(
                f"Required {display} ({job_id}) is missing from ci-summary needs "
                f"(the run attempt recorded it as {outcome_kind_wire(api_conclusion)}, "
                "but ci-summary did not receive it in needs)."
            ),
            next_step=(
                f"Add '{job_id}' to jobs.ci-summary.needs in .github/workflows/ci.yml "
                "so its outcome is evaluated and reported."
            ),
            prerequisites=prereqs,
            links=links,
            runner_assigned=matched.runner_assigned,
        )
    return RequiredJobDiagnostic(
        job_id=job_id,
        display_name=display,
        outcome=JobOutcomeKind.MISSING,
        cause=SkipCause.MISSING_FROM_NEEDS,
        summary=(
            f"Required {display} ({job_id}) is missing from ci-summary needs and was "
            "not found in this run attempt."
        ),
        next_step=(
            f"Verify '{job_id}' is declared in .github/workflows/ci.yml and listed in "
            "jobs.ci-summary.needs."
        ),
        prerequisites=prereqs,
        links=links,
        runner_assigned=False,
    )


def _diagnose_skip_from_upstream(
    *,
    job_id: str,
    display: str,
    prereqs: tuple[PrerequisiteState, ...],
    links: tuple[DiagnosticLink, ...],
    prereq_text: str,
) -> RequiredJobDiagnostic | None:
    failed_prereqs = [p for p in prereqs if p.outcome in _PRIMARY_FAILURE_OUTCOMES]
    if failed_prereqs:
        names = ", ".join(
            f"{p.job_id}={outcome_kind_wire(p.outcome)}" for p in failed_prereqs
        )
        return RequiredJobDiagnostic(
            job_id=job_id,
            display_name=display,
            outcome=JobOutcomeKind.SKIPPED,
            cause=SkipCause.UPSTREAM_FAILED,
            summary=(
                f"Required {display} ({job_id}) never started because upstream "
                f"prerequisite(s) failed ({names}). Prerequisites: {prereq_text}. "
                "No runner was assigned because the job was skipped, not queued."
            ),
            next_step=(
                f"Fix or inspect the failed prerequisite ({failed_prereqs[0].job_id}) "
                f"first; rerunning {display} alone will not fix an upstream failure."
            ),
            prerequisites=prereqs,
            links=links,
            runner_assigned=False,
        )
    cancelled_prereqs = [
        p
        for p in prereqs
        if p.outcome in (JobOutcomeKind.CANCELLED, JobOutcomeKind.ABANDONED)
    ]
    if cancelled_prereqs:
        names = ", ".join(
            f"{p.job_id}={outcome_kind_wire(p.outcome)}" for p in cancelled_prereqs
        )
        return RequiredJobDiagnostic(
            job_id=job_id,
            display_name=display,
            outcome=JobOutcomeKind.SKIPPED,
            cause=SkipCause.UPSTREAM_CANCELLED,
            summary=(
                f"Required {display} ({job_id}) never started because upstream "
                f"prerequisite(s) were cancelled ({names}). Prerequisites: {prereq_text}. "
                "No runner was assigned because the job was skipped, not queued."
            ),
            next_step=(
                "Check why the upstream job or run was cancelled, then re-run the "
                "workflow attempt if the candidate is still current."
            ),
            prerequisites=prereqs,
            links=links,
            runner_assigned=False,
        )
    return None


def _diagnose_skip_from_gate_or_planner(
    *,
    job_id: str,
    display: str,
    needs: object,
    prereqs: tuple[PrerequisiteState, ...],
    links: tuple[DiagnosticLink, ...],
    prereq_text: str,
    candidate: CandidateIdentity,
    mode_label: str,
) -> RequiredJobDiagnostic | None:
    role = parse_known_job_role(job_id)
    is_linux_host = role in (KnownJobRole.BUILD_LINUX, KnownJobRole.BUILD_LINUX_MQ)
    if not is_linux_host:
        return None
    ci_mode_id = ci_job_wire(CiJobId.CI_MODE)
    gate_linux_id = ci_job_wire(LegacyCiJobId.GATE_BUILD_LINUX_X64)
    ci_mode_out = _needs_outputs(needs, ci_mode_id)
    gate_entry = _parse_needs_entry(needs, gate_linux_id)
    gate_out = _needs_outputs(needs, gate_linux_id)
    gate_allow = _bool_output(gate_out, "allow_build_linux_x64")
    planner_run_build = _bool_output(ci_mode_out, "run_build_linux_x64")
    planner_run_mq = _bool_output(ci_mode_out, "run_build_linux_x64_mq")
    expected_lint_raw = _str_output(ci_mode_out, "expected_lint_result")
    raw_run_build = _str_output(ci_mode_out, "run_build_linux_x64") or "missing"
    raw_docs = _str_output(ci_mode_out, "docs_only") or "missing"

    if gate_entry is not None and gate_allow is False:
        return RequiredJobDiagnostic(
            job_id=job_id,
            display_name=display,
            outcome=JobOutcomeKind.SKIPPED,
            cause=SkipCause.GATE_DENIED,
            summary=(
                f"Required {display} ({job_id}) never started because Gate Linux x64 "
                "denied admission (allow_build_linux_x64=false). "
                f"Prerequisites: {prereq_text}. No runner was assigned because the "
                "job was skipped, not queued."
            ),
            next_step=(
                "Inspect the Gate Linux x64 step log and ci_plan.py gate inputs "
                f"(expected_lint_result={expected_lint_raw or 'missing'}, "
                f"run_build_linux_x64={raw_run_build}) to see which admission "
                "predicate failed."
            ),
            prerequisites=prereqs,
            links=links,
            runner_assigned=False,
        )

    if (
        planner_run_build is False
        or (role is KnownJobRole.BUILD_LINUX_MQ and planner_run_mq is False)
        or (role is KnownJobRole.BUILD_LINUX and _is_expected_never(expected_lint_raw))
    ):
        return RequiredJobDiagnostic(
            job_id=job_id,
            display_name=display,
            outcome=JobOutcomeKind.SKIPPED,
            cause=SkipCause.GATE_DENIED,
            summary=(
                f"Required {display} ({job_id}) never started because the planner "
                f"(ci-mode, tier={mode_label}) did not schedule it "
                f"(run_build_linux_x64={raw_run_build}, "
                f"expected_lint_result={expected_lint_raw or 'missing'}, "
                f"docs_only={raw_docs}). Prerequisites: {prereq_text}. "
                "No runner was assigned because the job was skipped, not queued."
            ),
            next_step=(
                "Align ci_plan.py with ci/summary-contract.json and ci_summary.py "
                f"for {candidate.label()} ({mode_label} tier). A test rerun will not "
                "fix a planner/contract mismatch."
            ),
            prerequisites=prereqs,
            links=links,
            runner_assigned=False,
        )

    missing_outputs: list[str] = []
    if _needs_outcome(needs, ci_mode_id) is JobOutcomeKind.SUCCESS:
        if (
            role is KnownJobRole.BUILD_LINUX
            and not expected_lint_raw
            and gate_entry is None
        ):
            missing_outputs.append("ci-mode.outputs.expected_lint_result")
        if gate_entry is not None and gate_allow is None:
            missing_outputs.append("gate-build-linux-x64.outputs.allow_build_linux_x64")
        if role is KnownJobRole.BUILD_LINUX_MQ and planner_run_mq is None:
            missing_outputs.append("ci-mode.outputs.run_build_linux_x64_mq")
    if missing_outputs:
        return RequiredJobDiagnostic(
            job_id=job_id,
            display_name=display,
            outcome=JobOutcomeKind.SKIPPED,
            cause=SkipCause.MISSING_PLANNER_OUTPUT,
            summary=(
                f"Required {display} ({job_id}) never started because required "
                f"planner/gate output(s) were missing ({', '.join(missing_outputs)}). "
                f"Prerequisites: {prereq_text}. No runner was assigned because the "
                "job was skipped, not queued."
            ),
            next_step=(
                "Inspect ci-mode / gate job outputs in .github/workflows/ci.yml and "
                "ci_plan.py to ensure every gate output is emitted before consumers evaluate."
            ),
            prerequisites=prereqs,
            links=links,
            runner_assigned=False,
        )
    return None


def _diagnose_skipped_job(
    *,
    job_id: str,
    display: str,
    needs: object,
    prereqs: tuple[PrerequisiteState, ...],
    attempt_jobs: Sequence[object],
    links: tuple[DiagnosticLink, ...],
    candidate: CandidateIdentity,
    mode_label: str,
    skip_lint: bool,
) -> RequiredJobDiagnostic:
    matched = _find_attempt_job(job_id, attempt_jobs)
    prereq_text = _format_prereq_states(prereqs)

    if matched is not None and not matched.is_completed:
        api_status = matched.status
        return RequiredJobDiagnostic(
            job_id=job_id,
            display_name=display,
            outcome=api_status,
            cause=SkipCause.QUEUED_OR_IN_PROGRESS,
            summary=(
                f"Required {display} ({job_id}) reported skipped in needs, but the "
                f"run attempt shows status={outcome_kind_wire(api_status)}."
            ),
            next_step=(
                "Inspect the job status in the workflow run; wait for runner "
                "allocation or rerun if the job is stuck queued."
            ),
            prerequisites=prereqs,
            links=links,
            runner_assigned=matched.runner_assigned,
        )

    upstream = _diagnose_skip_from_upstream(
        job_id=job_id,
        display=display,
        prereqs=prereqs,
        links=links,
        prereq_text=prereq_text,
    )
    if upstream is not None:
        return upstream

    gate_or_planner = _diagnose_skip_from_gate_or_planner(
        job_id=job_id,
        display=display,
        needs=needs,
        prereqs=prereqs,
        links=links,
        prereq_text=prereq_text,
        candidate=candidate,
        mode_label=mode_label,
    )
    if gate_or_planner is not None:
        return gate_or_planner

    skipped_prereqs = [p for p in prereqs if p.outcome is JobOutcomeKind.SKIPPED]
    if skipped_prereqs:
        gate_allow = _bool_output(
            _needs_outputs(needs, ci_job_wire(LegacyCiJobId.GATE_BUILD_LINUX_X64)),
            "allow_build_linux_x64",
        )
        expected_lint_raw = _str_output(
            _needs_outputs(needs, ci_job_wire(CiJobId.CI_MODE)),
            "expected_lint_result",
        )
        gate_phrase = (
            " and Gate Linux x64 allowed it (allow_build_linux_x64=true)"
            if gate_allow is True
            else ""
        )
        lint_skipped = any(
            parse_known_job_role(p.job_id) is KnownJobRole.LINT for p in skipped_prereqs
        )
        if lint_skipped and (skip_lint or _is_expected_skipped(expected_lint_raw)):
            ancestor_phrase = (
                f"Lint was intentionally skipped for this attested {candidate.label()}."
            )
        else:
            skipped_names = ", ".join(p.job_id for p in skipped_prereqs)
            ancestor_phrase = (
                f"Upstream ancestor(s) ({skipped_names}) concluded skipped."
            )
        return RequiredJobDiagnostic(
            job_id=job_id,
            display_name=display,
            outcome=JobOutcomeKind.SKIPPED,
            cause=SkipCause.SKIPPED_ANCESTOR_GUARD,
            summary=(
                f"Required {display} validation never started. The planner requested it"
                f"{gate_phrase}. {ancestor_phrase} Prerequisites: {prereq_text}. "
                "No runner was assigned because the job was skipped, not queued. "
                "Likely cause: the consumer lost its explicit status guard (!cancelled()) "
                "over a skipped ancestor, causing GitHub Actions' implicit success() to skip it."
            ),
            next_step=(
                f"Inspect .github/workflows/ci.yml around {job_id}, preserve cancellation "
                "and success of the gate/planner/routing dependencies, and test the "
                f"skipped-lint path. A {display} test rerun will not fix a skipped job."
            ),
            prerequisites=prereqs,
            links=links,
            runner_assigned=False,
        )

    return RequiredJobDiagnostic(
        job_id=job_id,
        display_name=display,
        outcome=JobOutcomeKind.SKIPPED,
        cause=SkipCause.SKIPPED_UNKNOWN,
        summary=(
            f"Required {display} ({job_id}) never started even though prerequisites "
            f"succeeded ({prereq_text}). No runner was assigned because the job was "
            "skipped, not queued."
        ),
        next_step=(
            f"Inspect the `if:` expression on {job_id} in .github/workflows/ci.yml "
            "and the planner outputs from ci-mode. A test rerun will not fix a skipped job."
        ),
        prerequisites=prereqs,
        links=links,
        runner_assigned=False,
    )


def diagnose_required_job(
    *,
    job_id: str,
    needs: object,
    attempt_jobs: Sequence[object],
    run_ctx: RunContext,
    candidate: CandidateIdentity,
    mode_label: str,
    skip_lint: bool,
    secrets: tuple[str, ...] = (),
) -> RequiredJobDiagnostic | None:
    """Return a causal diagnosis for a non-green required job, or None if green."""
    outcome = _needs_outcome(needs, job_id)
    if outcome is JobOutcomeKind.SUCCESS:
        return None
    display = display_name_for_job(job_id)
    prereqs = _collect_prerequisites(job_id, needs, attempt_jobs, run_ctx)
    links = _build_links(
        job_id=job_id, prereqs=prereqs, attempt_jobs=attempt_jobs, run_ctx=run_ctx
    )
    if outcome is JobOutcomeKind.MISSING:
        diag = _diagnose_missing_job(
            job_id=job_id,
            display=display,
            prereqs=prereqs,
            attempt_jobs=attempt_jobs,
            links=links,
        )
    elif outcome is JobOutcomeKind.SKIPPED:
        diag = _diagnose_skipped_job(
            job_id=job_id,
            display=display,
            needs=needs,
            prereqs=prereqs,
            attempt_jobs=attempt_jobs,
            links=links,
            candidate=candidate,
            mode_label=mode_label,
            skip_lint=skip_lint,
        )
    elif outcome in (JobOutcomeKind.CANCELLED, JobOutcomeKind.ABANDONED):
        matched = _find_attempt_job(job_id, attempt_jobs)
        if (
            outcome is JobOutcomeKind.CANCELLED
            and matched is not None
            and matched.runner_capacity_cancelled
        ):
            labels_clause = (
                f" on runner label(s) [{', '.join(matched.labels)}]"
                if matched.labels
                else ""
            )
            diag = RequiredJobDiagnostic(
                job_id=job_id,
                display_name=display,
                outcome=outcome,
                cause=SkipCause.RUNNER_CAPACITY_CANCELLED,
                summary=(
                    f"Required {display} ({job_id}) was cancelled before a runner was "
                    f"assigned{labels_clause} (zero steps executed; execution unproven; "
                    "runner capacity does not waive required coverage)."
                ),
                next_step=_runner_capacity_guidance(matched.labels, run_ctx),
                prerequisites=prereqs,
                links=links,
                runner_assigned=False,
            )
        else:
            diag = RequiredJobDiagnostic(
                job_id=job_id,
                display_name=display,
                outcome=outcome,
                cause=SkipCause.CONCLUDED_CANCELLED,
                summary=(
                    f"Required {display} ({job_id}) concluded {outcome_kind_wire(outcome)} "
                    "(execution unproven; runner capacity does not waive required coverage)."
                ),
                next_step="Check whether an earlier job failure triggered cancellation; otherwise rerun the lane.",
                prerequisites=prereqs,
                links=links,
                runner_assigned=(
                    matched.runner_assigned if matched is not None else None
                ),
            )
    elif outcome in _PRIMARY_FAILURE_OUTCOMES:
        diag = RequiredJobDiagnostic(
            job_id=job_id,
            display_name=display,
            outcome=outcome,
            cause=SkipCause.CONCLUDED_FAILURE,
            summary=(
                f"Required {display} ({job_id}) concluded {outcome_kind_wire(outcome)} "
                f"on {candidate.label()}."
            ),
            next_step="Inspect the failed step and job log linked below.",
            prerequisites=prereqs,
            links=links,
            runner_assigned=(
                matched.runner_assigned
                if (matched := _find_attempt_job(job_id, attempt_jobs)) is not None
                else None
            ),
        )
    else:
        diag = RequiredJobDiagnostic(
            job_id=job_id,
            display_name=display,
            outcome=outcome,
            cause=SkipCause.CONCLUDED_OTHER,
            summary=(
                f"Required {display} ({job_id}) ended in unexpected state "
                f"{outcome_kind_wire(outcome)}."
            ),
            next_step=f"Inspect {job_id} in the workflow attempt.",
            prerequisites=prereqs,
            links=links,
            runner_assigned=(
                matched.runner_assigned
                if (matched := _find_attempt_job(job_id, attempt_jobs)) is not None
                else None
            ),
        )
    if not secrets:
        return diag
    return RequiredJobDiagnostic(
        job_id=diag.job_id,
        display_name=diag.display_name,
        outcome=diag.outcome,
        cause=diag.cause,
        summary=sanitize_diagnostic_text(diag.summary, secrets=secrets),
        next_step=sanitize_diagnostic_text(diag.next_step, secrets=secrets),
        prerequisites=diag.prerequisites,
        links=diag.links,
        runner_assigned=diag.runner_assigned,
    )


@dataclass(frozen=True, order=True)
class FailureSortKey:
    """Chronological ordering key placing the first causal failure first."""

    completed_at: str
    started_at: str
    name: str


def _sort_key_for_failure(record: FailedJobRecord) -> FailureSortKey:
    completed = record.completed_at or "9999-99-99T99:99:99Z"
    started = record.started_at or "9999-99-99T99:99:99Z"
    return FailureSortKey(completed_at=completed, started_at=started, name=record.name)


def _record_from_attempt_job(
    job: _AttemptJob,
    *,
    run_ctx: RunContext,
    outcome: JobOutcomeKind,
    is_unfinished: bool,
) -> FailedJobRecord:
    return FailedJobRecord(
        name=job.name,
        job_id=job.name,
        outcome=outcome,
        completed_at=job.completed_at,
        started_at=job.started_at,
        step_name=job.failed_step,
        url=_url_from_job(job, run_ctx),
        is_unfinished=is_unfinished,
    )


def _append_needs_only_failures(
    *,
    needs: object,
    attempt_jobs: Sequence[object],
    run_ctx: RunContext,
    primary: list[FailedJobRecord],
    seen_names: set[str],
) -> None:
    for entry in _parse_needs_items(needs):
        job_id = entry.job_id
        outcome = entry.result
        if outcome not in _PRIMARY_FAILURE_OUTCOMES:
            continue
        display = display_name_for_job(job_id)
        if job_id in seen_names or display in seen_names:
            continue
        primary.append(
            FailedJobRecord(
                name=display,
                job_id=job_id,
                outcome=outcome,
                completed_at="",
                started_at="",
                step_name="",
                url=resolve_job_url(job_id, attempt_jobs, run_ctx),
                is_unfinished=False,
            )
        )
        seen_names.add(display)


def _classify_attempt_job(
    raw_job: object,
    *,
    run_ctx: RunContext,
    exempt_prefixes: tuple[str, ...],
    unordered_prefixes: tuple[str, ...],
    supersedable_jobs: frozenset[str],
    primary: list[FailedJobRecord],
    seen_names: set[str],
    cancelled_siblings: list[str],
    cancel_sentinels: list[str],
) -> None:
    job = _parse_attempt_job(raw_job)
    if job is None:
        return
    name = job.name
    if _is_cancel_sentinel_name(name):
        if job.conclusion is JobOutcomeKind.SUCCESS:
            cancel_sentinels.append(name)
        return
    if name.startswith(exempt_prefixes):
        return
    if not job.is_completed:
        if name.startswith(unordered_prefixes):
            return
        primary.append(
            _record_from_attempt_job(
                job, run_ctx=run_ctx, outcome=job.status, is_unfinished=True
            )
        )
        seen_names.add(name)
        return
    conclusion = job.conclusion
    if conclusion in (JobOutcomeKind.SUCCESS, JobOutcomeKind.SKIPPED):
        return
    if conclusion is JobOutcomeKind.CANCELLED:
        if name not in supersedable_jobs:
            cancelled_siblings.append(name)
        return
    primary.append(
        _record_from_attempt_job(
            job, run_ctx=run_ctx, outcome=conclusion, is_unfinished=False
        )
    )
    seen_names.add(name)


def analyze_cancellation(
    *,
    needs: object,
    attempt_jobs: Sequence[object],
    run_ctx: RunContext,
    exempt_prefixes: tuple[str, ...],
    unordered_prefixes: tuple[str, ...],
    supersedable_jobs: frozenset[str],
) -> CancellationAnalysis:
    """Identify the first causal failure and separate cancelled siblings (#5448)."""
    primary: list[FailedJobRecord] = []
    seen_names: set[str] = set()
    cancelled_siblings: list[str] = []
    cancel_sentinels: list[str] = []

    for raw_job in attempt_jobs:
        _classify_attempt_job(
            raw_job,
            run_ctx=run_ctx,
            exempt_prefixes=exempt_prefixes,
            unordered_prefixes=unordered_prefixes,
            supersedable_jobs=supersedable_jobs,
            primary=primary,
            seen_names=seen_names,
            cancelled_siblings=cancelled_siblings,
            cancel_sentinels=cancel_sentinels,
        )

    _append_needs_only_failures(
        needs=needs,
        attempt_jobs=attempt_jobs,
        run_ctx=run_ctx,
        primary=primary,
        seen_names=seen_names,
    )
    primary.sort(key=_sort_key_for_failure)
    return CancellationAnalysis(
        primary_failures=tuple(primary),
        cancelled_siblings=tuple(sorted(set(cancelled_siblings))),
        cancel_sentinels=tuple(sorted(set(cancel_sentinels))),
    )


def _append_policy_and_capacity_sections(
    lines: list[str],
    *,
    policy_failures: Sequence[str],
    runner_capacity_cancellations: Sequence[RunnerCapacityCancellation],
) -> None:
    if policy_failures:
        lines.append("### Policy failures")
        lines.append("")
        for item in policy_failures:
            lines.append(f"- {item}")
        lines.append("")
    if runner_capacity_cancellations:
        lines.append("### Runner-capacity cancellations (fail-closed)")
        lines.append("")
        for cap in runner_capacity_cancellations:
            labels_text = (
                f" (`{', '.join(cap.runner_labels)}`)" if cap.runner_labels else ""
            )
            link_text = f" ([Job]({cap.url}))" if cap.url else ""
            lines.append(
                f"- **`{cap.job}`**{labels_text}: cancelled before runner assignment "
                f"(zero steps executed; `{skip_cause_wire(SkipCause.RUNNER_CAPACITY_CANCELLED)}`). "
                f"{cap.guidance}{link_text}"
            )
        lines.append("")


def _append_diagnostics_and_reasons_sections(
    lines: list[str],
    *,
    divergences: Sequence[str],
    required_diagnostics: Sequence[RequiredJobDiagnostic],
    failure_reasons: Sequence[ReasonPair],
) -> None:
    if divergences:
        lines.append("### Planner / contract divergences")
        lines.append("")
        for item in divergences:
            lines.append(f"- {item}")
        lines.append("")
    if required_diagnostics:
        lines.append("### Required job diagnostics")
        lines.append("")
        for diag in required_diagnostics:
            links_md = " · ".join(f"[{link.label}]({link.url})" for link in diag.links)
            link_suffix = f" ({links_md})" if links_md else ""
            lines.append(
                f"- **`{diag.job_id}` (`{outcome_kind_wire(diag.outcome)}`)**: "
                f"{diag.summary} **Next:** {diag.next_step}{link_suffix}"
            )
        lines.append("")
    if failure_reasons:
        lines.append("| Job | Cause |")
        lines.append("| --- | --- |")
        for pair in failure_reasons:
            safe_reason = pair.detail.replace("|", "/")
            lines.append(f"| {pair.job} | {safe_reason} |")
        lines.append("")


def render_step_summary_markdown(
    *,
    candidate: CandidateIdentity,
    run_ctx: RunContext,
    required_diagnostics: Sequence[RequiredJobDiagnostic],
    failure_reasons: Sequence[ReasonPair],
    divergences: Sequence[str],
    cancellation_note: str = "",
    runner_capacity_cancellations: Sequence[RunnerCapacityCancellation] = (),
    policy_failures: Sequence[str] = (),
    secrets: tuple[str, ...] = (),
) -> str:
    """Build a concise, first-screen Markdown diagnosis for GITHUB_STEP_SUMMARY."""
    has_content = any(
        (
            required_diagnostics,
            failure_reasons,
            divergences,
            cancellation_note,
            runner_capacity_cancellations,
            policy_failures,
        )
    )
    if not has_content:
        return ""
    lines: list[str] = ["## Why CI failed", ""]
    attempt_url = run_ctx.attempt_url()
    candidate_line = (
        f"- **Candidate:** `{candidate.label()}` "
        f"(`{candidate_kind_wire(candidate.kind)}`)"
    )
    if attempt_url:
        candidate_line += f" · [Run attempt]({attempt_url})"
    lines.append(candidate_line)
    if cancellation_note:
        lines.append(f"- **Cancellation:** {cancellation_note}")
    lines.append("")

    _append_policy_and_capacity_sections(
        lines,
        policy_failures=policy_failures,
        runner_capacity_cancellations=runner_capacity_cancellations,
    )
    _append_diagnostics_and_reasons_sections(
        lines,
        divergences=divergences,
        required_diagnostics=required_diagnostics,
        failure_reasons=failure_reasons,
    )

    text = "\n".join(lines) + "\n"
    return sanitize_diagnostic_text(text, secrets=secrets)


def cancellation_context_note(analysis: CancellationAnalysis) -> str:
    """Summarize downstream cancelled siblings without blaming them as root causes."""
    if not analysis.has_primary_failure or not analysis.cancelled_siblings:
        return ""
    first = analysis.first_cause
    first_name = first.name if first is not None else "an upstream job"
    siblings_shown = ", ".join(analysis.cancelled_siblings[:6])
    more = (
        f" and {len(analysis.cancelled_siblings) - 6} more"
        if len(analysis.cancelled_siblings) > 6
        else ""
    )
    sentinel = (
        f" via {', '.join(analysis.cancel_sentinels)}"
        if analysis.cancel_sentinels
        else ""
    )
    return (
        f"First causal failure was {first_name!r}; cancelled sibling job(s) "
        f"({siblings_shown}{more}) followed cancellation{sentinel} and are not root causes."
    )


def format_primary_audit_lines(analysis: CancellationAnalysis) -> list[str]:
    """Format primary failing/unfinished jobs in earliest-first order."""
    lines: list[str] = []
    for rec in analysis.primary_failures:
        outcome = outcome_kind_wire(rec.outcome)
        if rec.is_unfinished:
            lines.append(f"job {rec.name!r} has not completed ({outcome})")
        else:
            lines.append(f"job {rec.name!r} concluded {outcome}")
    return lines


def pick_replacement_url(
    runs: Sequence[object], *, current_id: int, event_name: str, head_sha: str
) -> str:
    """Select the newest matching replacement workflow run URL for supersession."""
    fallback_url = ""
    for raw_run in runs:
        run = _parse_workflow_run(raw_run)
        if run is None or run.run_id <= current_id:
            continue
        if event_name and run.event != event_name:
            continue
        if head_sha and run.head_sha == head_sha:
            return run.html_url
        if not fallback_url:
            fallback_url = run.html_url
    return fallback_url


_REQ_JOB_FAILURE_RE = re.compile(r"^([A-Za-z_][A-Za-z0-9_-]*): (missing|skipped)$")
_REQ_JOB_CANCELLED_RE = re.compile(r"^([A-Za-z_][A-Za-z0-9_-]*): cancelled\b")


@dataclass(frozen=True)
class EnrichedRequiredFailures:
    """Failure lines enriched with required-job causal diagnostics."""

    lines: list[str]
    diagnostics: list[RequiredJobDiagnostic]


def enrich_required_job_failures(
    *,
    failures: Sequence[str],
    required_job_ids: Sequence[str],
    mode_label: str,
    skip_lint: bool,
    needs: object,
    attempt_jobs: Sequence[object],
    run_ctx: RunContext,
    candidate: CandidateIdentity,
    secrets: tuple[str, ...] = (),
) -> EnrichedRequiredFailures:
    """Replace bare `<job>: skipped|missing` lines with causal diagnostics (#5446)."""
    diagnostics: list[RequiredJobDiagnostic] = []
    diag_by_job: dict[str, RequiredJobDiagnostic] = {}
    for job_id in required_job_ids:
        diag = diagnose_required_job(
            job_id=job_id,
            needs=needs,
            attempt_jobs=attempt_jobs,
            run_ctx=run_ctx,
            candidate=candidate,
            mode_label=mode_label,
            skip_lint=skip_lint,
            secrets=secrets,
        )
        if diag is not None:
            diagnostics.append(diag)
            diag_by_job[job_id] = diag
    enriched: list[str] = []
    for line in failures:
        match = _REQ_JOB_FAILURE_RE.match(line)
        cancel_match = _REQ_JOB_CANCELLED_RE.match(line)
        if match and match.group(1) in diag_by_job:
            enriched.append(diag_by_job[match.group(1)].format_error_line())
        elif (
            cancel_match
            and cancel_match.group(1) in diag_by_job
            and diag_by_job[cancel_match.group(1)].cause
            is SkipCause.RUNNER_CAPACITY_CANCELLED
        ):
            enriched.append(diag_by_job[cancel_match.group(1)].format_error_line())
        else:
            enriched.append(sanitize_diagnostic_text(line, secrets=secrets))
    return EnrichedRequiredFailures(lines=enriched, diagnostics=diagnostics)


def build_candidate_identity(
    *,
    event_name: str,
    expected_sha: str,
    selected_sha: str,
    github_ref: str,
    event_fields: object,
) -> CandidateIdentity:
    """Build explicit PR-head vs merge-group-tree candidate identity."""
    pr_number: int | None = None
    if isinstance(event_fields, Mapping):
        raw_num = cast(Mapping[str, object], event_fields).get("number")
        if isinstance(raw_num, int) and not isinstance(raw_num, bool):
            pr_number = raw_num
    return CandidateIdentity(
        kind=parse_candidate_kind(event_name),
        expected_sha=expected_sha,
        selected_sha=selected_sha,
        pr_number=pr_number,
        ref=github_ref,
    )


JobOutcomeWire = NewType("JobOutcomeWire", str)
CandidateKindWire = NewType("CandidateKindWire", str)


class FirstCauseJson(TypedDict):
    """Typed JSON serialization of one primary failed job record."""

    job: str
    outcome: JobOutcomeWire
    step: str
    url: str


def format_first_cause_json(
    first_cause: FailedJobRecord | None,
) -> FirstCauseJson | None:
    if first_cause is None:
        return None
    payload: FirstCauseJson = {
        "job": first_cause.name,
        "outcome": JobOutcomeWire(outcome_kind_wire(first_cause.outcome)),
        "step": first_cause.step_name,
        "url": first_cause.url,
    }
    return payload


@dataclass(frozen=True)
class PrSnapshot:
    """Live PR head SHA and label names extracted from a PR payload."""

    head_sha: str | None = None
    labels: list[str] | None = None


# stringly: edge
def extract_pr_head_and_labels(current_event_fields: object) -> PrSnapshot:
    """Read live PR head SHA and label names from an optional PR payload."""
    if not isinstance(current_event_fields, Mapping):
        return PrSnapshot()
    pr_obj = cast(Mapping[str, object], current_event_fields).get("pull_request")
    if not isinstance(pr_obj, Mapping):
        return PrSnapshot()
    pr_map = cast(Mapping[str, object], pr_obj)
    head = pr_map.get("head")
    raw_sha = (
        cast(Mapping[str, object], head).get("sha")
        if isinstance(head, Mapping)
        else None
    )
    head_sha = raw_sha if isinstance(raw_sha, str) else None
    raw_labels = pr_map.get("labels")
    labels: list[str] | None = None
    if isinstance(raw_labels, list):
        extracted: list[str] = []
        for item in cast(list[object], raw_labels):
            if isinstance(item, Mapping):
                name = cast(Mapping[str, object], item).get("name")
                if isinstance(name, str):
                    extracted.append(name)
        labels = extracted
    return PrSnapshot(head_sha=head_sha, labels=labels)
