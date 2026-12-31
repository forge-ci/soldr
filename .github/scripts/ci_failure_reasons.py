#!/usr/bin/env python3
"""Name *why* each failed CI job failed, in one line a human can act on.

`CI summary` used to report only ``job 'Linux x64 / ...' concluded failure``.
The cause sat 5,000-10,000 lines deep in that job's log, so a PR that failed
on a known-flaky test, a stalled soldr daemon or a restarted runner looked the
same as one with a real regression, and nobody re-ran it (2026-12-04: nine
soldr PRs sat red overnight). This module reads each failed job's log and
returns the decisive line: the failing tests, the infrastructure condition, or
the compile error.

All network lookups are bounded to the caller's remaining monotonic wall-clock
deadline with cleanup headroom (soldr#5448). Already-known job metadata
(failed step, conclusion, job URL, and guidance) is rendered first, and any
missing, denied (403), timed-out, or truncated log degrades explicitly without
ever changing the primary verdict.
"""

# pyright: strict, reportUnnecessaryComparison=error, reportUnnecessaryContains=error, reportMatchNotExhaustive=error

from __future__ import annotations

import inspect
import re
import socket
import time
import urllib.error
import urllib.request
from collections.abc import Callable, Mapping, Sequence
from dataclasses import dataclass
from enum import Enum
from typing import Any, cast

# Strip ANSI colour and the leading Actions timestamp from each log line.
_ANSI = re.compile(r"\x1b\[[0-9;]*m")
_STAMP = re.compile(r"^\d{4}-\d\d-\d\dT[\d:.]+Z ?")
# nextest result lines: "FAIL [  58.111s] (2829/4903) soldr-cli::broker mod::test"
_NEXTEST = re.compile(
    r"\b(FAIL|TIMEOUT|SIGSEGV|SIGABRT|SIGKILL) \[[^\]]*\] (?:\([\d/]+\) )?(\S+(?: \S+)?)"
)
_SECRET_PATTERNS: tuple[re.Pattern[str], ...] = (
    re.compile(r"(?i)bearer\s+[A-Za-z0-9._~+/=-]+"),
    re.compile(r"\bgh[pousr]_[A-Za-z0-9_]{10,}\b"),
    re.compile(r"\bgithub_pat_[A-Za-z0-9_]{10,}\b"),
    re.compile(r"(https?://)[^/\s:@]+:[^/\s@]+@"),
)


@dataclass(frozen=True)
class FailureReportLimits:
    max_tests: int = 5
    max_jobs: int = 6
    log_bytes: int = 64 * 1024 * 1024


REPORT = FailureReportLimits()


DEFAULT_LOG_TIMEOUT_SECONDS = 15.0
DEFAULT_CLEANUP_HEADROOM_SECONDS = 10.0
MIN_FETCH_BUDGET_SECONDS = 0.5


class LogFetchStatus(Enum):
    """Explicit outcome of attempting to fetch and classify one job's log."""

    OK = "ok"
    TRUNCATED = "truncated"
    DENIED_403 = "denied_403"
    MISSING_404 = "missing_404"
    TIMEOUT = "timeout"
    DEADLINE_EXHAUSTED = "deadline_exhausted"
    UNAVAILABLE = "unavailable"


class _NextestKind(Enum):
    FAIL = "FAIL"
    TIMEOUT = "TIMEOUT"
    SIGSEGV = "SIGSEGV"
    SIGABRT = "SIGABRT"
    SIGKILL = "SIGKILL"
    OTHER = "OTHER"


# stringly: edge
def _parse_nextest_kind(raw: str) -> _NextestKind:
    for member in _NextestKind:
        if member is not _NextestKind.OTHER and member.value == raw:
            return member
    return _NextestKind.OTHER


# stringly: edge
def _nextest_kind_wire(kind: _NextestKind) -> str:
    return kind.value


# stringly: edge
def log_fetch_status_wire(status: LogFetchStatus) -> str:
    return status.value


@dataclass(frozen=True)
class LogFetchResult:
    """Bounded log fetch outcome carrying explicit truncation or error state."""

    status: LogFetchStatus
    text: str = ""
    note: str = ""


@dataclass(frozen=True)
class Reason:
    """One classified cause: a category, a one-line detail and whether to re-run."""

    category: str
    detail: str
    rerun: bool

    def render(self) -> str:
        hint = " Likely infrastructure: re-run the failed jobs." if self.rerun else ""
        return f"{self.category}: {self.detail}.{hint}"


