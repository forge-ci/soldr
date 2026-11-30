"""Pin the history each pool job fetches for its soldr checkout.

A full-history checkout of forge-ci/soldr is ~105 MB over 142 branches. On the
Dell runners' ~1 MB/s GitHub link that took 64 s idle and 2-3.5 min under a
backlog, which timed out `Publish ci-attestations` (then capped at 2 min).

These jobs need commit/tree history (merge base, trailers, first parents,
`git diff --name-only base...head`) but almost no file contents, so they use a
blobless partial clone: full commit and tree history (~8 MB), blobs fetched
lazily only when a script reads one.
"""

from __future__ import annotations

from pathlib import Path

import pytest
import yaml

WORKFLOWS = Path(__file__).resolve().parents[1] / ".github" / "workflows"

# (workflow, job id) -> the first actions/checkout step must be this.
BLOBLESS_JOBS = [
    ("ci.yml", "ci-mode"),
    ("ci.yml", "path-selection"),
    ("ci.yml", "lint"),
    ("ci-pre.yml", "attestations"),
]


def _job(workflow: str, job_id: str) -> dict:
    document = yaml.safe_load((WORKFLOWS / workflow).read_text(encoding="utf-8"))
    return document["jobs"][job_id]


def _repo_checkout(job: dict) -> dict:
    checkouts = [s for s in job["steps"] if "actions/checkout@" in s.get("uses", "")]
    return checkouts[0]["with"]


@pytest.mark.parametrize(("workflow", "job_id"), BLOBLESS_JOBS)
def test_history_jobs_use_a_blobless_partial_clone(workflow: str, job_id: str) -> None:
    with_ = _repo_checkout(_job(workflow, job_id))
    assert "repository" not in with_, (workflow, job_id)
    assert with_.get("fetch-depth") == 0, (workflow, job_id)
    assert with_.get("filter") == "blob:none", (workflow, job_id)


@pytest.mark.parametrize(
    ("workflow", "job_id"),
    [
        ("ci.yml", "ci-mode"),
        ("ci.yml", "path-selection"),
        ("ci-pre.yml", "attestations"),
    ],
)
def test_history_jobs_keep_credentials_out_of_the_checkout(
    workflow: str, job_id: str
) -> None:
    assert _repo_checkout(_job(workflow, job_id))["persist-credentials"] is False


def test_attestation_publisher_has_headroom_for_a_slow_link() -> None:
    assert 5 <= _job("ci-pre.yml", "attestations")["timeout-minutes"] <= 8
