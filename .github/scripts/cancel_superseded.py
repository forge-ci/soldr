"""Cancel merge-queue runs that a newer queue run for the same PR replaced (#2048).

    python3 .github/scripts/cancel_superseded.py [--dry-run] [--policy strict|best-effort]

Runs as a job of every `merge_group` CI run (GITHUB_RUN_ID, GITHUB_REPOSITORY
and a GH_TOKEN with actions: write). A queue ref carries the base commit,
`gh-readonly-queue/main/pr-<N>-<sha>`, so the workflow's concurrency group
never pairs a PR's rebuilt queue run with its old one. When main moves,
GitHub starts a new run per queued PR and the old ones keep holding runners.
The newest queue run for a PR is the live one, so every older in-flight
queue run for the same PR is cancelled. Ported from obs-rust/obs-studio's
`ci/cancel_superseded.py` (#986 there) via talos-hq/clud (#2048).
"""

# pyright: strict, reportUnnecessaryComparison=error, reportUnnecessaryContains=error, reportMatchNotExhaustive=error

from __future__ import annotations

import argparse
import http.client
import json
import re
import sys
import urllib.error
from collections.abc import Callable, Mapping, Sequence
from dataclasses import dataclass
from enum import Enum
from pathlib import Path
from typing import NoReturn, cast
from urllib.error import HTTPError
from urllib.request import Request, urlopen

sys.path.insert(0, str(Path(__file__).resolve().parents[2] / "src"))
import soldr._env as _env  # noqa: E402  # pylint: disable=wrong-import-position
from soldr._env import EnvKey  # noqa: E402  # pylint: disable=wrong-import-position

STDLIB_PYTHON_FLOOR = (3, 10)
if sys.version_info < STDLIB_PYTHON_FLOOR:  # pragma: no cover - old runner image
    sys.exit(
        f"cancel_superseded.py needs Python >= "
        f"{'.'.join(map(str, STDLIB_PYTHON_FLOOR))}, got {sys.version.split()[0]}"
    )

DEFAULT_GITHUB_SERVER_URL = "https://github.com"
QUEUE_RE = re.compile(r"(?:^|/)gh-readonly-queue/[^/]+/pr-(\d+)-[0-9a-f]+$")
_CREDENTIAL_REDACT_RE = re.compile(
    r"(?i)\b(bearer|basic|token)\s+[A-Za-z0-9._~+/=-]+"
    r"|\b(?:ghp|ghs|gho|ghu|github_pat)_[A-Za-z0-9_]+"
    r"|(https?://)[^/\s@]+@"
)


def _assert_never(value: NoReturn) -> NoReturn:
    raise AssertionError(f"unexpected value: {value!r}")


def _sanitize_text(raw: str) -> str:
    cleaned = " ".join(raw.replace("\r", " ").replace("\n", " ").split())
    return _CREDENTIAL_REDACT_RE.sub(
        lambda m: f"{m.group(2)}<redacted>@" if m.group(2) else "<redacted>",
        cleaned,
    )


class RunStatus(Enum):
    QUEUED = "queued"
    IN_PROGRESS = "in_progress"
    WAITING = "waiting"
    PENDING = "pending"
    REQUESTED = "requested"


LIVE: tuple[str, ...] = tuple(status.value for status in RunStatus)


class CancelPolicy(Enum):
    """Whether genuine cancellation failures fail the process or warn-only."""

    STRICT = "strict"
    BEST_EFFORT = "best-effort"


class CancelOutcomeKind(Enum):
    """Typed classification for one superseded-run cancellation attempt."""

    CANCELLED = "cancelled"
    ALREADY_FINISHED = "already-finished"
    DRY_RUN = "dry-run"
    PERMISSION_DENIED = "permission-denied"
    RATE_LIMITED = "rate-limited"
    SERVER_ERROR = "server-error"
    HTTP_ERROR = "http-error"
    TRANSPORT_ERROR = "transport-error"


class CancelSummaryStatus(Enum):
    """Typed aggregate verdict for a cancellation sweep."""

    NO_SUPERSEDED_RUNS = "no-superseded-runs"
    DRY_RUN = "dry-run"
    CANCELLED = "cancelled"
    ALREADY_FINISHED = "already-finished"
    PARTIAL_FAILURE = "partial-failure"
    FAILED = "failed"
    LISTING_FAILED = "listing-failed"


