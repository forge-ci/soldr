"""Contract for Dell routing and platform-specific hosted runners (soldr#4653)."""

from __future__ import annotations

from pathlib import Path

import pytest
import yaml

WORKFLOWS = Path(__file__).resolve().parents[1] / ".github" / "workflows"

SAME_REPO = (
    "((!github.base_ref && !github.event.pull_request)"
    " || github.event.pull_request.head.repo.full_name == github.repository)"
)


def fleet_runs_on(var: str) -> str:
    return f"${{{{ vars.{var} != '' && {SAME_REPO} && fromJSON(vars.{var}) || 'ubuntu-24.04' }}}}"


QUICK = fleet_runs_on("FORGE_QUICK_LABELS")
# uv seeded in the forge-quick image tool cache (soldrix image/quick).
FORGE_QUICK_UV = "0.13.7"
ROUTED = "${{ fromJSON(needs.route.outputs.runs-on || '\"ubuntu-24.04\"') }}"
ROUTED_QUICK = (
    "${{ fromJSON(needs.route.outputs.quick-runs-on || '\"ubuntu-24.04\"') }}"
)
PLAN_ROUTED_QUICK = (
    "${{ fromJSON(needs.plan.outputs.quick-runs-on || '\"ubuntu-24.04\"') }}"
)
# soldr#4624, soldr#5011: always() jobs fall back to hosted ubuntu-24.04 once
# any need failed or was cancelled so a dead run cannot stall in the forge
# pool queue. GitHub Actions forbids status-check functions in runs-on.
ROUTED_WHEN_GREEN = (
    "${{ !contains(needs.*.result, 'failure') && !contains(needs.*.result, 'cancelled')"
    " && fromJSON(needs.route.outputs.runs-on || '\"ubuntu-24.04\"') || 'ubuntu-24.04' }}"
)
ROUTED_QUICK_WHEN_GREEN = (
    "${{ !contains(needs.*.result, 'failure') && !contains(needs.*.result, 'cancelled')"
    " && fromJSON(needs.route.outputs.quick-runs-on || '\"ubuntu-24.04\"') || 'ubuntu-24.04' }}"
)
ROUTED_LINT = "${{ fromJSON(needs.lint-pool.outputs.runs-on || '\"ubuntu-24.04\"') }}"
# soldr#5442: ci.yml folds `route` into the single `ci-mode` planner job.
CI_ROUTED = "${{ fromJSON(needs.ci-mode.outputs.runs-on || '\"ubuntu-24.04\"') }}"
CI_ROUTED_QUICK = (
    "${{ fromJSON(needs.ci-mode.outputs.quick-runs-on || '\"ubuntu-24.04\"') }}"
)
CI_ROUTED_WHEN_GREEN = (
    "${{ !contains(needs.*.result, 'failure') && !contains(needs.*.result, 'cancelled')"
    " && fromJSON(needs.ci-mode.outputs.runs-on || '\"ubuntu-24.04\"') || 'ubuntu-24.04' }}"
)
CI_ROUTED_QUICK_WHEN_GREEN = (
    "${{ !contains(needs.*.result, 'failure') && !contains(needs.*.result, 'cancelled')"
    " && fromJSON(needs.ci-mode.outputs.quick-runs-on || '\"ubuntu-24.04\"') || 'ubuntu-24.04' }}"
)

