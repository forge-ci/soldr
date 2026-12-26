#!/usr/bin/env python3
"""Require the selected CI tier on one candidate before a PR may merge."""

from __future__ import annotations

import argparse
import hashlib
import json
import re
import runpy
import sys
import time
import urllib.request
from dataclasses import dataclass
from enum import Enum
from pathlib import Path
from typing import Any, TypedDict

STDLIB_PYTHON_FLOOR = (3, 10)
if sys.version_info < STDLIB_PYTHON_FLOOR:  # pragma: no cover - old runner image
    sys.exit(
        f"ci_summary.py needs Python >= "
        f"{'.'.join(map(str, STDLIB_PYTHON_FLOOR))}, got {sys.version.split()[0]}"
    )

# Resolve the adapter from the same reviewed checkout as this policy.
sys.path.insert(0, str(Path(__file__).resolve().parents[2] / "src"))
from soldr import _env  # noqa: E402  # pylint: disable=wrong-import-position
from soldr._env import EnvKey  # noqa: E402  # pylint: disable=wrong-import-position

COVERAGE = runpy.run_path(str(Path(__file__).with_name("ci_full_coverage.py")))
SELECTOR = runpy.run_path(str(Path(__file__).with_name("ci_mode.py")))
REASONS = runpy.run_path(str(Path(__file__).with_name("ci_failure_reasons.py")))
SCHEMA = "fleet-ci-summary/v1"

# Shared wall-clock budget for forge-quick runners (soldr#4545, forge-ci/ci.yml#724):
# keep the entire summary job comfortably inside the quick fleet's 120 s watchdog
# with headroom for checkout, step summary emission, and best-effort artifact purge.
SUMMARY_DEADLINE_SECONDS = 90.0
CLEANUP_HEADROOM_SECONDS = 10.0
HTTP_TIMEOUT_SECONDS = 15.0
SETTLE_MAX_ATTEMPTS = 8
SETTLE_SLEEP_SECONDS = 10.0
_ACTIVE_DEADLINE: float | None = None


def _remaining_seconds(deadline: float | None) -> float | None:
    effective = _ACTIVE_DEADLINE if deadline is None else deadline
    if effective is None:
        return None
    return max(0.0, effective - time.monotonic())


def _request_timeout(
    deadline: float | None = None, *, default: float = HTTP_TIMEOUT_SECONDS
) -> float:
    remaining = _remaining_seconds(deadline)
    if remaining is None:
        return default
    if remaining <= 0.5:
        raise TimeoutError("CI summary shared wall-clock deadline exhausted")
    return min(default, remaining)


@dataclass(frozen=True)
class JsonDocument:
    """A parsed JSON object whose schema the consumers validate field by field."""

    fields: dict

    def get(self, key: str, default: Any = None) -> Any:
        return self.fields.get(key, default)


class ExpectedBuildResult(Enum):
    """Expected conclusion for `build-linux-x64` under the active CI plan."""

    SUCCESS = "success"
    SKIPPED = "skipped"


# stringly: edge
def _is_path_scoped_minimal(mode: str, event_name: str) -> bool:
    return mode == "minimal" and event_name in ("pull_request", "merge_group")


# stringly: edge
def _parse_run_build_linux_x64(needs: JsonDocument) -> bool:
    """Read ci-mode's `run_build_linux_x64` output from `needs`; fail closed."""
    selector = needs.get("ci-mode")
    if not isinstance(selector, dict):
        return True
    outputs = selector.get("outputs")
    if not isinstance(outputs, dict):
        return True
    raw = outputs.get("run_build_linux_x64")
    if isinstance(raw, str) and raw.strip().lower() == "false":
        return False
    return True


# stringly: edge
def _expected_build_wire(value: ExpectedBuildResult) -> str:
    return value.value