_FAILURE_OUTCOMES: frozenset[CancelOutcomeKind] = frozenset(
    {
        CancelOutcomeKind.PERMISSION_DENIED,
        CancelOutcomeKind.RATE_LIMITED,
        CancelOutcomeKind.SERVER_ERROR,
        CancelOutcomeKind.HTTP_ERROR,
        CancelOutcomeKind.TRANSPORT_ERROR,
    }
)


# stringly: edge
def _policy_wire(policy: CancelPolicy) -> str:
    return policy.value


# stringly: edge
def _outcome_wire(outcome: CancelOutcomeKind) -> str:
    return outcome.value


# stringly: edge
def _summary_status_wire(status: CancelSummaryStatus) -> str:
    return status.value


# stringly: edge
def parse_policy(raw: str) -> CancelPolicy:
    cleaned = raw.strip().lower()
    for member in CancelPolicy:
        if member.value == cleaned:
            return member
    raise ValueError(f"unknown cancel policy: {raw!r}")


# stringly: edge
def parse_run_status(raw: object) -> RunStatus | None:
    if not isinstance(raw, str):
        return None
    for member in RunStatus:
        if member.value == raw:
            return member
    return None


@dataclass(frozen=True)
class CancelAttempt:
    """Typed outcome of attempting to cancel one workflow run."""

    run_id: int
    run_url: str
    outcome: CancelOutcomeKind
    http_status: int | None
    detail: str
    remediation: str | None = None

    @property
    def is_failure(self) -> bool:
        return self.outcome in _FAILURE_OUTCOMES


@dataclass(frozen=True)
class CancelSummary:
    """Typed aggregate result for one ``cancel_superseded`` invocation."""

    repo: str
    pr_number: int | None
    current_run_id: int
    policy: CancelPolicy
    status: CancelSummaryStatus
    attempts: tuple[CancelAttempt, ...] = ()
    listing_error: CancelAttempt | None = None

    @property
    def cancelled_attempts(self) -> tuple[CancelAttempt, ...]:
        return tuple(
            item
            for item in self.attempts
            if item.outcome is CancelOutcomeKind.CANCELLED
        )

    @property
    def already_finished_attempts(self) -> tuple[CancelAttempt, ...]:
        return tuple(
            item
            for item in self.attempts
            if item.outcome is CancelOutcomeKind.ALREADY_FINISHED
        )

    @property
    def failed_attempts(self) -> tuple[CancelAttempt, ...]:
        return tuple(item for item in self.attempts if item.is_failure)

    @property
    def has_failures(self) -> bool:
        return bool(self.failed_attempts) or (self.listing_error is not None)

    @property
    def exit_code(self) -> int:
        if not self.has_failures:
            return 0
        match self.policy:
            case CancelPolicy.BEST_EFFORT:
                return 0
            case CancelPolicy.STRICT:
                return 1
            case _:
                _assert_never(self.policy)


@dataclass(frozen=True)
class _CliArgs:
    dry_run: bool
    policy: CancelPolicy


def queue_pr(ref: str) -> int | None:
    """The PR number of a merge-queue ref, else None."""
    match = QUEUE_RE.search(ref)
    return int(match.group(1)) if match else None


def run_url_for(
    repo: str,
    run_id: int,
    *,
    server_url: str = DEFAULT_GITHUB_SERVER_URL,
) -> str:
    base = server_url.strip().rstrip("/") or DEFAULT_GITHUB_SERVER_URL
    return f"{base}/{repo}/actions/runs/{run_id}"


@dataclass(frozen=True)
class WorkflowRun:
    """Typed GitHub Actions workflow run record parsed at the API boundary."""

    run_id: int
    head_branch: str
    status: RunStatus | None
    created_at: str
    workflow_id: int | None = None


def parse_workflow_run(raw: object) -> WorkflowRun:
    """Parse one raw GitHub Actions workflow run JSON object."""
    if not isinstance(raw, dict):
        raise ValueError("workflow run payload is not a JSON object")
    data = cast(dict[str, object], raw)
    run_id = data.get("id")
    if not isinstance(run_id, int) or isinstance(run_id, bool):
        raise ValueError("workflow run payload missing integer id")
    head_branch = data.get("head_branch")
    created_at = data.get("created_at")
    workflow_id = data.get("workflow_id")
    return WorkflowRun(
        run_id=run_id,
        head_branch=head_branch if isinstance(head_branch, str) else "",
        status=parse_run_status(data.get("status")),
        created_at=created_at if isinstance(created_at, str) else "",
        workflow_id=(
            workflow_id
            if isinstance(workflow_id, int) and not isinstance(workflow_id, bool)
            else None
        ),
    )