EXPECTED = {
    "ci.yml": {
        "cancel-superseded": QUICK,
        "ci-mode": QUICK,
        "lint-docs": CI_ROUTED_QUICK,
        "lint-pool": CI_ROUTED_QUICK,
        "lint": ROUTED_LINT,
        "signed-lint": CI_ROUTED,
        "signed-reused-lint": CI_ROUTED,
        "python-tests": "ubuntu-24.04",
        "windows-e2e-policy": CI_ROUTED_QUICK,
        "e2e-cross-bootstrap-soldr": CI_ROUTED,
        "wheel-cross-policy": CI_ROUTED_QUICK,
        "reld-dogfood-proof-linux": CI_ROUTED,
        "full-coverage": CI_ROUTED_WHEN_GREEN,
        "ci-summary": CI_ROUTED_QUICK_WHEN_GREEN,
        "cancel-on-bootstrap-failure": QUICK,
        "cancel-on-e2e-linux-x64-failure": QUICK,
        "queue-cache-janitor": CI_ROUTED_QUICK,
    },
    "auto-release.yml": {
        "prepare": QUICK,
        "full_ci_gate": QUICK,
        "build_sdist": ROUTED,
        "release_execution_contract": QUICK,
        "verify_github_release": QUICK,
        "publish-npm": "ubuntu-24.04",
        "release-completeness": QUICK,
        "pre_smoke_gate": QUICK,
        "pre_publish_gate": QUICK,
        "post_github_gate": QUICK,
        "post_verify_gate": QUICK,
        "post_pypi_gate": QUICK,
        "post_publish_gate": QUICK,
        "dev_gate": QUICK,
        "dev_build": ROUTED,
    },
    "release-watchdog.yml": {
        "watchdog": QUICK,
        "dry_run_canary": QUICK,
    },
    "benchmark-stats.yml": {
        "gate": QUICK,
        "benchmark": ROUTED,
        "deploy-pages": ROUTED,
    },
    "cache-budget.yml": {
        "plan": QUICK,
        "queue-cache-sweep": PLAN_ROUTED_QUICK,
        "closed-pr-cleanup": PLAN_ROUTED_QUICK,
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
    "sign-pr-attestation.yml": {
        "plan": QUICK,
        "sign-pr-attestation": PLAN_ROUTED_QUICK,
    },
}


# Linux jobs that must run on GitHub's hosted queue, each with its reason.
# npm accepts sigstore provenance only from github-hosted runners (E422 on a
# Dell, soldr run 50151104205), and trusted publishing always attaches it.
HOSTED_LINUX_EXCEPTIONS = {
    (
        "auto-release.yml",
        "publish-npm",
    ): "REL-013: npm provenance requires a github-hosted runner (forge-ci/ci.yml#665)",
    (
        "auto-release.yml",
        "publish",
    ): "soldr#6043: the forge uplink sent 483 MB in 20 min (run 53239545176)",
    (
        "auto-release.yml",
        "publish-pypi",
    ): "soldr#6043: the forge uplink sent 483 MB in 20 min (run 53239545176)",
    (
        "auto-release.yml",
        "dev_publish",
    ): "soldr#6043: two uploads timed out over the forge uplink (run 52736518443)",
    (
        "ci.yml",
        "pr-attest",
    ): "SEC-002 (soldr#5579): external/fork PR attestation must execute strictly on ephemeral GitHub-hosted ubuntu-24.04, never self-hosted runners",
    (
        "ci.yml",
        "python-tests",
    ): "soldr#5692: pure Python pytest + ripgrep + maturin sdist exceeds forge-quick's 256 MiB / allowlist envelope (RUN-004); offload onto hosted ubuntu-24.04 so scarce 16-vCPU Rust forge-pool Dell slots stay free for compile/test throughput",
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
            and (workflow.name, job_id) not in HOSTED_LINUX_EXCEPTIONS
        }
        assert actual == set(), workflow.name


@pytest.mark.parametrize("workflow", sorted(EXPECTED))
def test_no_linux_job_is_pinned_to_a_hosted_runner(workflow: str) -> None:
    for job_id, job in _jobs(workflow).items():
        runs_on = job.get("runs-on")
        if (
            isinstance(runs_on, str)
            and runs_on.startswith("ubuntu-")
            and (workflow, job_id) not in HOSTED_LINUX_EXCEPTIONS
        ):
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
            if runs_on not in (QUICK, ROUTED_QUICK, CI_ROUTED_QUICK, PLAN_ROUTED_QUICK):
                continue
            job = _jobs(workflow)[job_id]
            # The image ends a job at 300 s (forge-ci/ci.yml#686). Below that,
            # healthy jobs are cancelled when the shared host is busy.
            assert job["timeout-minutes"] == 5, (workflow, job_id)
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
    assert selector["timeout-minutes"] == 5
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
    # soldr#5442: runner routing is folded into the unified `ci-mode` planner job.
    assert "route" not in jobs
    planner = jobs["ci-mode"]
    assert planner["runs-on"] == QUICK
    assert planner["timeout-minutes"] == 5
    assert "container" not in planner and "services" not in planner
    checkout = next(
        step
        for step in planner["steps"]
        if str(step.get("uses", "")).startswith("actions/checkout@")
    )
    assert (
        checkout["uses"] == "actions/checkout@3d3c42e5aac5ba805825da76410c181273ba90b1"
    )
    policy = next(step for step in planner["steps"] if step.get("id") == "policy")
    assert policy.get("continue-on-error") is True
    assert "forge_route.py" in policy["run"]
    # Lint's short-lived Signal lease must stay in the lease-only `lint-pool`
    # job (SEC-002 restricts `id-token: write` to lease-only pool-select jobs).
    assert not any(step.get("id") == "lint" for step in planner["steps"])
    lint_pool = jobs["lint-pool"]
    assert lint_pool["runs-on"] == CI_ROUTED_QUICK
    assert lint_pool["timeout-minutes"] == 5
    assert lint_pool["continue-on-error"] is True
    assert lint_pool["permissions"]["id-token"] == "write"
    assert _needs(lint_pool) == ["ci-mode"]
    assert {"lease-eligible", "lease-fallback", "pool-unavailable"}.isdisjoint(
        planner["outputs"]
    )
    plan_step = next(step for step in planner["steps"] if step.get("id") == "plan")
    assert (
        plan_step["env"]["PLAN_LINT_LEASE_ELIGIBLE"]
        == "${{ steps.policy.outputs.lease-eligible || 'false' }}"
    )
    assert (
        plan_step["env"]["PLAN_LINT_POOL_ELIGIBLE"]
        == "${{ steps.policy.outputs.eligible || 'false' }}"
    )
    # The reviewed edge and planner ship together. Never fall back to head.
    assert plan_step["env"]["SCRIPT_DIR"] == (
        "${{ fromJSON(steps.edge.outputs.event).script_dir }}"
    )
    assert 'python3 "$SCRIPT_DIR/ci_plan.py"' in plan_step["run"]
    assert '--lint-lease-eligible "$PLAN_LINT_LEASE_ELIGIBLE"' in plan_step["run"]
    assert '--tests-verified "$PLAN_TESTS_VERIFIED"' in plan_step["run"]
    direct_step = next(
        step for step in lint_pool["steps"] if step.get("id") == "direct"
    )
    assert (
        direct_step["if"]
        == "${{ fromJSON(needs.ci-mode.outputs.plan).allow_lint_pool }}"
    )
    assert direct_step["env"]["POOL_ROUTE"] == "${{ needs.ci-mode.outputs.runs-on }}"
    assert (
        lint_pool["outputs"]["runs-on"]
        == "${{ steps.lint.outputs.runs-on || steps.direct.outputs.runs-on || '\"ubuntu-24.04\"' }}"
    )
    lint_step = next(step for step in lint_pool["steps"] if step.get("id") == "lint")
    assert (
        lint_step["uses"]
        == "forge-ci/ci.yml/actions/pool-select@dbe7551a381fc67dc0bbbf6c01d13574fc32a9f8"
    )
    assert (
        lint_step["if"] == "${{ fromJSON(needs.ci-mode.outputs.plan).run_lint_lease }}"
    )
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
        if r
        in (
            ROUTED,
            ROUTED_LINT,
            ROUTED_WHEN_GREEN,
            ROUTED_QUICK_WHEN_GREEN,
            CI_ROUTED,
            CI_ROUTED_WHEN_GREEN,
            CI_ROUTED_QUICK_WHEN_GREEN,
        )
    ],
)
def test_routed_jobs_depend_on_route(workflow: str, job_id: str) -> None:
    expected_router = "ci-mode" if workflow == "ci.yml" else "route"
    assert expected_router in _needs(_jobs(workflow)[job_id])


