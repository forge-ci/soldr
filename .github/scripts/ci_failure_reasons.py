#!/usr/bin/env python3
"""Name *why* each failed CI job failed, in one line a human can act on.

`CI summary` used to report only ``job 'Linux x64 / ...' concluded failure``.
The cause sat 5,000-10,000 lines deep in that job's log, so a PR that failed
on a known-flaky test, a stalled soldr daemon or a restarted runner looked the
same as one with a real regression, and nobody re-ran it (2026-12-04: nine
soldr PRs sat red overnight). This module reads each failed job's log and
returns the decisive line: the failing tests, the infrastructure condition, or
the compile error.

It is diagnostic only. It never changes the summary's verdict, and any error
while fetching or parsing a log degrades to the failed step's name.
"""

from __future__ import annotations

import re
import urllib.request
from dataclasses import dataclass

# Strip ANSI colour and the leading Actions timestamp from each log line.
_ANSI = re.compile(r"\x1b\[[0-9;]*m")
_STAMP = re.compile(r"^\d{4}-\d\d-\d\dT[\d:.]+Z ?")
# nextest result lines: "FAIL [  58.111s] (2829/4903) soldr-cli::broker mod::test"
_NEXTEST = re.compile(
    r"\b(FAIL|TIMEOUT|SIGSEGV|SIGABRT|SIGKILL) \[[^\]]*\] (?:\([\d/]+\) )?(\S+(?: \S+)?)"
)
_MAX_TESTS = 5
_MAX_JOBS = 6
_LOG_BYTES = 64 * 1024 * 1024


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
    """The rendered cause of one failed job."""

    job: str
    reason: str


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
_JOB_WIDE = 2


def _lines(text: str) -> list[str]:
    return [_STAMP.sub("", _ANSI.sub("", line)) for line in text.splitlines()]


def failed_tests(lines: list[str]) -> list[str]:
    """Distinct failing test names in first-seen order (nextest prints each twice)."""
    seen: dict[str, str] = {}
    for line in lines:
        match = _NEXTEST.search(line)
        if match and match.group(2) not in seen:
            seen[match.group(2)] = match.group(1)
    return [
        f"{name} ({kind})" if kind != "FAIL" else name for name, kind in seen.items()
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
    shown = ", ".join(tests[:_MAX_TESTS])
    more = f" and {len(tests) - _MAX_TESTS} more" if len(tests) > _MAX_TESTS else ""
    return Reason(
        f"{len(tests)} test(s) failed",
        f"{shown}{more}. Compare against main by test name; load-sensitive "
        "tests are tracked in soldr#4587",
        False,
    )


def _fallback(lines: list[str], failed_step: str) -> Reason:
    for line in lines:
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


def failed_step_name(job: dict) -> str:
    for step in job.get("steps") or []:
        if step.get("conclusion") == "failure":
            return str(step.get("name", ""))
    return ""


class _NoAuthRedirect(urllib.request.HTTPRedirectHandler):
    """Job logs redirect to signed blob storage, which rejects a Bearer token."""

    def redirect_request(self, req, fp, code, msg, headers, newurl):
        new = super().redirect_request(req, fp, code, msg, headers, newurl)
        if new is not None:
            new.remove_header("Authorization")
        return new


def fetch_log(repository: str, job_id: int, token: str) -> str:
    request = urllib.request.Request(
        f"https://api.github.com/repos/{repository}/actions/jobs/{job_id}/logs",
        headers={
            "Accept": "application/vnd.github+json",
            "Authorization": f"Bearer {token}",
            "X-GitHub-Api-Version": "2022-11-28",
        },
    )
    opener = urllib.request.build_opener(_NoAuthRedirect)
    with opener.open(request, timeout=30) as response:
        return response.read(_LOG_BYTES).decode("utf-8", errors="replace")


def explain(
    jobs: list[dict], repository: str, token: str, *, failed: set[str], fetch=fetch_log
) -> list[Explanation]:
    """The rendered cause of each failed job. Never raises."""
    reasons: list[Explanation] = []
    # A job record without an id has no log to read; leave its line as is.
    for job in [j for j in jobs if j.get("name") in failed and "id" in j][:_MAX_JOBS]:
        name = str(job.get("name"))
        step = failed_step_name(job)
        try:
            reasons.append(
                Explanation(
                    name,
                    classify(fetch(repository, int(job["id"]), token), step).render(),
                )
            )
        except (OSError, ValueError, KeyError) as error:
            where = f"step {step!r}" if step else "unknown step"
            reasons.append(
                Explanation(name, f"failed at {where} (log unavailable: {error})")
            )
    return reasons
