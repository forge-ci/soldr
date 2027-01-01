#!/usr/bin/env python3
"""Require successful full CI for the exact release candidate before building."""

from __future__ import annotations

import argparse
import asyncio
import math
import re
import subprocess
import sys
from collections.abc import Sequence
from pathlib import Path
from typing import Any, NamedTuple, cast

# Dependency-free typed Git client also works when invoked by absolute path.
_BOOT_ROOT = Path(__file__).resolve().parents[2]
for _p in (Path(__file__).resolve().parent, _BOOT_ROOT / "src", _BOOT_ROOT / "ci"):
    if str(_p) not in sys.path:
        sys.path.insert(0, str(_p))
# pylint: disable-next=wrong-import-position,wrong-import-order
from _ci_domain import (  # noqa: E402
    GitHubEvent,
    JobConclusion,
    JobStatus,
    parse_github_event,
    parse_job_conclusion,
    parse_job_status,
)
from _tools import (  # noqa: E402  # pylint: disable=wrong-import-position
    AsyncGitClient,
    AsyncGitError,
    AsyncGitOptions,
    AsyncGitRemoteClient,
    OptionalLocks,
    RefSpec,
    RemoteName,
    Revision,
)
from network_client import (  # noqa: E402  # pylint: disable=wrong-import-position
    HttpClient,
    HttpHeaders,
    HttpRequest,
    RetryPolicy,
    parse_json_body,
)

from soldr import _env  # noqa: E402  # pylint: disable=wrong-import-position
from soldr._env import EnvKey  # noqa: E402  # pylint: disable=wrong-import-position

STDLIB_PYTHON_FLOOR = (3, 11)
if sys.version_info < STDLIB_PYTHON_FLOOR:  # pragma: no cover - old runner image
    sys.exit(
        f"release_full_ci_gate.py needs Python >= "
        f"{'.'.join(map(str, STDLIB_PYTHON_FLOOR))}, got {sys.version.split()[0]}"
    )


class GateError(RuntimeError):
    """Release candidate has no acceptable full-CI proof."""


class JsonObject(dict[str, Any]):
    """A GitHub API object (PY-002)."""


MAIN_BRANCH = "main"
HTTP = HttpClient()
# The run and every page of its jobs share this. The promotion gate runs in the
# same 5-minute job, so both must fit.
PROOF_BUDGET_SECS = 120.0


def validate(run: dict, jobs: list[dict], *, sha: str, repository: str) -> None:
    if not re.fullmatch(r"[0-9a-f]{40}", sha):
        raise GateError("candidate_sha must be a full lowercase commit SHA")
    workflow_path = str(run.get("path", "")).split("@", 1)[0]
    if (
        parse_github_event(run.get("event")) is not GitHubEvent.WORKFLOW_DISPATCH
        or workflow_path != ".github/workflows/ci.yml"
    ):
        raise GateError("proof must be an explicit CI workflow_dispatch run")
    if run.get("repository", {}).get("full_name") != repository:
        raise GateError("CI run belongs to another repository")
    if run.get("head_branch") != MAIN_BRANCH:
        raise GateError("CI proof must run from the main workflow branch")
    # Dispatch runs can be started from main after its tip has advanced. The
    # CI run-name records candidate_sha, and ci-mode verifies its checkout.
    if run.get("display_title") != f"CI full {sha}":
        raise GateError("CI dispatch candidate SHA does not match release candidate")
    run_status = parse_job_status(run.get("status"))
    run_conclusion = parse_job_conclusion(run.get("conclusion"))
    run_green = (
        run_status is JobStatus.COMPLETED and run_conclusion is JobConclusion.SUCCESS
    )
    if not run_green and run_conclusion not in (
        JobConclusion.NONE,
        JobConclusion.CANCELLED,
    ):
        raise GateError("full CI run has not completed successfully")
    check_jobs(jobs, run_green=run_green)


# Jobs whose outcome never gates a release. ci-pre.yml's Cache janitor holds a
# repo-wide job-level concurrency group; GitHub cancels its *pending* instance
# ("higher priority waiting request for cache-janitor exists"), which concludes
# an otherwise green run `cancelled` (run 46265845489), or leaves it queued.
NON_GATING_JOBS = frozenset({"CI Pre / Cache janitor"})
REQUIRED_JOBS = ("CI mode", "Full coverage")
PASSING_CONCLUSIONS = frozenset({JobConclusion.SUCCESS, JobConclusion.SKIPPED})


def check_jobs(jobs: list[dict], *, run_green: bool) -> None:
    """Raise unless the jobs prove a full run.

    A run that is not itself green (cancelled, or still waiting) is accepted
    only when every job outside NON_GATING_JOBS completed success or skipped.
    """
    for name in REQUIRED_JOBS:
        matches = [job for job in jobs if job.get("name") == name]
        if (
            len(matches) != 1
            or parse_job_status(matches[0].get("status")) is not JobStatus.COMPLETED
            or parse_job_conclusion(matches[0].get("conclusion"))
            is not JobConclusion.SUCCESS
        ):
            raise GateError(
                f"required CI job {name} is missing, skipped, or unsuccessful"
            )
    if run_green:
        return
    for job in jobs:
        if job.get("name") in NON_GATING_JOBS:
            continue
        if (
            parse_job_status(job.get("status")) is not JobStatus.COMPLETED
            or parse_job_conclusion(job.get("conclusion")) not in PASSING_CONCLUSIONS
        ):
            raise GateError(
                f"full CI run is not green: gating job {job.get('name')} is "
                f"{job.get('status')}/{job.get('conclusion')}"
            )