def test_ci_pre_has_no_route_job() -> None:
    # ci-pre waits on nothing in ci.yml (zackees/ci.yml#23).
    assert "route" not in _jobs("ci-pre.yml")
    assert "fleet" not in _jobs("ci-pre.yml")
    assert "needs" not in _jobs("ci.yml")["ci-pre"]


def _ancestors(jobs: dict, job_id: str) -> set[str]:
    seen: set[str] = set()
    stack = list(_needs(jobs[job_id]))
    while stack:
        dep = stack.pop()
        if dep in seen or dep not in jobs:
            continue
        seen.add(dep)
        stack.extend(_needs(jobs[dep]))
    return seen


def test_always_jobs_in_ci_never_queue_on_forge_pool_after_failure_or_cancel() -> None:
    # soldr#5011: every always() job in ci.yml must run on forge-quick or gate
    # needs.route.outputs.* behind green needs, so a failed or cancelled run
    # never stalls queued on forge-pool.
    jobs = _jobs("ci.yml")
    always_jobs: set[str] = set()
    for job_id, job in jobs.items():
        if "always()" in str(job.get("if") or ""):
            always_jobs.add(job_id)
            if "uses" in job and "runs-on" not in job:
                # Reusable-workflow callers delegate runner selection to their
                # callee; require !cancelled() + a Stage-1 gate output here.
                assert "!cancelled()" in str(job.get("if") or ""), job_id
                continue
            assert job.get("runs-on") in (
                QUICK,
                ROUTED_QUICK,
                ROUTED_WHEN_GREEN,
                ROUTED_QUICK_WHEN_GREEN,
                CI_ROUTED_QUICK,
                CI_ROUTED_WHEN_GREEN,
                CI_ROUTED_QUICK_WHEN_GREEN,
            ), (
                f"ci.yml:{job_id} uses always() without QUICK, ROUTED_QUICK, "
                f"ROUTED_WHEN_GREEN, or ROUTED_QUICK_WHEN_GREEN: {job.get('runs-on')!r}"
            )
    assert {"full-coverage", "ci-summary", "queue-cache-janitor"} <= always_jobs


