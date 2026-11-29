"""Every Linux job in ci.yml and ci-pre.yml runs on the forge-ci fleet.

Owner directive 2026-11-29: gating jobs sat queued on busy GitHub-hosted
`ubuntu-24.04` runners while the Dells were idle. Each Linux job goes through
one kill-switch expression:

* `forge-quick` (FORGE_QUICK_LABELS): tiny orchestration jobs that meet
  ci.yml RUN-004 (timeout <= 2, allowlisted actions, no container);
* `forge-pool` (FORGE_POOL_LABELS): everything else (the Dell runner image
  mirrors hosted Ubuntu: sudo, docker, uv, python3).

Unsetting the variable sends the jobs back to hosted runners, and a fork PR
always stays hosted: self-hosted runners never run untrusted fork code.
"""

from __future__ import annotations

from pathlib import Path

import pytest
import yaml

WORKFLOWS = Path(__file__).resolve().parents[1] / ".github" / "workflows"

SAME_REPO = (
    "(github.event_name != 'pull_request'"
    " || github.event.pull_request.head.repo.full_name == github.repository)"
)


def fleet_runs_on(var: str) -> str:
    return (
        f"${{{{ vars.{var} != '' && {SAME_REPO}"
        f" && fromJSON(vars.{var}) || 'ubuntu-24.04' }}}}"
    )


QUICK = fleet_runs_on("FORGE_QUICK_LABELS")
POOL = fleet_runs_on("FORGE_POOL_LABELS")

EXPECTED = {
    "ci.yml": {
        "cancel-superseded": POOL,
        "ci-mode": POOL,
        "path-selection": POOL,
        "lint-docs": QUICK,
        "lint": POOL,
        "windows-e2e-policy": POOL,
        "e2e-cross-bootstrap-soldr": POOL,
        "wheel-cross-policy": POOL,
        "reld-dogfood-proof-linux": POOL,
        "full-coverage": POOL,
        "ci-summary": POOL,
        "cancel-on-bootstrap-failure": QUICK,
        "cancel-on-e2e-linux-x64-failure": QUICK,
        "queue-cache-janitor": POOL,
    },
    "ci-pre.yml": {
        "cache-janitor": QUICK,
        "cache-budget": QUICK,
        "attestations": POOL,
    },
}


def _jobs(name: str) -> dict:
    return yaml.safe_load((WORKFLOWS / name).read_text(encoding="utf-8"))["jobs"]


@pytest.mark.parametrize("workflow", sorted(EXPECTED))
def test_no_linux_job_is_pinned_to_a_hosted_runner(workflow: str) -> None:
    for job_id, job in _jobs(workflow).items():
        runs_on = job.get("runs-on")
        if isinstance(runs_on, str) and runs_on.startswith("ubuntu-"):
            pytest.fail(f"{workflow}:{job_id} is pinned to hosted {runs_on}")


@pytest.mark.parametrize(
    ("workflow", "job_id"),
    [(w, j) for w, jobs in sorted(EXPECTED.items()) for j in sorted(jobs)],
)
def test_linux_job_routes_through_its_fleet_kill_switch(
    workflow: str, job_id: str
) -> None:
    assert _jobs(workflow)[job_id]["runs-on"] == EXPECTED[workflow][job_id]


def test_quick_jobs_fit_the_forge_quick_budget() -> None:
    for workflow, jobs in EXPECTED.items():
        for job_id, runs_on in jobs.items():
            if runs_on != QUICK:
                continue
            job = _jobs(workflow)[job_id]
            assert job["timeout-minutes"] <= 2, (workflow, job_id)
            assert "container" not in job and "services" not in job