# stringly: edge
def _unexpected_skipped_build_failure(
    needs: JsonDocument, *, skip_build: bool
) -> list[str]:
    if not skip_build:
        return []
    failures: list[str] = []
    for job_name in (_HOST_JOB_SERIAL, _HOST_JOB_MQ):
        entry = needs.get(job_name)
        if not isinstance(entry, dict):
            continue
        state = entry.get("result")
        if state not in ("skipped", "success"):
            failures.append(f"{job_name}: {state or 'missing'}")
    return failures


def expected_build_linux_x64(
    *,
    mode: str,
    event_name: str,
    docs_only: bool,
    run_build_linux_x64: bool = True,
) -> ExpectedBuildResult:
    """Return whether `build-linux-x64` is expected to succeed or be skipped."""
    if _is_path_scoped_minimal(mode, event_name) and (
        docs_only or not run_build_linux_x64
    ):
        return ExpectedBuildResult.SKIPPED
    return ExpectedBuildResult.SUCCESS


class Selection(TypedDict):
    """The resolved mode and identity supplied by the workflow."""

    mode: str
    docs_only: bool
    event_name: str
    author_permission: str
    expected_sha: str
    selected_sha: str
    trusted: bool
    skip_lint: bool
    run_build_linux_x64: bool


class SummaryEventKind(Enum):
    PULL_REQUEST = "pull_request"
    PUSH = "push"
    MERGE_GROUP = "merge_group"
    SCHEDULE = "schedule"
    WORKFLOW_DISPATCH = "workflow_dispatch"
    OTHER = "other"


class SummaryModeKind(Enum):
    MINIMAL = "minimal"
    TEST = "test"
    FULL = "full"
    OTHER = "other"


# stringly: edge
def _parse_event_kind(raw: str) -> SummaryEventKind:
    for member in SummaryEventKind:
        if member is not SummaryEventKind.OTHER and member.value == raw:
            return member
    return SummaryEventKind.OTHER


# stringly: edge
def _parse_mode_kind(raw: str) -> SummaryModeKind:
    for member in SummaryModeKind:
        if member is not SummaryModeKind.OTHER and member.value == raw:
            return member
    return SummaryModeKind.OTHER


_HOST_JOB_SERIAL = "build-linux-x64"
_HOST_JOB_MQ = "build-linux-x64-mq"


def _resolve_lint_and_build(
    minimal_jobs: set[str],
    docs_jobs: set[str],
    *,
    skip_lint: bool,
    event_kind: SummaryEventKind,
    mode_kind: SummaryModeKind,
) -> set[str]:
    lint_and_build = (
        (minimal_jobs - {"lint"}) | docs_jobs if skip_lint else minimal_jobs
    )
    if (
        event_kind is SummaryEventKind.MERGE_GROUP
        and mode_kind is SummaryModeKind.MINIMAL
        and _HOST_JOB_SERIAL in lint_and_build
    ):
        lint_and_build = (lint_and_build - {_HOST_JOB_SERIAL}) | {_HOST_JOB_MQ}
    return lint_and_build