# Ordered: the first matching infrastructure signature wins over the generic
# compile/test fallbacks, because a stalled daemon also prints "could not
# compile" for every unit it abandoned.
@dataclass(frozen=True)
class Signature:
    """A log line that identifies one cause."""

    needle: str
    category: str
    detail: str
    rerun: bool


@dataclass(frozen=True)
class Explanation:
    """The rendered cause of one failed job, with known metadata first."""

    job: str
    detail: str
    step: str = ""
    conclusion_label: str = "failure"
    html_url: str = ""
    guidance: str = ""
    log_status: LogFetchStatus = LogFetchStatus.OK
    rerun: bool = False


_SIGNATURES = tuple(
    Signature(*row)
    for row in (
        (
            "The runner has received a shutdown signal",
            "runner shut down",
            "the self-hosted runner was stopped mid-job (deploy or restart)",
            True,
        ),
        (
            "No space left on device",
            "disk full",
            "the runner ran out of disk (ENOSPC)",
            True,
        ),
        (
            "upload-pack: not our ref",
            "merge-queue ref evicted",
            "GitHub evicted the temporary merge-group ref before checkout (queue rebuilt / superseded entry; soldr#5669)",
            True,
        ),
        (
            "daemon has made no admissions or completions",
            "soldr daemon stalled",
            "the soldr daemon stopped admitting compiles, so the build was abandoned (soldr#4603)",
            True,
        ),
        (
            "broker first-response deadline exceeded",
            "soldr broker unresponsive",
            "the soldr broker did not answer within its first-response deadline under load (soldr#4587)",
            True,
        ),
        (
            "broker resurrection did not complete",
            "soldr broker restart failed",
            "the soldr broker could not be restarted after cache shutdown (soldr#4603)",
            True,
        ),
        (
            "lost the connection to the soldr daemon",
            "soldr daemon lost",
            "the soldr daemon went away mid-run (soldr#4603)",
            True,
        ),
    )
)


# The first _JOB_WIDE signatures describe the whole job, not a test body.
_JOB_WIDE = 3


def sanitize_error_text(text: str, *, secrets: tuple[str, ...] = ()) -> str:
    """Strip tokens and credentials before emitting any diagnostic text."""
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


def _lines(text: str) -> list[str]:
    return [_STAMP.sub("", _ANSI.sub("", line)) for line in text.splitlines()]


def failed_tests(lines: list[str]) -> list[str]:
    """Distinct failing test names in first-seen order (nextest prints each twice)."""
    seen: dict[str, _NextestKind] = {}
    for line in lines:
        match = _NEXTEST.search(line)
        if match and match.group(2) not in seen:
            seen[match.group(2)] = _parse_nextest_kind(match.group(1))
    return [
        f"{name} ({_nextest_kind_wire(kind)})"
        if kind is not _NextestKind.FAIL
        else name
        for name, kind in seen.items()
    ]


def _infrastructure(lines: list[str], tests: list[str]) -> Reason | None:
    for index, sig in enumerate(_SIGNATURES):
        # Broker/daemon tests print these same phrases in their captured
        # output, so with failing tests only a whole-job condition outranks
        # the test list.
        if tests and index >= _JOB_WIDE:
            return None
        if any(sig.needle in line for line in lines):
            detail = sig.detail
            if tests:
                detail += f"; {len(tests)} test(s) also failed"
            return Reason(sig.category, detail, sig.rerun)
    return None


def _tests_reason(tests: list[str]) -> Reason:
    shown = ", ".join(tests[: REPORT.max_tests])
    more = (
        f" and {len(tests) - REPORT.max_tests} more"
        if len(tests) > REPORT.max_tests
        else ""
    )
    return Reason(
        f"{len(tests)} test(s) failed",
        f"{shown}{more}. Compare against main by test name; load-sensitive "
        "tests are tracked in soldr#4587",
        False,
    )