def parse_workflow_runs(raw: object) -> tuple[WorkflowRun, ...]:
    """Parse a workflow-runs listing response into typed ``WorkflowRun`` records."""
    if not isinstance(raw, dict):
        return ()
    raw_runs = cast(dict[str, object], raw).get("workflow_runs")
    if not isinstance(raw_runs, list):
        return ()
    parsed: list[WorkflowRun] = []
    for item in cast(list[object], raw_runs):
        try:
            parsed.append(parse_workflow_run(item))
        except ValueError:
            continue
    return tuple(parsed)


def _coerce_workflow_run(item: WorkflowRun | object) -> WorkflowRun | None:
    if isinstance(item, WorkflowRun):
        return item
    try:
        return parse_workflow_run(item)
    except ValueError:
        return None


def superseded(
    runs: Sequence[WorkflowRun | object],
    current: WorkflowRun | object,
) -> list[int]:
    """Ids of in-flight queue runs for current's PR that started before it."""
    current_run = _coerce_workflow_run(current)
    if current_run is None or not current_run.created_at:
        return []
    pr = queue_pr(current_run.head_branch)
    if pr is None:
        return []
    stale: set[int] = set()
    for raw in runs:
        run = _coerce_workflow_run(raw)
        if (
            run is not None
            and run.run_id != current_run.run_id
            and run.status is not None
            and queue_pr(run.head_branch) == pr
            and bool(run.created_at)
            and run.created_at < current_run.created_at
        ):
            stale.add(run.run_id)
    return sorted(stale)


def api(path: str, method: str = "GET") -> object:
    request = Request(
        f"https://api.github.com/{path}",
        method=method,
        headers={
            "Authorization": f"Bearer {_env.require(EnvKey.GH_TOKEN)}",
            "Accept": "application/vnd.github+json",
        },
    )
    with urlopen(request, timeout=30) as response:
        body = response.read()
    if not body:
        return {}
    return cast(object, json.loads(body))


def classify_cancel_error(
    exc: BaseException,
    *,
    repo: str,
    run_id: int,
    run_url: str,
) -> CancelAttempt:
    """Classify a failed cancel API call into a typed, actionable attempt."""
    manual_cmd = f"gh run cancel {run_id} --repo {repo}"
    if isinstance(exc, HTTPError):
        code = int(exc.code)
        if code == 409:
            return CancelAttempt(
                run_id=run_id,
                run_url=run_url,
                outcome=CancelOutcomeKind.ALREADY_FINISHED,
                http_status=code,
                detail="HTTP 409: run already completed or cannot be cancelled",
                remediation=None,
            )
        if code in (401, 403):
            return CancelAttempt(
                run_id=run_id,
                run_url=run_url,
                outcome=CancelOutcomeKind.PERMISSION_DENIED,
                http_status=code,
                detail=f"HTTP {code}: cancellation rejected due to insufficient permissions or token scope",
                remediation=(
                    "Verify the cancel-superseded job grants 'permissions: actions: write' "
                    f"and uses a valid token, or cancel manually: `{manual_cmd}`."
                ),
            )
        if code == 429:
            return CancelAttempt(
                run_id=run_id,
                run_url=run_url,
                outcome=CancelOutcomeKind.RATE_LIMITED,
                http_status=code,
                detail="HTTP 429: GitHub Actions API rate limit exceeded",
                remediation=(
                    "Wait for the GitHub API rate-limit window to reset or cancel "
                    f"the run manually if it is still holding runners: `{manual_cmd}`."
                ),
            )
        if code >= 500:
            return CancelAttempt(
                run_id=run_id,
                run_url=run_url,
                outcome=CancelOutcomeKind.SERVER_ERROR,
                http_status=code,
                detail=f"HTTP {code}: GitHub Actions API server error",
                remediation=(
                    "GitHub Actions API failed transiently; rerun or cancel manually "
                    f"if the run is still active: `{manual_cmd}`."
                ),
            )
        return CancelAttempt(
            run_id=run_id,
            run_url=run_url,
            outcome=CancelOutcomeKind.HTTP_ERROR,
            http_status=code,
            detail=f"HTTP {code}: unexpected GitHub API rejection",
            remediation=(
                f"Inspect {run_url} and cancel manually if the run is still active: "
                f"`{manual_cmd}`."
            ),
        )
    if isinstance(exc, urllib.error.URLError):
        reason_name = type(exc.reason).__name__
        return CancelAttempt(
            run_id=run_id,
            run_url=run_url,
            outcome=CancelOutcomeKind.TRANSPORT_ERROR,
            http_status=None,
            detail=f"transport error ({reason_name}) calling GitHub Actions API",
            remediation=(
                f"Check GitHub API connectivity and cancel manually if {run_url} "
                f"is still active: `{manual_cmd}`."
            ),
        )
    return CancelAttempt(
        run_id=run_id,
        run_url=run_url,
        outcome=CancelOutcomeKind.TRANSPORT_ERROR,
        http_status=None,
        detail=f"transport error ({type(exc).__name__}) calling GitHub Actions API",
        remediation=(
            f"Check GitHub API connectivity and cancel manually if {run_url} "
            f"is still active: `{manual_cmd}`."
        ),
    )