def required_jobs(
    adapter: JsonDocument,
    full: JsonDocument,
    mode: str,
    docs_only: bool,
    skip_lint: bool = False,
    skip_build_linux_x64: bool = False,
    *,
    event_name: str = "",
) -> set[str]:
    """Adapters declare a meaningful minimal gate and nonempty test expansion.

    `skip_lint` is ci-mode's GATE-010 output: the head is trusted AND every gate
    mapped to the Lint job carries a stamp-valid `Ci-Attestation:` trailer. Only
    then does the workflow skip `lint` and run the `lint-docs` stand-in, so only
    then may the summary require `docs_jobs` instead of `minimal_jobs`. Using
    `trusted` here required `lint-docs` from PRs where Lint actually ran, which
    the workflow never starts (red summary on a green PR).

    soldr#5442: `ci-mode` computes `docs_only` directly via `ci_plan.py`
    (so `path-selection` is no longer a required policy prerequisite), and
    minimal `merge_group` runs execute `build-linux-x64-mq` in parallel with
    `lint` instead of waiting on `build-linux-x64`.
    """
    groups = {}
    for name in ("minimal_jobs", "docs_jobs", "test_jobs"):
        groups[name] = COVERAGE["required_jobs"](
            COVERAGE["JsonDocument"](
                {
                    "schema_version": adapter.get("schema_version"),
                    "required_jobs": adapter.get(name),
                    "targets": [],
                }
            )
        )
    policy_jobs = {"ci-mode", "path-selection", "full-coverage"}
    if any(group & policy_jobs for group in groups.values()):
        raise ValueError("tier jobs cannot name policy prerequisites")
    if not groups["test_jobs"] - groups["minimal_jobs"]:
        raise ValueError("test tier must add jobs beyond minimal")
    jobs = {"ci-mode"}
    event_kind = _parse_event_kind(event_name)
    mode_kind = _parse_mode_kind(mode)
    lint_and_build = _resolve_lint_and_build(
        groups["minimal_jobs"],
        groups["docs_jobs"],
        skip_lint=skip_lint,
        event_kind=event_kind,
        mode_kind=mode_kind,
    )
    if mode_kind is SummaryModeKind.MINIMAL:
        if docs_only:
            return jobs | groups["docs_jobs"]
        if skip_build_linux_x64:
            lint_and_build = lint_and_build - {_HOST_JOB_SERIAL, _HOST_JOB_MQ}
        return jobs | lint_and_build
    if mode_kind is SummaryModeKind.TEST:
        return jobs | lint_and_build | groups["test_jobs"]
    if mode_kind is SummaryModeKind.FULL:
        return (
            jobs
            | lint_and_build
            | groups["test_jobs"]
            | COVERAGE["required_jobs"](
                COVERAGE["JsonDocument"](full.fields), skip_lint=skip_lint
            )
            | {"full-coverage"}
        )
    raise ValueError("missing or unknown CI mode")


def summary_failures(
    adapter: JsonDocument,
    full: JsonDocument,
    needs: JsonDocument,
    *,
    mode: str,
    docs_only: bool,
    event_name: str,
    author_permission: str,
    expected_sha: str,
    selected_sha: str,
    trusted: bool = False,
    skip_lint: bool = False,
    run_build_linux_x64: bool = True,
) -> list[str]:
    failures = []
    if event_name not in (
        "pull_request",
        "push",
        "workflow_dispatch",
        "merge_group",
        "schedule",
    ):
        failures.append("missing or unsupported event")
    if (
        event_name == "pull_request"
        and author_permission not in ("write", "maintain", "admin")
        and mode != "full"
    ):
        failures.append("external or unresolved author requires full CI")
    if event_name == "workflow_dispatch" and mode != "full":
        failures.append("candidate dispatch requires full CI")
    if event_name == "schedule" and mode != "full":
        failures.append("nightly schedule requires full CI")
    if event_name == "push" and mode != "test":
        # Linux-only post-merge tier; the hosted matrix is nightly/dispatch.
        failures.append("push to main requires the test tier")
    if event_name == "merge_group" and mode not in ("minimal", "full"):
        failures.append("merge queue requires the linux host lane or full CI")
    # A trusted merge_group entry is ci-mode's merge-queue credit
    # (forge-ci/ci.yml#538): the queue tree equals an attested PR head tree.
    # Only writers can enqueue, and the event carries no PR author, so its
    # permission is always "unknown" there and is not consulted.
    trusted_queue = event_name == "merge_group" and mode == "minimal"
    trusted_pr = (
        event_name == "pull_request"
        and mode == "minimal"
        and author_permission in ("write", "maintain", "admin")
    )
    if trusted and not (trusted_pr or trusted_queue):
        failures.append("attested skip is limited to a writer's minimal PR")
    # This bit comes from reviewed ci-mode's attestation verifier. It is not
    # evidence furnished by a PR artifact, and never replaces test/full cells.
    build_expected = expected_build_linux_x64(
        mode=mode,
        event_name=event_name,
        docs_only=docs_only,
        run_build_linux_x64=run_build_linux_x64,
    )
    skip_build = build_expected is ExpectedBuildResult.SKIPPED
    jobs = required_jobs(
        adapter,
        full,
        mode,
        docs_only,
        skip_lint,
        skip_build_linux_x64=skip_build,
        event_name=event_name,
    )
    if "python-tests" in needs.fields:
        jobs.add("python-tests")
    failures += COVERAGE["coverage_failures"](
        COVERAGE["JsonDocument"](
            {"schema_version": 1, "required_jobs": sorted(jobs), "targets": []}
        ),
        COVERAGE["JsonDocument"](needs.fields),
        expected_sha=expected_sha,
        selected_sha=selected_sha,
    )
    failures += _unexpected_skipped_build_failure(needs, skip_build=skip_build)
    if mode == "full":
        # Retain the canonical refusal of build-only/blocked execution cells.
        failures += COVERAGE["coverage_failures"](
            COVERAGE["JsonDocument"](full.fields),
            COVERAGE["JsonDocument"](needs.fields),
            expected_sha=expected_sha,
            selected_sha=selected_sha,
            skip_lint=skip_lint,
        )
    return sorted(set(failures))