def _warning_gate_reason(lines: list[str], index: int) -> Reason | None:
    warning = re.match(
        r"^soldr ci-test: stage `([^`]+)` emitted ([1-9][0-9]{0,19}) forbidden warning\(s\)",
        lines[index],
    )
    if not warning:
        return None
    stage, count = warning.groups()
    samples: list[str] = []
    for item in lines[index + 1 : index + 4]:
        if not re.match(r"^\s+\[[-\w]+\] ", item):
            break
        samples.append(sanitize_error_text(item.strip())[:120])
    detail = (
        f"{sanitize_error_text(stage)[:80]}: fix {count} warning(s) before retrying"
    )
    if samples:
        detail += ": " + "; ".join(samples)
    return Reason("forbidden warnings", detail, False)


def _fallback(lines: list[str], failed_step: str) -> Reason:
    for line in lines:
        # Cache statistics such as `error: 54` are not compiler diagnostics.
        if re.fullmatch(r"\s*error:\s*\d+\s*", line):
            continue
        if re.match(r"\s*error(\[E\d+\])?: ", line) and "could not compile" not in line:
            return Reason("compile error", line.strip()[:240], False)
    for line in lines:
        if "error: could not compile" in line:
            return Reason("compile failed", line.strip()[:240], False)
    errors = [line for line in lines if line.startswith("##[error]")]
    generic = [
        e
        for e in errors
        if not e.startswith("##[error]Process completed with exit code")
    ]
    if generic:
        return Reason(
            "error", generic[0].removeprefix("##[error]").strip()[:240], False
        )
    for index, line in enumerate(lines):
        if "forbidden warning(s)" in line and (
            warning := _warning_gate_reason(lines, index)
        ):
            return warning
    where = f"step {failed_step!r}" if failed_step else "an unnamed step"
    code = (
        errors[-1].removeprefix("##[error]").strip()
        if errors
        else "no error line in the log"
    )
    return Reason("failed", f"{where}: {code}", False)


def classify(log: str, failed_step: str = "") -> Reason:
    """Return the single most useful cause for one failed job's log."""
    lines = _lines(log)
    tests = failed_tests(lines)
    infrastructure = _infrastructure(lines, tests)
    if infrastructure is not None:
        return infrastructure
    if tests:
        return _tests_reason(tests)
    return _fallback(lines, failed_step)


# stringly: edge
def failed_step_name(job: object) -> str:
    if not isinstance(job, Mapping):
        return ""
    job_map = cast(Mapping[str, object], job)
    raw_steps = job_map.get("steps")
    if not isinstance(raw_steps, list):
        return ""
    for raw_step in cast(list[object], raw_steps):
        if not isinstance(raw_step, dict):
            continue
        step = cast(dict[str, object], raw_step)
        if step.get("conclusion") == "failure":
            return str(step.get("name", ""))
    return ""


def job_html_url(
    job: object,
    *,
    repository: str = "",
    run_id: str = "",
    attempt: str = "",
    server_url: str = "https://github.com",
) -> str:
    if not isinstance(job, Mapping):
        return ""
    job_map = cast(Mapping[str, object], job)
    raw_url = job_map.get("html_url")
    if isinstance(raw_url, str) and raw_url.strip():
        return raw_url.strip()
    base = server_url.rstrip("/") or "https://github.com"
    raw_id = job_map.get("id")
    if (
        repository
        and run_id
        and isinstance(raw_id, int)
        and not isinstance(raw_id, bool)
    ):
        return f"{base}/{repository}/actions/runs/{run_id}/job/{raw_id}"
    if repository and run_id and attempt:
        return f"{base}/{repository}/actions/runs/{run_id}/attempts/{attempt}"
    if repository and run_id:
        return f"{base}/{repository}/actions/runs/{run_id}"
    return ""


class _NoAuthRedirect(urllib.request.HTTPRedirectHandler):
    """Job logs redirect to signed blob storage, which rejects a Bearer token."""

    def redirect_request(  # type: ignore[override]
        self,
        req: urllib.request.Request,
        fp: Any,
        code: int,
        msg: str,
        headers: Any,
        newurl: str,
    ) -> urllib.request.Request | None:
        new = super().redirect_request(req, fp, code, msg, headers, newurl)
        if new is not None:
            new.remove_header("Authorization")
        return new


