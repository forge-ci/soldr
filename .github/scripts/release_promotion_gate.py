#!/usr/bin/env python3
"""Verify the run a release promotes its artifacts from (soldr#2469 4.1).

A promotion publishes the exact artifacts an earlier ``auto-release.yml`` run
built and smoked, instead of compiling them again. That is only sound when
the source run is provably that candidate's: this gate requires it to be a
``auto-release.yml`` ``workflow_dispatch`` run in this repository whose
run-name names the same ``candidate_sha``, with every production build and
release-artifact smoke job successful. Anything else refuses the promotion;
nothing is published from an unverified run.
"""

from __future__ import annotations

import argparse
import json
import re
import sys
from collections.abc import Sequence
from dataclasses import dataclass
from enum import Enum
from pathlib import Path
from typing import NamedTuple

_SCRIPTS = Path(__file__).resolve().parent
for _p in (_SCRIPTS, _SCRIPTS.parents[1] / "src"):
    if str(_p) not in sys.path:
        sys.path.insert(0, str(_p))  # pyright: ignore[reportSysPathMutation]
from network_client import (  # noqa: E402  # pylint: disable=wrong-import-position
    HttpClient,
    HttpHeaders,
    HttpRequest,
    NetworkFailure,
    RetryPolicy,
    parse_json_body,
)

from soldr import _env  # noqa: E402  # pylint: disable=wrong-import-position
from soldr._env import EnvKey  # noqa: E402  # pylint: disable=wrong-import-position

STDLIB_PYTHON_FLOOR = (3, 11)
if sys.version_info < STDLIB_PYTHON_FLOOR:  # pragma: no cover - old runner image
    sys.exit(
        f"release_promotion_gate.py needs Python >= "
        f"{'.'.join(map(str, STDLIB_PYTHON_FLOOR))}, got {sys.version.split()[0]}"
    )

HTTP = HttpClient()
# Two reads, after the full-CI gate's 120 s in the same 5-minute job.
GITHUB_POLICY = RetryPolicy(budget_secs=60)
WORKFLOW_PATH = ".github/workflows/auto-release.yml"
SMOKE_PREFIX = "Smoke "
# Only the release-artifact smokes: post-publish checks such as "Smoke
# published Dylint" are skipped on a dry run, which is the run promoted.
SMOKE_MARKER = "release artifacts"
SDIST_JOB_NAME = "Build and smoke PyPI sdist"
SHA = re.compile(r"[0-9a-f]{40}")


class PromotionError(Exception):
    """The source run cannot be promoted."""


@dataclass(frozen=True)
class SourceRun:
    path: str
    event: str
    repository: str
    title: str
    html_url: str


@dataclass(frozen=True)
class SourceJob:
    name: str
    conclusion: str


def required_jobs(jobs: list[SourceJob], build_names: list[str]) -> list[str]:
    """Names of the jobs that must have succeeded: every build, sdist, and smoke."""
    smokes = [
        job.name
        for job in jobs
        if job.name.startswith(SMOKE_PREFIX) and SMOKE_MARKER in job.name
    ]
    return [*build_names, SDIST_JOB_NAME, *smokes]


class _WorkflowEvent(Enum):
    WORKFLOW_DISPATCH = "workflow_dispatch"
    OTHER = "other"


class _JobConclusion(Enum):
    SUCCESS = "success"
    OTHER = "other"


# stringly: edge
def _parse_workflow_event(raw: str) -> _WorkflowEvent:
    return (
        _WorkflowEvent.WORKFLOW_DISPATCH
        if raw == "workflow_dispatch"
        else _WorkflowEvent.OTHER
    )


# stringly: edge
def _parse_job_conclusion(raw: object) -> _JobConclusion:
    return _JobConclusion.SUCCESS if raw == "success" else _JobConclusion.OTHER