def _summarize_attempts(
    *,
    repo: str,
    pr_number: int | None,
    current_run_id: int,
    policy: CancelPolicy,
    attempts: Sequence[CancelAttempt],
    dry_run: bool,
) -> CancelSummary:
    items = tuple(attempts)
    if not items:
        return CancelSummary(
            repo=repo,
            pr_number=pr_number,
            current_run_id=current_run_id,
            policy=policy,
            status=CancelSummaryStatus.NO_SUPERSEDED_RUNS,
            attempts=(),
        )
    if dry_run:
        return CancelSummary(
            repo=repo,
            pr_number=pr_number,
            current_run_id=current_run_id,
            policy=policy,
            status=CancelSummaryStatus.DRY_RUN,
            attempts=items,
        )
    failed = [item for item in items if item.is_failure]
    cancelled = [item for item in items if item.outcome is CancelOutcomeKind.CANCELLED]
    if failed:
        status = (
            CancelSummaryStatus.FAILED
            if len(failed) == len(items)
            else CancelSummaryStatus.PARTIAL_FAILURE
        )
    elif cancelled:
        status = CancelSummaryStatus.CANCELLED
    else:
        status = CancelSummaryStatus.ALREADY_FINISHED
    return CancelSummary(
        repo=repo,
        pr_number=pr_number,
        current_run_id=current_run_id,
        policy=policy,
        status=status,
        attempts=items,
    )


def cancel_runs(
    *,
    repo: str,
    pr_number: int | None,
    current_run_id: int,
    stale_run_ids: Sequence[int],
    dry_run: bool = False,
    policy: CancelPolicy = CancelPolicy.STRICT,
    server_url: str = DEFAULT_GITHUB_SERVER_URL,
    api_call: Callable[[str, str], object] = api,
) -> CancelSummary:
    """Cancel each superseded run ID and return a typed summary."""
    attempts: list[CancelAttempt] = []
    for run_id in stale_run_ids:
        url = run_url_for(repo, run_id, server_url=server_url)
        if dry_run:
            attempts.append(
                CancelAttempt(
                    run_id=run_id,
                    run_url=url,
                    outcome=CancelOutcomeKind.DRY_RUN,
                    http_status=None,
                    detail="dry-run: cancellation skipped",
                )
            )
            continue
        try:
            api_call(f"repos/{repo}/actions/runs/{run_id}/cancel", "POST")
        except (
            HTTPError,
            urllib.error.URLError,
            http.client.HTTPException,
            OSError,
        ) as exc:
            attempts.append(
                classify_cancel_error(exc, repo=repo, run_id=run_id, run_url=url)
            )
        else:
            attempts.append(
                CancelAttempt(
                    run_id=run_id,
                    run_url=url,
                    outcome=CancelOutcomeKind.CANCELLED,
                    http_status=202,
                    detail="cancellation accepted by GitHub Actions",
                )
            )
    return _summarize_attempts(
        repo=repo,
        pr_number=pr_number,
        current_run_id=current_run_id,
        policy=policy,
        attempts=attempts,
        dry_run=dry_run,
    )