# Jobs that legitimately run after (or alongside) the summary: the summary is
# their prerequisite, or they exist only to cancel an already-failing run.
_AUDIT_EXEMPT_PREFIXES = ("CI summary", "Cancel run (", "End-of-queue cache janitor")
# CI Pre must never be waited on (tests/test_ci_pre_workflow.py), so it may
# still be running; once it has finished, its conclusion is audited like any.
_AUDIT_UNORDERED_PREFIXES = ("CI Pre",)
_AUDIT_OK = ("success", "skipped")
# GitHub keeps one *pending* job per concurrency group: a newer run's
# `cache-janitor` sweep replaces this one (cancel-in-progress: false only
# protects a running sweep). It validates nothing, so supersession is allowed.
_AUDIT_SUPERSEDABLE = {"CI Pre / Cache janitor": "cancelled"}


def starved_nightly_probe(job: dict, event_name: str) -> bool:
    """Only an explicitly unassigned, unexecuted nightly probe is infrastructure.

    Missing API fields are not evidence. A started or failed macOS job must
    retain the ordinary failure verdict; PR and queue gates never relax.
    """
    return (
        event_name == "schedule"
        and job.get("name") == "reld live fetch (macos arm64)"
        and job.get("status") == "completed"
        and job.get("conclusion") == "cancelled"
        and "runner_name" in job
        and job["runner_name"] in (None, "")
        and job.get("runner_id") == 0
        and job.get("steps") == []
    )


def run_attempt_failures(jobs: list[dict]) -> list[str]:
    """Fail on any job of this run attempt that did not succeed (obs gate_jobs).

    ``needs`` only reflects declared prerequisites; this audit lists every job
    GitHub recorded for the attempt -- reusable-workflow children included --
    so a failed or cancelled job cannot hide behind one aggregating context.
    """
    if not jobs:
        return ["run attempt job list is empty"]
    failures = []
    for job in jobs:
        name = str(job.get("name", ""))
        if name.startswith(_AUDIT_EXEMPT_PREFIXES):
            continue
        if job.get("status") != "completed":
            if name.startswith(_AUDIT_UNORDERED_PREFIXES):
                continue
            failures.append(f"job {name!r} has not completed ({job.get('status')})")
        elif job.get("conclusion") not in _AUDIT_OK and (
            _AUDIT_SUPERSEDABLE.get(name) != job.get("conclusion")
        ):
            failures.append(f"job {name!r} concluded {job.get('conclusion')}")
    return failures


_AUDIT_FAILED = re.compile(r"^job '(.+)' concluded failure$")