def validate(
    run: SourceRun,
    jobs: list[SourceJob],
    *,
    sha: str,
    repository: str,
    build_names: list[str],
) -> None:
    if not SHA.fullmatch(sha):
        raise PromotionError("candidate_sha must be a full lowercase commit SHA")
    if (
        run.path != WORKFLOW_PATH
        or _parse_workflow_event(run.event) is not _WorkflowEvent.WORKFLOW_DISPATCH
    ):
        raise PromotionError(
            f"source run is not a {WORKFLOW_PATH} dispatch: {run.html_url}"
        )
    if run.repository != repository:
        raise PromotionError(
            f"source run belongs to {run.repository}, not {repository}"
        )
    if sha not in run.title.split():
        raise PromotionError(
            f"source run '{run.title}' was not for candidate {sha}: {run.html_url}"
        )
    by_name = {job.name: _parse_job_conclusion(job.conclusion) for job in jobs}
    smokes = [
        job.name
        for job in jobs
        if job.name.startswith(SMOKE_PREFIX) and SMOKE_MARKER in job.name
    ]
    if not smokes:
        raise PromotionError(
            f"source run ran no release-artifact smoke: {run.html_url}"
        )
    failed = [
        name
        for name in required_jobs(jobs, build_names)
        if by_name.get(name) is not _JobConclusion.SUCCESS
    ]
    if failed:
        raise PromotionError(
            f"source run {run.html_url} did not pass: " + ", ".join(sorted(failed))
        )


def get_json(url: str, token: str, *, http: HttpClient = HTTP) -> object:
    request = HttpRequest(
        url,
        headers=HttpHeaders(
            {
                "Accept": "application/vnd.github+json",
                "Authorization": f"Bearer {token}",
            }
        ),
    )
    return parse_json_body(http.fetch(request, policy=GITHUB_POLICY).body).value


class CliArgs(NamedTuple):
    run_id: str
    candidate_sha: str
    repository: str
    build_matrix: str


def parse_cli(argv: Sequence[str] | None) -> CliArgs:
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("--run-id", required=True)
    parser.add_argument("--candidate-sha", required=True)
    parser.add_argument(
        "--repository", default=_env.get(EnvKey.GITHUB_REPOSITORY, "forge-ci/soldr")
    )
    parser.add_argument(
        "--build-matrix",
        required=True,
        help="the release build matrix JSON (release_completeness.py --build-matrix)",
    )
    raw = parser.parse_args(argv)
    return CliArgs(
        run_id=raw.run_id,
        candidate_sha=raw.candidate_sha,
        repository=raw.repository,
        build_matrix=raw.build_matrix,
    )


def main(argv: Sequence[str] | None = None, *, http: HttpClient = HTTP) -> int:
    args = parse_cli(argv)
    token = _env.get(EnvKey.GH_TOKEN) or _env.get(EnvKey.GITHUB_TOKEN) or ""
    api = f"https://api.github.com/repos/{args.repository}/actions/runs/{args.run_id}"
    try:
        raw_run = get_json(api, token, http=http)
        raw_jobs = get_json(f"{api}/jobs?per_page=100", token, http=http)
    except NetworkFailure as error:
        print(f"::error::cannot read the source run: {error}", file=sys.stderr)
        return 1
    if not isinstance(raw_run, dict) or not isinstance(raw_jobs, dict):
        raise SystemExit("unexpected GitHub API response")
    run = SourceRun(
        path=str(raw_run.get("path", "")),
        event=str(raw_run.get("event", "")),
        repository=str(raw_run.get("repository", {}).get("full_name", "")),
        title=str(raw_run.get("display_title", "")),
        html_url=str(raw_run.get("html_url", "")),
    )
    jobs = [
        SourceJob(str(job.get("name", "")), str(job.get("conclusion") or ""))
        for job in raw_jobs.get("jobs", [])
    ]
    build_names = [str(row["name"]) for row in json.loads(args.build_matrix)]
    try:
        validate(
            run,
            jobs,
            sha=args.candidate_sha,
            repository=args.repository,
            build_names=build_names,
        )
    except PromotionError as error:
        print(f"::error::promotion refused: {error}", file=sys.stderr)
        return 1
    print(f"promotion source verified for {args.candidate_sha}: {run.html_url}")
    return 0


if __name__ == "__main__":
    sys.exit(main())