def run_cancellation(
    env: Mapping[str, str],
    *,
    dry_run: bool = False,
    policy: CancelPolicy = CancelPolicy.STRICT,
    api_call: Callable[[str, str], object] = api,
) -> CancelSummary:
    """Fetch current and in-flight merge-queue runs and cancel superseded ones."""
    repo = env.get(EnvKey.GITHUB_REPOSITORY.value, "").strip()
    if not repo:
        raise KeyError(EnvKey.GITHUB_REPOSITORY.value)
    raw_run_id = env.get(EnvKey.GITHUB_RUN_ID.value, "").strip()
    if not raw_run_id:
        raise KeyError(EnvKey.GITHUB_RUN_ID.value)
    current_run_id = int(raw_run_id)
    server_url = (
        env.get(EnvKey.GITHUB_SERVER_URL.value, "").strip() or DEFAULT_GITHUB_SERVER_URL
    )
    current_url = run_url_for(repo, current_run_id, server_url=server_url)
    try:
        current = parse_workflow_run(
            api_call(f"repos/{repo}/actions/runs/{current_run_id}", "GET")
        )
        if current.workflow_id is None:
            raise ValueError("current workflow run missing integer workflow_id")
        runs: list[WorkflowRun] = []
        for status in RunStatus:
            listing = api_call(
                f"repos/{repo}/actions/workflows/{current.workflow_id}/runs"
                f"?event=merge_group&status={status.value}&per_page=100",
                "GET",
            )
            runs.extend(parse_workflow_runs(listing))
    except (
        HTTPError,
        urllib.error.URLError,
        http.client.HTTPException,
        OSError,
        KeyError,
        ValueError,
    ) as exc:
        err = classify_cancel_error(
            exc, repo=repo, run_id=current_run_id, run_url=current_url
        )
        return CancelSummary(
            repo=repo,
            pr_number=None,
            current_run_id=current_run_id,
            policy=policy,
            status=CancelSummaryStatus.LISTING_FAILED,
            attempts=(),
            listing_error=err,
        )

    stale = superseded(runs, current)
    pr = queue_pr(current.head_branch)
    return cancel_runs(
        repo=repo,
        pr_number=pr,
        current_run_id=current_run_id,
        stale_run_ids=stale,
        dry_run=dry_run,
        policy=policy,
        server_url=server_url,
        api_call=api_call,
    )


def _append_step_summary(env: Mapping[str, str], lines: Sequence[str]) -> None:
    summary_raw = env.get(EnvKey.GITHUB_STEP_SUMMARY.value, "").strip()
    if not summary_raw:
        return
    summary_path = Path(summary_raw)
    try:
        summary_path.parent.mkdir(parents=True, exist_ok=True)
        with summary_path.open("a", encoding="utf-8") as handle:
            handle.write("\n".join(lines) + "\n")
    except OSError as exc:
        print(
            f"::warning title=cancel-superseded::could not write "
            f"GITHUB_STEP_SUMMARY: {_sanitize_text(str(exc))}"
        )


def _format_summary_markdown(summary: CancelSummary) -> list[str]:
    pr_label = (
        f"PR #{summary.pr_number}" if summary.pr_number is not None else "PR unknown"
    )
    lines = [
        "### Superseded Merge-Queue Cancellation Summary",
        "",
        f"- **PR**: {pr_label}",
        f"- **Verdict**: `{_summary_status_wire(summary.status)}` (policy=`{_policy_wire(summary.policy)}`)",
        f"- **Counts**: {len(summary.cancelled_attempts)} cancelled, "
        f"{len(summary.already_finished_attempts)} already finished (HTTP 409), "
        f"{len(summary.failed_attempts)} failed",
        "",
    ]
    if summary.listing_error is not None:
        err = summary.listing_error
        status_str = f"HTTP {err.http_status}" if err.http_status is not None else "n/a"
        lines.extend(
            [
                f"- **Listing error**: `{_outcome_wire(err.outcome)}` ({status_str}) for "
                f"[run {err.run_id}]({err.run_url}) -- {_sanitize_text(err.detail)}",
                f"- **Remediation**: {_sanitize_text(err.remediation or '')}",
                "",
            ]
        )
    if summary.attempts:
        lines.extend(
            [
                "| Run | Outcome | Status | Detail | Remediation |",
                "| --- | --- | --- | --- | --- |",
            ]
        )
        for attempt in summary.attempts:
            status_str = (
                f"HTTP {attempt.http_status}"
                if attempt.http_status is not None
                else "n/a"
            )
            rem = _sanitize_text(attempt.remediation or "None")
            lines.append(
                f"| [{attempt.run_id}]({attempt.run_url}) | "
                f"`{_outcome_wire(attempt.outcome)}` | `{status_str}` | "
                f"{_sanitize_text(attempt.detail)} | {rem} |"
            )
        lines.append("")
    return lines