def jobs_prove_full_ci(jobs: list[dict]) -> bool:
    """True when `jobs` of a non-green run still prove full CI (ci/release.py)."""
    try:
        check_jobs(jobs, run_green=False)
    except GateError:
        return False
    return True


def get_json(
    url: str, token: str, *, deadline: float = math.inf, http: HttpClient = HTTP
) -> JsonObject:
    request = HttpRequest(
        url,
        headers=HttpHeaders(
            {
                "Authorization": f"Bearer {token}",
                "Accept": "application/vnd.github+json",
            }
        ),
    )
    policy = RetryPolicy(timeout_secs=20, budget_secs=PROOF_BUDGET_SECS)
    response = http.fetch(request, policy=policy, deadline=deadline)
    document = parse_json_body(response.body).value
    if not isinstance(document, dict):
        raise GateError("unexpected GitHub API response")
    return cast(JsonObject, document)


async def verify_candidate(sha: str) -> None:
    if not re.fullmatch(r"[0-9a-f]{40}", sha):
        raise GateError("candidate_sha must be a full lowercase commit SHA")
    repo = Path.cwd()
    git = AsyncGitClient(repo, AsyncGitOptions(locks=OptionalLocks.GIT_DEFAULT))
    try:
        head = await git.rev_parse(Revision("HEAD"))
    except AsyncGitError as exc:
        raise subprocess.CalledProcessError(
            exc.returncode or 1, ["rev-parse", "HEAD"], stderr=exc.detail
        ) from exc
    if head != sha:
        raise GateError("checked-out candidate does not match candidate_sha")
    fetch_out = await AsyncGitRemoteClient(repo).fetch_ref(
        RemoteName("origin"), RefSpec("main"), no_tags=False, quiet=False
    )
    if fetch_out.returncode != 0:
        raise subprocess.CalledProcessError(
            fetch_out.returncode or 1,
            ["fetch", "origin", "main"],
            output=fetch_out.stdout.decode("utf-8", errors="replace"),
            stderr=fetch_out.stderr.decode("utf-8", errors="replace"),
        )
    if not await git.is_ancestor(Revision(sha), Revision("origin/main")):
        raise GateError("candidate is not a merged commit reachable from main")


class _CliArgs(NamedTuple):
    candidate_sha: str
    ci_run_id: int | None
    repository: str | None
    verify_candidate: bool


def _parse_cli_args(
    parser: argparse.ArgumentParser, argv: Sequence[str] | None
) -> _CliArgs:
    raw = parser.parse_args(argv)
    if (
        not isinstance(raw.candidate_sha, str)
        or not isinstance(raw.ci_run_id, int | None)
        or not isinstance(raw.repository, str | None)
        or not isinstance(raw.verify_candidate, bool)
    ):
        raise ValueError("Invalid parsed command-line arguments")
    return _CliArgs(
        candidate_sha=raw.candidate_sha,
        ci_run_id=raw.ci_run_id,
        repository=raw.repository,
        verify_candidate=raw.verify_candidate,
    )


def main(argv: Sequence[str] | None = None, *, http: HttpClient = HTTP) -> int:
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--candidate-sha", required=True)
    parser.add_argument("--ci-run-id", type=int)
    parser.add_argument("--repository")
    parser.add_argument("--verify-candidate", action="store_true")
    args = _parse_cli_args(parser, argv)
    if args.verify_candidate:
        asyncio.run(verify_candidate(args.candidate_sha))
        return 0
    if not args.repository or args.ci_run_id is None:
        raise GateError("ci_run_id and repository are required for CI proof")
    if not re.fullmatch(r"[0-9a-f]{40}", args.candidate_sha):
        raise GateError("candidate_sha must be a full lowercase commit SHA")
    if args.ci_run_id <= 0:
        raise GateError("ci_run_id must be positive")
    token = _env.require(EnvKey.GH_TOKEN)
    base = (
        f"https://api.github.com/repos/{args.repository}/actions/runs/{args.ci_run_id}"
    )
    deadline = http.monotonic() + PROOF_BUDGET_SECS
    run = get_json(base, token, deadline=deadline, http=http)
    jobs = []
    page = 1
    while True:
        response = get_json(
            f"{base}/jobs?filter=latest&per_page=100&page={page}",
            token,
            deadline=deadline,
            http=http,
        )
        batch = response["jobs"]
        jobs.extend(batch)
        if len(batch) < 100:
            break
        page += 1
    validate(run, jobs, sha=args.candidate_sha, repository=args.repository)
    print(f"Full coverage verified for {args.candidate_sha}: {run['html_url']}")
    return 0


if __name__ == "__main__":
    try:
        raise SystemExit(main())
    except (GateError, KeyError, OSError, ValueError) as exc:
        raise SystemExit(f"release full-CI gate failed: {exc}") from exc
