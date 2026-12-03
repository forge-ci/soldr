"""Contract for Dell routing and platform-specific hosted runners."""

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
    return f"${{{{ vars.{var} != '' && {SAME_REPO} && fromJSON(vars.{var}) || 'ubuntu-24.04' }}}}"


QUICK = fleet_runs_on("FORGE_QUICK_LABELS")
POOL = (
    "${{ vars.FORGE_POOL_LABELS != '' && vars.FORGE_POOL_MODE != 'hosted'"
    f" && {SAME_REPO} && needs.fleet.outputs.pool-unavailable != 'true'"
    " && fromJSON(vars.FORGE_POOL_LABELS) || 'ubuntu-24.04' }}"
)

EXPECTED = {
    "ci.yml": {
        "cancel-superseded": QUICK,
        "ci-mode": QUICK,
        "path-selection": QUICK,
        "lint-docs": QUICK,
        "lint": POOL,
        "signed-lint": POOL,
        "python-tests": POOL,
        "windows-e2e-policy": QUICK,
        "e2e-cross-bootstrap-soldr": POOL,
        "wheel-cross-policy": QUICK,
        "reld-dogfood-proof-linux": POOL,
        "full-coverage": POOL,
        "ci-summary": POOL,
        "cancel-on-bootstrap-failure": QUICK,
        "cancel-on-e2e-linux-x64-failure": QUICK,
        "queue-cache-janitor": QUICK,
    },
    "auto-release.yml": {
        "prepare": POOL,
        "full_ci_gate": POOL,
        "release_execution_contract": QUICK,
        "publish": POOL,
        "verify_github_release": POOL,
        "publish-pypi": POOL,
        "publish-npm": POOL,
        "release-completeness": POOL,
        "dev_gate": QUICK,
        "dev_publish": POOL,
    },
    "benchmark-stats.yml": {
        "gate": QUICK,
        "benchmark": POOL,
        "deploy-pages": POOL,
    },
    "cache-budget.yml": {
        "queue-cache-sweep": QUICK,
        "closed-pr-cleanup": QUICK,
    },
    "cross-compile-stress.yml": {
        "resolve-matrix": QUICK,
    },
    "macos-universal2-probe.yml": {
        "run-on-macos-x64": POOL,
    },
    "perf-cold-warm.yml": {
        "purge-demo-caches": QUICK,
    },
    "perf-matrix.yml": {
        "gate": QUICK,
        "setup": QUICK,
    },
    "settings-audit.yml": {
        "audit": QUICK,
    },
    "windows-guest-probe.yml": {
        "guest": POOL,
        "restore": POOL,
        "delete-disk": QUICK,
    },
    "ci-pre.yml": {
        "cache-janitor": QUICK,
        "cache-budget": QUICK,
    },
}


def _jobs(name: str) -> dict:
    return yaml.safe_load((WORKFLOWS / name).read_text(encoding="utf-8"))["jobs"]


def test_literal_linux_runners_are_reserved_for_hosted_jobs() -> None:
    # forge-ci/ci.yml#626: zero Linux x64 jobs across all workflows are
    # hardcoded to GitHub's hosted ubuntu-24.04 / ubuntu-latest queue; every
    # Linux x64 job routes through FORGE_POOL_LABELS or FORGE_QUICK_LABELS
    # with ubuntu-24.04 fallback only for forks, hosted kill-switch, or outage.
    for workflow in sorted(WORKFLOWS.glob("*.yml")):
        actual = {
            job_id
            for job_id, job in _jobs(workflow.name).items()
            if job.get("runs-on") in ("ubuntu-24.04", "ubuntu-latest")
        }
        assert actual == set(), workflow.name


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
            # forge-quick containers enforce a 256 MiB cgroup memory ceiling
            # (pre-kill at 85%). Every checkout must be sparse so git never
            # materializes all ~4,800 repo files and trips the OOM watchdog.
            for step in job.get("steps", []):
                uses = str(step.get("uses") or "")
                if uses.startswith("actions/checkout@"):
                    params = step.get("with") or {}
                    assert params.get("sparse-checkout"), (workflow, job_id, step)


def _needs(job: dict) -> list[str]:
    needs = job.get("needs") or []
    return [needs] if isinstance(needs, str) else list(needs)


def test_dell_pool_availability_is_probed_once_by_a_shared_selector() -> None:
    selector = _jobs("_ci-cross-build-linux.yml")["fleet"]
    assert selector["runs-on"] == QUICK
    assert selector["timeout-minutes"] <= 2
    assert selector["continue-on-error"] is True
    assert selector["outputs"]["pool-unavailable"] == (
        "${{ steps.route.outputs.pool-unavailable }}"
    )
    route = next(step for step in selector["steps"] if step.get("id") == "route")
    assert "fleet_route.py" in route["run"]
    assert SAME_REPO in route["if"]
    assert "vars.FORGE_POOL_MODE != 'hosted'" in route["if"]
    assert "vars.FORGE_POOL_LABELS != ''" in route["if"]


def test_all_direct_pool_jobs_read_dispatcher_availability() -> None:
    for workflow in sorted(WORKFLOWS.glob("*.yml")):
        jobs = _jobs(workflow.name)
        for name, job in jobs.items():
            runs_on = job.get("runs-on")
            if (
                not isinstance(runs_on, str)
                or "fromJSON(vars.FORGE_POOL_LABELS)" not in runs_on
            ):
                continue
            assert SAME_REPO in runs_on, (workflow.name, name)
            assert "vars.FORGE_POOL_MODE != 'hosted'" in runs_on, (workflow.name, name)
            assert "vars.FORGE_POOL_LABELS != ''" in runs_on, (workflow.name, name)
            assert "pool-unavailable" in runs_on or "pool_unavailable" in runs_on
            if "needs.fleet.outputs.pool-unavailable" in runs_on:
                assert "fleet" in _needs(job)
                if workflow.name == "_ci-cross-build-linux.yml":
                    continue
                assert (
                    jobs["fleet"]["uses"]
                    == "./.github/workflows/_ci-cross-build-linux.yml"
                )
                assert jobs["fleet"]["with"] == {"route_only": True}


@pytest.mark.parametrize(
    ("workflow", "job_id"),
    [
        (w, j)
        for w, jobs in sorted(EXPECTED.items())
        for j, r in sorted(jobs.items())
        if r == POOL
    ],
)
def test_pool_jobs_read_the_selector(workflow: str, job_id: str) -> None:
    assert "fleet" in _needs(_jobs(workflow)[job_id])


def test_ci_pre_has_no_pool_jobs() -> None:
    # ci-pre waits on nothing in ci.yml (zackees/ci.yml#23). Its only pool
    # job (the retired ci-attestations publisher) took a selector copy; the
    # remaining cache-control jobs all run on forge-quick.
    assert "fleet" not in _jobs("ci-pre.yml")
    assert "needs" not in _jobs("ci.yml")["ci-pre"]
