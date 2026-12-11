"""Contract for Dell routing and platform-specific hosted runners (soldr#4653)."""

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
# uv seeded in the forge-quick image tool cache (soldrix image/quick).
FORGE_QUICK_UV = "0.13.7"
ROUTED = "${{ fromJSON(needs.route.outputs.runs-on || '\"ubuntu-24.04\"') }}"
# soldr#4624: full-coverage falls back to hosted ubuntu-24.04 once any need
# failed or was cancelled so a dead run cannot stall in the forge pool queue.
ROUTED_WHEN_GREEN = (
    "${{ !contains(needs.*.result, 'failure') && !contains(needs.*.result, 'cancelled')"
    " && fromJSON(needs.route.outputs.runs-on || '\"ubuntu-24.04\"') || 'ubuntu-24.04' }}"
)
ROUTED_LINT = "${{ fromJSON(needs.lint-pool.outputs.runs-on || needs.route.outputs.runs-on || '\"ubuntu-24.04\"') }}"

EXPECTED = {
    "ci.yml": {
        "route": QUICK,
        "cancel-superseded": QUICK,
        "ci-mode": QUICK,
        "path-selection": QUICK,
        "lint-docs": QUICK,
        "lint-pool": QUICK,
        "lint": ROUTED_LINT,
        "signed-lint": ROUTED,
        "python-tests": ROUTED,
        "windows-e2e-policy": QUICK,
        "e2e-cross-bootstrap-soldr": ROUTED,
        "wheel-cross-policy": QUICK,
        "reld-dogfood-proof-linux": ROUTED,
        "full-coverage": ROUTED_WHEN_GREEN,
        "ci-summary": ROUTED,
        "cancel-on-bootstrap-failure": QUICK,
        "cancel-on-e2e-linux-x64-failure": QUICK,
        "queue-cache-janitor": QUICK,
    },
    "auto-release.yml": {
        "prepare": ROUTED,
        "full_ci_gate": ROUTED,
        "build_sdist": ROUTED,
        "release_execution_contract": QUICK,
        "publish": ROUTED,
        "verify_github_release": ROUTED,
        "publish-pypi": ROUTED,
        "publish-npm": ROUTED,
        "release-completeness": ROUTED,
        "dev_gate": QUICK,
        "dev_build": ROUTED,
        "dev_publish": ROUTED,
    },
    "benchmark-stats.yml": {
        "gate": QUICK,
        "benchmark": ROUTED,
        "deploy-pages": ROUTED,
    },
    "cache-budget.yml": {
        "queue-cache-sweep": QUICK,
        "closed-pr-cleanup": QUICK,
    },
    "cross-compile-stress.yml": {
        "resolve-matrix": QUICK,
    },
    "macos-universal2-probe.yml": {
        "run-on-macos-x64": ROUTED,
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
        "guest": ROUTED,
        "restore": ROUTED,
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
    # Linux x64 job routes through the unified `route` job or FORGE_QUICK_LABELS.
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
def test_linux_job_routes_through_the_unified_router(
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
                # The image seeds uv 0.13.7; an unpinned setup-uv downloads the
                # latest uv and peaks past the memguard pre-kill (soldr v0.9.67
                # release run 48669463001).
                if uses.startswith("astral-sh/setup-uv@"):
                    params = step.get("with") or {}
                    assert str(params.get("version")) == FORGE_QUICK_UV, (
                        workflow,
                        job_id,
                        step,
                    )


def _needs(job: dict) -> list[str]:
    needs = job.get("needs") or []
    return [needs] if isinstance(needs, str) else list(needs)


def test_reusable_router_runs_forge_route_on_forge_quick() -> None:
    selector = _jobs("_ci-cross-build-linux.yml")["route"]
    assert selector["runs-on"] == QUICK
    assert selector["timeout-minutes"] <= 2
    assert selector["continue-on-error"] is True
    assert "container" not in selector and "services" not in selector
    assert "runs-on" in selector["outputs"]
    checkout = next(
        step
        for step in selector["steps"]
        if str(step.get("uses", "")).startswith("actions/checkout@")
    )
    assert (
        checkout["uses"] == "actions/checkout@3d3c42e5aac5ba805825da76410c181273ba90b1"
    )
    policy = next(step for step in selector["steps"] if step.get("id") == "policy")
    assert "forge_route.py" in policy["run"]


def test_ci_yml_route_job_and_just_in_time_lint_lease() -> None:
    jobs = _jobs("ci.yml")
    assert "fleet" not in jobs
    router = jobs["route"]
    assert router["runs-on"] == QUICK
    assert router["timeout-minutes"] <= 2
    assert router["continue-on-error"] is True
    assert "container" not in router and "services" not in router
    checkout = next(
        step
        for step in router["steps"]
        if str(step.get("uses", "")).startswith("actions/checkout@")
    )
    assert (
        checkout["uses"] == "actions/checkout@3d3c42e5aac5ba805825da76410c181273ba90b1"
    )
    policy = next(step for step in router["steps"] if step.get("id") == "policy")
    assert "forge_route.py" in policy["run"]
    # Lint's short-lived Signal lease must be reserved just-in-time after
    # ci-mode + path-selection, not in `route`, or it expires before Lint starts.
    assert not any(step.get("id") == "lint" for step in router["steps"])
    lint_pool = jobs["lint-pool"]
    assert lint_pool["runs-on"] == QUICK
    assert lint_pool["timeout-minutes"] <= 2
    assert lint_pool["continue-on-error"] is True
    assert lint_pool["permissions"]["id-token"] == "write"
    assert {"route", "ci-mode", "path-selection"} <= set(_needs(lint_pool))
    lint_step = next(step for step in lint_pool["steps"] if step.get("id") == "lint")
    assert (
        lint_step["uses"]
        == "forge-ci/ci.yml/actions/pool-select@52f6ada3ed0cb8622e31f1a16d506fb853b731b0"
    )
    assert lint_step["if"] == "${{ needs.route.outputs.lease-eligible == 'true' }}"
    assert "lint-pool" in _needs(jobs["lint"])


def test_no_workflow_has_inline_forge_pool_labels_runs_on_expressions() -> None:
    # soldr#4653 Phase 2: all inline `fromJSON(vars.FORGE_POOL_LABELS)` runs-on
    # expressions are replaced by `fromJSON(needs.route.outputs.<key>)`.
    for workflow in sorted(WORKFLOWS.glob("*.yml")):
        jobs = _jobs(workflow.name)
        for name, job in jobs.items():
            runs_on = job.get("runs-on")
            if isinstance(runs_on, str):
                assert "fromJSON(vars.FORGE_POOL_LABELS)" not in runs_on, (
                    workflow.name,
                    name,
                )
            if isinstance(runs_on, str) and "needs.route.outputs." in runs_on:
                assert "route" in _needs(job), (workflow.name, name)
                if workflow.name in ("ci.yml", "_ci-cross-build-linux.yml"):
                    continue
                assert (
                    jobs["route"]["uses"]
                    == "./.github/workflows/_ci-cross-build-linux.yml"
                )
                assert jobs["route"]["with"] == {"route_only": True}


@pytest.mark.parametrize(
    ("workflow", "job_id"),
    [
        (w, j)
        for w, jobs in sorted(EXPECTED.items())
        for j, r in sorted(jobs.items())
        if r in (ROUTED, ROUTED_LINT)
    ],
)
def test_routed_jobs_depend_on_route(workflow: str, job_id: str) -> None:
    assert "route" in _needs(_jobs(workflow)[job_id])


def test_ci_pre_has_no_route_job() -> None:
    # ci-pre waits on nothing in ci.yml (zackees/ci.yml#23).
    assert "route" not in _jobs("ci-pre.yml")
    assert "fleet" not in _jobs("ci-pre.yml")
    assert "needs" not in _jobs("ci.yml")["ci-pre"]