def explain_audit_failures(audit: list[str], jobs: list[dict]) -> list[str]:
    """Append each failed job's cause (ci_failure_reasons.py) to its audit line.

    Diagnostic only: the same number of failures is returned, so the verdict
    cannot change, and a missing explanation leaves the line as it was.
    """
    failed = {m.group(1) for line in audit if (m := _AUDIT_FAILED.match(line))}
    if not failed:
        return audit
    try:
        explanations = REASONS["explain"](
            jobs,
            _env.get(EnvKey.GITHUB_REPOSITORY, ""),
            _env.get(EnvKey.GITHUB_TOKEN, ""),
            failed=failed,
        )
    except Exception as error:  # never let diagnosis change the verdict
        print(f"::warning::CI summary: could not explain failed jobs: {error}")
        return audit
    reasons = {item.job: item.reason for item in explanations}
    write_step_summary(reasons)
    explained = []
    for line in audit:
        m = _AUDIT_FAILED.match(line)
        reason = reasons.get(m.group(1)) if m else None
        explained.append(f"{line} -- {reason}" if reason else line)
    return explained


def write_step_summary(reasons: dict[str, str]) -> None:
    path = _env.get(EnvKey.GITHUB_STEP_SUMMARY)
    if not path or not reasons:
        return
    rows = "".join(
        f"| {name} | {reason.replace('|', '/')} |\n" for name, reason in reasons.items()
    )
    with open(path, "a", encoding="utf-8") as handle:
        handle.write(f"## Why CI failed\n\n| Job | Cause |\n| --- | --- |\n{rows}\n")


def list_run_attempt_jobs(repository: str, run_id: str, attempt: str, token: str):
    """Every job of one run attempt, following pagination."""
    jobs: list[dict] = []
    page = 1
    while True:
        timeout = _request_timeout()
        request = urllib.request.Request(
            f"https://api.github.com/repos/{repository}/actions/runs/{run_id}"
            f"/attempts/{attempt}/jobs?per_page=100&page={page}",
            headers={
                "Accept": "application/vnd.github+json",
                "Authorization": f"Bearer {token}",
                "X-GitHub-Api-Version": "2022-11-28",
            },
        )
        with urllib.request.urlopen(request, timeout=timeout) as response:
            body = json.loads(response.read().decode("utf-8"))
        batch = body.get("jobs", [])
        jobs += batch
        # total_count can lag the job records. Never let a stale count hide
        # a full page's successor (and a failed job on that page).
        if not batch or (
            len(batch) < 100 and len(jobs) >= int(body.get("total_count", 0))
        ):
            return jobs
        page += 1


def settled_run_attempt_jobs(
    repository: str,
    run_id: str,
    attempt: str,
    token: str,
    *,
    deadline: float | None = None,
):
    """Refresh stale job states before auditing; CI Pre is never waited on.

    Empty lists and unfinished jobs get bounded retries within the shared
    deadline (leaving cleanup headroom for forge-quick's 120 s watchdog).
    Exhaustion returns the last snapshot for the normal fail-closed audit;
    an unfinished job never becomes a successful job.
    """
    global _ACTIVE_DEADLINE
    prev_deadline = _ACTIVE_DEADLINE
    if deadline is not None:
        _ACTIVE_DEADLINE = deadline
    try:
        for number in range(1, SETTLE_MAX_ATTEMPTS + 1):
            jobs = list_run_attempt_jobs(repository, run_id, attempt, token)
            pending = [
                str(job.get("name", ""))
                for job in jobs
                if job.get("status") != "completed"
                and not str(job.get("name", "")).startswith(
                    _AUDIT_EXEMPT_PREFIXES + _AUDIT_UNORDERED_PREFIXES
                )
            ]
            print(
                f"Run attempt jobs: attempt {number}/{SETTLE_MAX_ATTEMPTS}; "
                f"unfinished jobs: {pending}",
                flush=True,
            )
            if (jobs and not pending) or number == SETTLE_MAX_ATTEMPTS:
                return jobs
            remaining = _remaining_seconds(deadline)
            if remaining is not None:
                sleep_budget = remaining - CLEANUP_HEADROOM_SECONDS
                if sleep_budget <= 0.0:
                    print(
                        "Run attempt jobs: shared deadline headroom reached; "
                        "stopping retries and failing closed on current snapshot",
                        flush=True,
                    )
                    return jobs
                time.sleep(min(SETTLE_SLEEP_SECONDS, sleep_budget))
            else:
                time.sleep(SETTLE_SLEEP_SECONDS)
        raise AssertionError("unreachable job listing attempt")
    finally:
        _ACTIVE_DEADLINE = prev_deadline