def fetch_log(
    repository: str,
    job_id: int,
    token: str,
    *,
    timeout: float = DEFAULT_LOG_TIMEOUT_SECONDS,
) -> str:
    """Fetch a job log bounded by `timeout` seconds."""
    request = urllib.request.Request(
        f"https://api.github.com/repos/{repository}/actions/jobs/{job_id}/logs",
        headers={
            "Accept": "application/vnd.github+json",
            "Authorization": f"Bearer {token}",
            "X-GitHub-Api-Version": "2022-11-28",
        },
    )
    opener = urllib.request.build_opener(_NoAuthRedirect)
    with opener.open(request, timeout=timeout) as response:
        raw: bytes = response.read(REPORT.log_bytes)
        return raw.decode("utf-8", errors="replace")


def fetch_log_bounded(
    repository: str,
    job_id: int,
    token: str,
    *,
    timeout: float = DEFAULT_LOG_TIMEOUT_SECONDS,
    fetch: Callable[..., str] = fetch_log,
) -> LogFetchResult:
    """Fetch a job log and classify HTTP 403/404/timeout/truncation explicitly."""
    try:
        text = _invoke_fetch(fetch, repository, job_id, token, timeout)
    except urllib.error.HTTPError as err:
        detail = sanitize_error_text(str(err), secrets=(token,))
        if err.code == 403:
            return LogFetchResult(
                status=LogFetchStatus.DENIED_403,
                note=f"log access denied (HTTP 403; token lacks actions log read permission: {detail})",
            )
        if err.code in (404, 410):
            return LogFetchResult(
                status=LogFetchStatus.MISSING_404,
                note=f"log missing or expired (HTTP {err.code})",
            )
        return LogFetchResult(
            status=LogFetchStatus.UNAVAILABLE,
            note=f"log fetch failed (HTTP {err.code}: {detail})",
        )
    except (TimeoutError, socket.timeout):
        return LogFetchResult(
            status=LogFetchStatus.TIMEOUT,
            note=f"log fetch timed out after {timeout:.1f}s within remaining diagnostic budget",
        )
    except urllib.error.URLError as err:
        if isinstance(err.reason, (TimeoutError, socket.timeout)):
            return LogFetchResult(
                status=LogFetchStatus.TIMEOUT,
                note=f"log fetch timed out after {timeout:.1f}s within remaining diagnostic budget",
            )
        detail = sanitize_error_text(str(err), secrets=(token,))
        return LogFetchResult(
            status=LogFetchStatus.UNAVAILABLE,
            note=f"log unavailable: {detail}",
        )
    except (OSError, ValueError, KeyError) as err:
        detail = sanitize_error_text(str(err), secrets=(token,))
        return LogFetchResult(
            status=LogFetchStatus.UNAVAILABLE,
            note=f"log unavailable: {detail}",
        )
    if len(text.encode("utf-8", errors="replace")) >= REPORT.log_bytes:
        return LogFetchResult(
            status=LogFetchStatus.TRUNCATED,
            text=text,
            note=f"log truncated at {REPORT.log_bytes // (1024 * 1024)} MiB",
        )
    return LogFetchResult(status=LogFetchStatus.OK, text=text)


# stringly: edge
def _invoke_fetch(
    fetch: Callable[..., str],
    repository: str,
    job_id: int,
    token: str,
    timeout: float,
) -> str:
    try:
        sig = inspect.signature(fetch)
    except (TypeError, ValueError):
        return fetch(repository, job_id, token)
    params = sig.parameters
    accepts_timeout = "timeout" in params or any(
        p.kind is inspect.Parameter.VAR_KEYWORD for p in params.values()
    )
    if accepts_timeout:
        return fetch(repository, job_id, token, timeout=timeout)
    return fetch(repository, job_id, token)


def _remaining_diagnostic_budget(
    deadline: float | None,
    cleanup_headroom: float,
    *,
    clock: Callable[[], float] | None = None,
) -> float | None:
    if deadline is None:
        return None
    now = time.monotonic() if clock is None else clock()
    return max(0.0, (deadline - now) - cleanup_headroom)


def _render_degraded_explanation(
    *,
    name: str,
    step: str,
    conclusion_label: str,
    url: str,
    note: str,
    log_status: LogFetchStatus,
) -> Explanation:
    where = f"step {step!r}" if step else "unknown step"
    guidance = (
        f"Inspect {where} in the job log: {url}"
        if url
        else f"Inspect {where} in the workflow run."
    )
    link_suffix = f" ({url})" if url else ""
    detail = f"failed at {where} ({note}){link_suffix}"
    return Explanation(
        job=name,
        detail=detail,
        step=step,
        conclusion_label=conclusion_label,
        html_url=url,
        guidance=guidance,
        log_status=log_status,
        rerun=False,
    )