def emit_diagnostics(summary: CancelSummary, env: Mapping[str, str]) -> None:
    """Print structured logs, GitHub Actions annotations, and step summary."""
    pr_label = (
        f"PR #{summary.pr_number}" if summary.pr_number is not None else "PR unknown"
    )
    status_wire = _summary_status_wire(summary.status)
    policy_wire = _policy_wire(summary.policy)

    if summary.listing_error is not None:
        err = summary.listing_error
        status_str = f"HTTP {err.http_status}" if err.http_status is not None else "n/a"
        print(
            f"::warning title=cancel-superseded::could not list superseded runs "
            f"for run {err.run_id} ({err.run_url}) "
            f"[category={_outcome_wire(err.outcome)}, status={status_str}, "
            f"policy={policy_wire}]: {_sanitize_text(err.detail)}. "
            f"Remediation: {_sanitize_text(err.remediation or '')}"
        )
        _append_step_summary(env, _format_summary_markdown(summary))
        return

    stale_ids = [attempt.run_id for attempt in summary.attempts]
    print(
        f"{pr_label}: status={status_wire} policy={policy_wire} "
        f"targets={stale_ids} "
        f"(cancelled={len(summary.cancelled_attempts)}, "
        f"already_finished_409={len(summary.already_finished_attempts)}, "
        f"failed={len(summary.failed_attempts)})"
    )
    for attempt in summary.attempts:
        status_str = (
            f"HTTP {attempt.http_status}" if attempt.http_status is not None else "n/a"
        )
        if attempt.is_failure:
            print(
                f"::warning title=cancel-superseded::failed to cancel run "
                f"{attempt.run_id} ({attempt.run_url}) "
                f"[category={_outcome_wire(attempt.outcome)}, status={status_str}]: "
                f"{_sanitize_text(attempt.detail)}. "
                f"Remediation: {_sanitize_text(attempt.remediation or '')}"
            )
        else:
            print(
                f"run {attempt.run_id} ({attempt.run_url}): "
                f"{_outcome_wire(attempt.outcome)} ({status_str}): {attempt.detail}"
            )
    if summary.has_failures:
        failed_ids = [attempt.run_id for attempt in summary.failed_attempts]
        print(
            f"::warning title=cancel-superseded::{pr_label}: cancellation "
            f"incomplete ({status_wire}, policy={policy_wire}): "
            f"{len(failed_ids)} run(s) could not be cancelled ({failed_ids}); "
            "see per-run warnings and step summary for run links and remediation."
        )
        _append_step_summary(env, _format_summary_markdown(summary))


def _parse_cli_args(argv: list[str] | None) -> _CliArgs:
    parser = argparse.ArgumentParser(description=(__doc__ or "").splitlines()[0])
    parser.add_argument("--dry-run", action="store_true")
    parser.add_argument(
        "--policy",
        choices=tuple(_policy_wire(item) for item in CancelPolicy),
        default=_policy_wire(CancelPolicy.STRICT),
        help=(
            "Failure exit policy: 'strict' exits 1 on genuine 401/403/429/5xx "
            "or transport failures; 'best-effort' reports all failures loudly "
            "and exits 0 so merge-queue housekeeping stays non-blocking."
        ),
    )
    ns = parser.parse_args(argv)
    return _CliArgs(
        dry_run=cast(bool, ns.dry_run),
        policy=parse_policy(cast(str, ns.policy)),
    )


def main(argv: list[str] | None = None) -> int:
    args = _parse_cli_args(argv)
    env = _env.snapshot()
    summary = run_cancellation(
        env,
        dry_run=args.dry_run,
        policy=args.policy,
        api_call=api,
    )
    emit_diagnostics(summary, env)
    return summary.exit_code


if __name__ == "__main__":
    sys.exit(main())
