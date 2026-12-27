"""Release publication requires a completed exact-candidate full CI run."""

from __future__ import annotations

import importlib.util
from dataclasses import dataclass
from pathlib import Path

import pytest
import yaml
from conftest import load_script_module

ROOT = Path(__file__).resolve().parents[1]
SCRIPT = ROOT / ".github" / "scripts" / "release_full_ci_gate.py"
spec = importlib.util.spec_from_file_location("release_full_ci_gate", SCRIPT)
assert spec and spec.loader
gate = importlib.util.module_from_spec(spec)
spec.loader.exec_module(gate)
SHA = "a" * 40
REPO = "zackees/soldr"


@dataclass(frozen=True)
class Proof:
    """A CI run payload and its jobs payload, as the GitHub API returns them."""

    run: dict
    jobs: list[dict]


def proof() -> Proof:
    run = {
        "event": "workflow_dispatch",
        "path": ".github/workflows/ci.yml",
        "head_branch": "main",
        "repository": {"full_name": REPO},
        "display_title": f"CI full {SHA}",
        "status": "completed",
        "conclusion": "success",
    }
    jobs = [
        {"name": name, "status": "completed", "conclusion": "success"}
        for name in ("CI mode", "Full coverage")
    ]
    return Proof(run, jobs)


def test_exact_sha_full_run_succeeds() -> None:
    fixture = proof()
    run, jobs = fixture.run, fixture.jobs
    gate.validate(run, jobs, sha=SHA, repository=REPO)


@pytest.mark.parametrize(
    "mutation",
    ["wrong_sha", "pr", "feature_branch", "failed_run", "missing", "skipped", "failed"],
)
def test_nonmatching_or_incomplete_proof_is_rejected(mutation: str) -> None:
    fixture = proof()
    run, jobs = fixture.run, fixture.jobs
    if mutation == "wrong_sha":
        run["display_title"] = "CI full " + "b" * 40
    elif mutation == "pr":
        run["event"] = "pull_request"
    elif mutation == "feature_branch":
        run["head_branch"] = "feat/spoofed-full-coverage"
    elif mutation == "failed_run":
        run["conclusion"] = "failure"
    elif mutation == "missing":
        jobs.pop()
    else:
        jobs[-1]["conclusion"] = mutation
    with pytest.raises(gate.GateError):
        gate.validate(run, jobs, sha=SHA, repository=REPO)


def test_workflow_requires_gate_before_build_and_preserves_npm_recovery() -> None:
    workflow = yaml.safe_load(
        (ROOT / ".github" / "workflows" / "auto-release.yml").read_text()
    )
    assert "push" not in workflow.get("on", workflow.get(True, {}))
    jobs = workflow["jobs"]
    assert "full_ci_gate" in jobs["build"]["needs"]
    # Without always(), GitHub Actions implicitly requires every job in `needs:`
    # (including full_ci_gate) to conclude success.
    assert "always()" not in jobs["build"]["if"]
    assert (
        jobs["build"]["if"] == "${{ fromJSON(needs.prepare.outputs.plan).run_build }}"
    )
    assert "post_pypi_gate" in jobs["publish-npm"]["needs"]
    assert (
        jobs["publish-npm"]["if"]
        == "${{ always() && !cancelled() && needs.post_pypi_gate.result == 'success' && fromJSON(needs.post_pypi_gate.outputs.plan).allow_publish_npm }}"
    )
    assert "validate_npm_release_recovery.py" in str(jobs["publish-npm"]["steps"])


def test_release_gate_scripts_use_stdlib_python_and_checkout_ci_domain() -> None:
    """forge-quick release gate jobs use stdlib python3 (no uv --python 3.13) and check out _ci_domain.py (#5640)."""
    workflow = yaml.safe_load(
        (ROOT / ".github" / "workflows" / "auto-release.yml").read_text()
    )
    for job_name in ("prepare", "full_ci_gate"):
        steps = workflow["jobs"][job_name]["steps"]
        assert not any(
            str(step.get("uses", "")).startswith("astral-sh/setup-uv@")
            for step in steps
        ), f"{job_name} runs on forge-quick and must not install uv"
        checkout = next(
            step
            for step in steps
            if str(step.get("uses", "")).startswith("actions/checkout@")
        )
        sparse = str(checkout.get("with", {}).get("sparse-checkout", ""))
        assert ".github/scripts/_ci_domain.py" in sparse, (
            f"{job_name} sparse-checkout must include .github/scripts/_ci_domain.py"
        )
        gate_index = next(
            index
            for index, step in enumerate(steps)
            if "release_full_ci_gate.py" in step.get("run", "")
        )
        assert steps[gate_index]["run"].startswith(
            "python3 .github/scripts/release_full_ci_gate.py "
        )