def explain(
    jobs: Sequence[object],
    repository: str,
    token: str,
    *,
    failed: set[str],
    fetch: Callable[..., str] | None = None,
    deadline: float | None = None,
    cleanup_headroom: float = DEFAULT_CLEANUP_HEADROOM_SECONDS,
    per_request_timeout: float = DEFAULT_LOG_TIMEOUT_SECONDS,
    run_id: str = "",
    attempt: str = "",
    server_url: str = "https://github.com",
    clock: Callable[[], float] | None = None,
) -> list[Explanation]:
    """The rendered cause of each failed job, bounded by `deadline`. Never raises."""
    fetch_fn = fetch_log if fetch is None else fetch
    reasons: list[Explanation] = []
    # A job record without an id has no log to read; still preserve known step/URL
    # metadata when present, or leave minimal records unchanged for compat.
    matching = [
        cast(Mapping[str, object], j)
        for j in jobs
        if isinstance(j, Mapping)
        and str(cast(Mapping[str, object], j).get("name", "")) in failed
    ]
    for job in matching[: REPORT.max_jobs]:
        name = str(job.get("name", ""))
        step = failed_step_name(job)
        conclusion_label = str(job.get("conclusion") or "failure")
        url = job_html_url(
            job,
            repository=repository,
            run_id=run_id,
            attempt=attempt,
            server_url=server_url,
        )
        raw_id = job.get("id")
        if raw_id is None:
            if step or url:
                reasons.append(
                    _render_degraded_explanation(
                        name=name,
                        step=step,
                        conclusion_label=conclusion_label,
                        url=url,
                        note="job id unavailable; no log fetch attempted",
                        log_status=LogFetchStatus.UNAVAILABLE,
                    )
                )
            continue

        budget = _remaining_diagnostic_budget(deadline, cleanup_headroom, clock=clock)
        if budget is not None and budget <= MIN_FETCH_BUDGET_SECONDS:
            reasons.append(
                _render_degraded_explanation(
                    name=name,
                    step=step,
                    conclusion_label=conclusion_label,
                    url=url,
                    note="diagnostics skipped: remaining summary deadline exhausted before log fetch",
                    log_status=LogFetchStatus.DEADLINE_EXHAUSTED,
                )
            )
            continue

        timeout = (
            min(per_request_timeout, budget)
            if budget is not None
            else per_request_timeout
        )
        try:
            job_id_int = int(str(raw_id))
        except ValueError:
            reasons.append(
                _render_degraded_explanation(
                    name=name,
                    step=step,
                    conclusion_label=conclusion_label,
                    url=url,
                    note="invalid job id; no log fetch attempted",
                    log_status=LogFetchStatus.UNAVAILABLE,
                )
            )
            continue

        fetched = fetch_log_bounded(
            repository, job_id_int, token, timeout=timeout, fetch=fetch_fn
        )
        if fetched.status not in (LogFetchStatus.OK, LogFetchStatus.TRUNCATED):
            reasons.append(
                _render_degraded_explanation(
                    name=name,
                    step=step,
                    conclusion_label=conclusion_label,
                    url=url,
                    note=fetched.note,
                    log_status=fetched.status,
                )
            )
            continue

        # Strip the known token before any classifier truncates a diagnostic.
        text = (
            fetched.text.replace(token, "[REDACTED]")
            if len(token) >= 4
            else fetched.text
        )
        classified = classify(text, step)
        rendered = sanitize_error_text(classified.render(), secrets=(token,))
        if fetched.status is LogFetchStatus.TRUNCATED:
            rendered = f"{rendered} ({fetched.note})"
        if url:
            rendered = f"{rendered} [{url}]"
        guidance = (
            "Likely infrastructure: re-run the failed jobs."
            if classified.rerun
            else (
                f"Inspect step {step!r} and job log: {url}"
                if step and url
                else (f"Inspect job log: {url}" if url else "Inspect the failing step.")
            )
        )
        reasons.append(
            Explanation(
                job=name,
                detail=rendered,
                step=step,
                conclusion_label=conclusion_label,
                html_url=url,
                guidance=guidance,
                log_status=fetched.status,
                rerun=classified.rerun,
            )
        )
    return reasons