def current_selection_failures(
    event: dict | None,
    *,
    mode: str,
    selected_sha: str,
    permission: str,
    aliases: Any,
) -> list[str]:
    """A rerun may exceed today's requested tier, but cannot undercut it."""
    if event is None:
        return ["current PR metadata is unavailable"]
    try:
        selection = SELECTOR["select_mode"](
            "pull_request",
            event,
            "",
            author_permission=permission,
            label_aliases=aliases,
        )
    except (ValueError, TypeError, KeyError):
        return ["current PR selection is invalid"]
    current_mode, current_sha = selection.mode, selection.checkout_sha
    failures = []
    if selected_sha.lower() != current_sha:
        failures.append("selected candidate is not the current PR head")
    ranks = {"minimal": 0, "test": 1, "full": 2}
    if ranks.get(mode, -1) < ranks[current_mode]:
        failures.append(f"current PR requires {current_mode} CI; cached mode is {mode}")
    return failures


def force_cancel_run(repository: str, run_id: str, token: str) -> None:
    """Ask GitHub to cancel this run, including its `always()` jobs."""
    timeout = _request_timeout()
    request = urllib.request.Request(
        f"https://api.github.com/repos/{repository}/actions/runs/{run_id}/force-cancel",
        method="POST",
        headers={
            "Accept": "application/vnd.github+json",
            "Authorization": f"Bearer {token}",
            "X-GitHub-Api-Version": "2022-11-28",
        },
    )
    with urllib.request.urlopen(request, timeout=timeout):
        pass


# How long to wait for GitHub to cancel this job before failing closed.
# Bounded to fit forge-quick's 120 s wall-clock watchdog (soldr#4545, ci.yml#724).
CANCEL_GRACE_SECONDS = 30


def conclude_cancelled_attempt(*, deadline: float | None = None) -> int:
    """Turn this job into `cancelled` for a cancelled (e.g. superseded) attempt.

    `always()` still runs the summary after the run is cancelled, and the jobs
    it judges -- ci-mode included -- are cancelled with empty outputs. Judging
    them would report FAILURE on the head for a change nobody found faulty and
    leave a red required context beside the newer, healthy attempt; succeeding
    would be a false pass. The honest verdict is the attempt's own: cancelled.
    If GitHub does not cancel this job in time, fail closed.
    """
    print("::warning::CI summary: run attempt was cancelled; concluding cancelled")
    try:
        force_cancel_run(
            _env.get(EnvKey.GITHUB_REPOSITORY, ""),
            _env.get(EnvKey.GITHUB_RUN_ID, ""),
            _env.get(EnvKey.GITHUB_TOKEN, ""),
        )
        remaining = _remaining_seconds(deadline)
        grace = (
            min(
                float(CANCEL_GRACE_SECONDS),
                max(0.0, remaining - CLEANUP_HEADROOM_SECONDS),
            )
            if remaining is not None
            else float(CANCEL_GRACE_SECONDS)
        )
        if grace > 0.0:
            time.sleep(grace)
    except (OSError, ValueError) as error:
        print(f"::error::CI summary failed: cannot cancel the attempt: {error}")
        return 1
    print("::error::CI summary failed: the cancelled attempt was not cancelled")
    return 1