def test_npm_recovery_cannot_bypass_full_candidate_gate() -> None:
    jobs = yaml.safe_load((ROOT / ".github/workflows/auto-release.yml").read_text())[
        "jobs"
    ]
    assert "full_ci_gate" in jobs["publish-npm"]["needs"]
    assert "post_pypi_gate" in jobs["publish-npm"]["needs"]
    assert (
        jobs["publish-npm"]["if"]
        == "${{ always() && !cancelled() && needs.post_pypi_gate.result == 'success' && fromJSON(needs.post_pypi_gate.outputs.plan).allow_publish_npm }}"
    )
    assert "full_ci_gate" in jobs["post_pypi_gate"]["needs"]
    gate_job = jobs["full_ci_gate"]
    assert (
        gate_job["if"] == "${{ fromJSON(needs.prepare.outputs.plan).run_full_ci_gate }}"
    )
    verifier = next(
        step
        for step in gate_job["steps"]
        if step.get("name") == "Verify completed full CI run and required jobs"
    )
    assert "inputs.candidate_sha" in verifier["env"]["CANDIDATE_SHA"]
    recovery_step = next(
        step
        for step in jobs["publish-npm"]["steps"]
        if step.get("name") == "Verify npm recovery candidate source"
    )
    assert "--verify-candidate" in recovery_step["run"]
    assert recovery_step["env"]["CANDIDATE_SHA"] == "${{ inputs.candidate_sha }}"
    steps = jobs["publish-npm"]["steps"]
    assert steps.index(recovery_step) < next(
        i
        for i, step in enumerate(steps)
        if step.get("name") == "Publish package to npm"
    )


@pytest.mark.parametrize(
    "result", ["", "skipped", "failure", "cancelled", "neutral", "success"]
)
def test_actual_recovery_publish_condition_requires_success(result: str) -> None:
    release_plan = load_script_module(
        ROOT / ".github" / "scripts" / "release_plan.py", "release_plan_for_gate_test"
    )
    plan = release_plan.compute_plan(
        release_plan.ReleasePlanInput(
            dry_run=False,
            should_release=False,
            should_publish_github_release=False,
            should_publish_pypi=False,
            should_publish_npm=False,
            github_release_immutable=False,
            promote_run_id="",
            npm_release_ref="v1.2.3",
            ref="refs/heads/main",
            macos_arm64_runner="macos-15",
        )
    )
    entries = {
        e.key: e.value
        for e in release_plan.evaluate_gate(
            release_plan.GateStage.AFTER_PYPI,
            release_plan.GateInputs(
                plan=plan,
                needs=release_plan.ParsedNeeds(
                    entries=(
                        release_plan.NeedEntry(
                            "prepare", release_plan.JobResult.SUCCESS
                        ),
                        release_plan.NeedEntry(
                            "full_ci_gate", release_plan.parse_job_result(result)
                        ),
                        release_plan.NeedEntry(
                            "pre_publish_gate",
                            release_plan.JobResult.SUCCESS,
                            outputs=(
                                release_plan.OutputEntry("pre_publish_ok", "false"),
                            ),
                        ),
                        release_plan.NeedEntry(
                            "publish", release_plan.JobResult.SKIPPED
                        ),
                        release_plan.NeedEntry(
                            "verify_github_release", release_plan.JobResult.SKIPPED
                        ),
                        release_plan.NeedEntry(
                            "publish-pypi", release_plan.JobResult.SKIPPED
                        ),
                    )
                ),
                event=release_plan.DispatchEvent.WORKFLOW_DISPATCH,
                force_pypi_publish=False,
                cancelled=False,
            ),
        )
    }
    assert (entries["allow_publish_npm"] == "true") is (result == "success")


def janitor(status: str = "completed", conclusion: str | None = "cancelled") -> dict:
    return {
        "name": "CI Pre / Cache janitor",
        "status": status,
        "conclusion": conclusion,
    }


@pytest.mark.parametrize(
    ("run_status", "run_conclusion", "janitor_job"),
    [
        # run 46265845489: the pending janitor lost its concurrency slot.
        ("completed", "cancelled", janitor()),
        # The same run while the janitor still waits for the group.
        ("queued", None, janitor("queued", None)),
        ("in_progress", None, janitor("in_progress", None)),
    ],
)
def test_non_gating_janitor_does_not_block_a_green_full_run(
    run_status: str, run_conclusion: str | None, janitor_job: dict
) -> None:
    fixture = proof()
    run, jobs = fixture.run, fixture.jobs
    run["status"], run["conclusion"] = run_status, run_conclusion
    jobs += [
        janitor_job,
        {
            "name": "Cancel superseded queue runs",
            "status": "completed",
            "conclusion": "skipped",
        },
        {"name": "Lint", "status": "completed", "conclusion": "success"},
    ]
    gate.validate(run, jobs, sha=SHA, repository=REPO)


@pytest.mark.parametrize(
    "other",
    [
        {"name": "Lint", "status": "completed", "conclusion": "cancelled"},
        {"name": "Lint", "status": "completed", "conclusion": "failure"},
        {"name": "Lint", "status": "in_progress", "conclusion": None},
        {
            "name": "CI Pre / Repository Actions cache budget",
            "status": "completed",
            "conclusion": "cancelled",
        },
    ],
)
def test_a_cancelled_run_still_fails_on_any_gating_job(other: dict) -> None:
    fixture = proof()
    run, jobs = fixture.run, fixture.jobs
    run["conclusion"] = "cancelled"
    jobs += [janitor(), other]
    with pytest.raises(gate.GateError):
        gate.validate(run, jobs, sha=SHA, repository=REPO)


def test_a_failed_run_is_not_rescued_by_the_allowlist() -> None:
    fixture = proof()
    run, jobs = fixture.run, fixture.jobs
    run["conclusion"] = "failure"
    jobs.append(janitor())
    with pytest.raises(gate.GateError):
        gate.validate(run, jobs, sha=SHA, repository=REPO)