def test_ci_summary_meets_forge_quick_run_004_contract() -> None:
    # soldr#4545, forge-ci/ci.yml#724, soldr#5442: CI summary routes green runs
    # to forge-quick (`quick-runs-on` from unified `ci-mode`) and obeys RUN-004
    # (timeout <= 5, no container/services, only allowlisted pre-seeded action SHAs).
    summary = _jobs("ci.yml")["ci-summary"]
    assert summary["runs-on"] == CI_ROUTED_QUICK_WHEN_GREEN
    assert summary["timeout-minutes"] <= 5
    assert "container" not in summary
    assert "services" not in summary
    uses = [
        str(step["uses"]).strip()
        for step in summary.get("steps") or []
        if isinstance(step, dict) and step.get("uses")
    ]
    assert uses == ["actions/checkout@3d3c42e5aac5ba805825da76410c181273ba90b1"]


def test_runs_on_never_uses_status_check_functions() -> None:
    # GitHub Actions rejects always()/cancelled()/success()/failure() in runs-on
    # at workflow parse time, silently failing the entire workflow with 0 jobs.
    forbidden = ("always()", "cancelled()", "success()", "failure()")
    for path in sorted(WORKFLOWS.glob("*.yml")):
        for job_id, job in _jobs(path.name).items():
            runs_on = str(job.get("runs-on") or "")
            for fn in forbidden:
                assert fn not in runs_on, (
                    f"{path.name}:{job_id} uses forbidden {fn} in runs-on: {runs_on!r}"
                )


def test_cancel_run_sentinels_scope_failure_to_direct_dependency() -> None:
    # soldr#5011: bare failure() fires on transitive ancestor failures even when
    # the direct dependency was skipped. Scope each Cancel run sentinel to its
    # direct dependency failing and exclude already-cancelled runs.
    jobs = _jobs("ci.yml")
    expected = {
        "cancel-on-bootstrap-failure": "e2e-cross-bootstrap-soldr",
        "cancel-on-e2e-linux-x64-failure": "e2e-linux-x64",
    }
    cancel_jobs = {j for j in jobs if j.startswith("cancel-on-")}
    assert cancel_jobs == set(expected)
    for job_id, direct_dep in expected.items():
        job = jobs[job_id]
        assert _needs(job) == ["ci-mode", direct_dep], job_id
        assert job.get("if") == (
            f"${{{{ !cancelled() && needs.{direct_dep}.result == 'failure' }}}}"
        ), job_id
        assert (
            job["steps"][0].get("if")
            == "${{ fromJSON(needs.ci-mode.outputs.plan || '{}').is_pull_request }}"
        ), job_id


def test_macos_15_jobs_do_not_race_concurrently_on_same_build() -> None:
    # soldr#5011, #5669 (F2-02): reld_live_fetch_probe.py is folded into
    # e2e-macos-arm64 so CI acquires only ONE hosted macos-15 runner per full
    # run instead of two sequential macos-15 jobs.
    jobs = _jobs("ci.yml")
    macos_15_jobs = sorted(
        job_id
        for job_id, job in jobs.items()
        if job.get("runs-on") == "macos-15"
        or (job.get("with") or {}).get("runs_on") == "macos-15"
    )
    assert macos_15_jobs == ["e2e-macos-arm64"]
    assert "reld-live-fetch-macos-arm64" not in jobs
    assert (jobs["e2e-macos-arm64"].get("with") or {}).get(
        "run_reld_live_fetch"
    ) is True