def cancelled_attempt_result(
    needs: JsonDocument, *, deadline: float | None = None
) -> int | None:
    """Recognize selector cancellation before validating its missing outputs.

    A cancellation flag alone must never mask a failing required job, including
    reusable-workflow children visible only in the attempt's complete API list.
    """
    selector = needs.get("ci-mode", {})
    cancelled_selector = (
        isinstance(selector, dict)
        and selector.get("result") == "cancelled"
        and selector.get("outputs") == {}
        and not _env.get(EnvKey.CI_MODE, "")
    )
    if not cancelled_selector and _env.get(EnvKey.CI_ATTEMPT_CANCELLED) != "true":
        return None
    failures = [
        f"job {name!r} concluded {value.get('result')}"
        for name, value in needs.fields.items()
        if value.get("result") not in (*_AUDIT_OK, "cancelled")
    ]
    try:
        jobs = list_run_attempt_jobs(
            _env.get(EnvKey.GITHUB_REPOSITORY, ""),
            _env.get(EnvKey.GITHUB_RUN_ID, ""),
            _env.get(EnvKey.GITHUB_RUN_ATTEMPT, ""),
            _env.get(EnvKey.GITHUB_TOKEN, ""),
        )
        # Only cancelled jobs are expected in a cancelled attempt. Preserve all
        # other audit failures, including empty lists and unfinished jobs.
        failures += run_attempt_failures(
            [
                (
                    {**job, "conclusion": "skipped"}
                    if job.get("conclusion") == "cancelled"
                    else job
                )
                for job in jobs
            ]
        )
    except (OSError, ValueError) as error:
        failures.append(f"cannot list run attempt jobs: {error}")
    if failures:
        for failure in failures:
            print(f"::error::CI summary failed: {failure}")
        return 1
    return conclude_cancelled_attempt(deadline=deadline)


def main() -> int:
    global _ACTIVE_DEADLINE
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--adapter", type=Path, required=True)
    parser.add_argument("--full-contract", type=Path, required=True)
    parser.add_argument("--report", type=Path, required=True)
    args = parser.parse_args()
    prev_deadline = _ACTIVE_DEADLINE
    deadline = time.monotonic() + SUMMARY_DEADLINE_SECONDS
    _ACTIVE_DEADLINE = deadline
    try:
        adapter_raw = args.adapter.read_bytes()
        full_raw = args.full_contract.read_bytes()
        adapter = JsonDocument(json.loads(adapter_raw))
        full = JsonDocument(json.loads(full_raw))
        needs = JsonDocument(json.loads(_env.require(EnvKey.CI_NEEDS_JSON)))
        cancelled = cancelled_attempt_result(needs, deadline=deadline)
        if cancelled is not None:
            return cancelled
        inputs: Selection = {
            "mode": _env.get(EnvKey.CI_MODE, ""),
            "docs_only": _env.get(EnvKey.DOCS_ONLY, "") == "true",
            "event_name": _env.get(EnvKey.GITHUB_EVENT_NAME, ""),
            "author_permission": _env.get(EnvKey.AUTHOR_PERMISSION, "unknown"),
            "expected_sha": _env.get(EnvKey.EXPECTED_SHA, ""),
            "selected_sha": _env.get(EnvKey.SELECTED_SHA, ""),
            "trusted": _env.get(EnvKey.CI_TRUSTED, "") == "true",
            "skip_lint": _env.get(EnvKey.CI_SKIP_LINT, "") == "true",
            "run_build_linux_x64": _parse_run_build_linux_x64(needs),
        }
        infrastructure_jobs = []
        selector_permission = inputs["author_permission"]
        current_event = None
        current_failures = []
        if inputs["event_name"] == "pull_request":
            # A failed-job rerun can reuse ci-mode's outputs from an earlier
            # attempt. The merge decision must use permission at summary time.
            try:
                event = json.loads(
                    Path(_env.get(EnvKey.GITHUB_EVENT_PATH, "")).read_text(
                        encoding="utf-8"
                    )
                )
                current_event = (
                    SELECTOR["lookup_current_pull_request"](
                        event,
                        _env.get(EnvKey.GITHUB_REPOSITORY, ""),
                        _env.get(EnvKey.GITHUB_TOKEN, ""),
                    )
                    if isinstance(event, dict)
                    else None
                )
                permission = (
                    SELECTOR["lookup_author_permission"](
                        current_event,
                        _env.get(EnvKey.GITHUB_REPOSITORY, ""),
                        _env.get(EnvKey.GITHUB_TOKEN, ""),
                    )
                    if current_event is not None
                    else None
                )
            except (OSError, ValueError):
                permission = None
            inputs["author_permission"] = permission or "unknown"
        try:
            if inputs["event_name"] == "pull_request":
                aliases = SELECTOR["label_aliases_from_adapter"](
                    {
                        "schema_version": adapter.get("schema_version"),
                        "label_aliases": adapter.get("label_aliases", {}),
                    }
                )
                current_failures = current_selection_failures(
                    current_event,
                    mode=inputs["mode"],
                    selected_sha=inputs["selected_sha"],
                    permission=inputs["author_permission"],
                    aliases=aliases,
                )
            failures = summary_failures(adapter, full, needs, **inputs)
            failures += current_failures
            try:
                attempt_jobs = settled_run_attempt_jobs(
                    _env.get(EnvKey.GITHUB_REPOSITORY, ""),
                    _env.get(EnvKey.GITHUB_RUN_ID, ""),
                    _env.get(EnvKey.GITHUB_RUN_ATTEMPT, ""),
                    _env.get(EnvKey.GITHUB_TOKEN, ""),
                    deadline=deadline,
                )
                infrastructure_jobs = [
                    job["name"]
                    for job in attempt_jobs
                    if starved_nightly_probe(job, inputs["event_name"])
                ]
                audit = run_attempt_failures(
                    [
                        (
                            {**job, "conclusion": "skipped"}
                            if starved_nightly_probe(job, inputs["event_name"])
                            else job
                        )
                        for job in attempt_jobs
                    ]
                )
                failures += explain_audit_failures(audit, attempt_jobs)
            except (OSError, ValueError) as error:
                # Fail closed: an unauditable run is not a green run.
                failures.append(f"cannot list run attempt jobs: {error}")
            build_expected = expected_build_linux_x64(
                mode=inputs["mode"],
                event_name=inputs["event_name"],
                docs_only=inputs["docs_only"],
                run_build_linux_x64=inputs["run_build_linux_x64"],
            )
            jobs = sorted(
                required_jobs(
                    adapter,
                    full,
                    inputs["mode"],
                    inputs["docs_only"],
                    inputs["skip_lint"],
                    skip_build_linux_x64=build_expected is ExpectedBuildResult.SKIPPED,
                    event_name=inputs["event_name"],
                )
            )
        except (ValueError, TypeError, KeyError) as error:
            build_expected = ExpectedBuildResult.SUCCESS
            failures, jobs = [f"invalid CI contract or selection: {error}"], []
        report = {
            "schema": SCHEMA,
            **inputs,
            "expected_build_linux_x64": _expected_build_wire(build_expected),
            "selector_author_permission": selector_permission,
            "current_pr_head": (
                current_event["pull_request"].get("head", {}).get("sha")
                if current_event is not None
                else None
            ),
            "current_pr_labels": (
                [label["name"] for label in current_event["pull_request"]["labels"]]
                if current_event is not None
                else None
            ),
            "adapter_sha256": hashlib.sha256(adapter_raw).hexdigest(),
            "manifest_sha256": hashlib.sha256(full_raw).hexdigest(),
            "required_jobs": jobs,
            "outcomes": {
                job: (
                    needs.fields[job].get("result", "missing")
                    if isinstance(needs.get(job), dict)
                    else "missing"
                )
                for job in jobs
            },
            "failures": failures,
            "infrastructure_jobs": infrastructure_jobs,
            "success": not failures and not infrastructure_jobs,
        }
        args.report.write_text(json.dumps(report, indent=2) + "\n", encoding="utf-8")
        for failure in failures:
            print(f"::error::CI summary failed: {failure}")
        if infrastructure_jobs and not failures:
            print(
                "::warning::Nightly infrastructure incomplete: macos-15 probe had "
                "no runner and executed no steps; coverage is unvalidated. "
                "Rerun failed jobs when runner capacity recovers."
            )
            return conclude_cancelled_attempt()
        return int(bool(failures))
    finally:
        _ACTIVE_DEADLINE = prev_deadline


if __name__ == "__main__":
    raise SystemExit(main())
