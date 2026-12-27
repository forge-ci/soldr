"""Every release job that runs a repo script must check the repo out.

soldr#2763: the `publish` job made inline `gh` API calls and needed no
checkout. Extracting those calls into `.github/scripts/release_publish.py`
(soldr#2469) introduced a filesystem dependency without adding a checkout
step, and the v0.9.3 release died there with

    python3: can't open file '.../.github/scripts/release_publish.py'

after every build lane had already succeeded. `publish-pypi` carried the
same latent defect. This asserts the property for the whole workflow rather
than for the two jobs that happened to be caught.
"""

from __future__ import annotations

import re
from pathlib import Path

import yaml

REPO_ROOT = Path(__file__).parents[1]
WORKFLOW = REPO_ROOT / ".github" / "workflows" / "auto-release.yml"

SCRIPT_INVOCATION = re.compile(
    r"(?:python3?\s+|uv\s+run\b[^\n]*?\s)\S*(?:\.github/scripts|ci)/\S+\.py"
)


def _runs_a_repo_script(job: dict) -> bool:
    return any(
        SCRIPT_INVOCATION.search(step["run"])
        for step in job.get("steps", [])
        if isinstance(step.get("run"), str)
    )


def _checks_out(job: dict) -> bool:
    return any(
        isinstance(step.get("uses"), str)
        and step["uses"].startswith("actions/checkout@")
        for step in job.get("steps", [])
    )


def test_every_job_running_a_repo_script_checks_the_repo_out() -> None:
    workflow = yaml.safe_load(WORKFLOW.read_text(encoding="utf-8"))

    offenders = sorted(
        name
        for name, job in workflow["jobs"].items()
        if _runs_a_repo_script(job) and not _checks_out(job)
    )

    assert not offenders, (
        "these release jobs invoke a script from the repo but never check it "
        f"out, so the file will not exist at runtime: {offenders}"
    )


def test_the_guard_can_actually_see_a_missing_checkout() -> None:
    """A passing assertion is worthless if the detector matches nothing."""
    workflow = yaml.safe_load(WORKFLOW.read_text(encoding="utf-8"))

    scripted = [
        name for name, job in workflow["jobs"].items() if _runs_a_repo_script(job)
    ]
    assert "publish" in scripted, "publish must still be recognised as script-running"

    stripped = dict(workflow["jobs"]["publish"])
    stripped["steps"] = [
        step
        for step in stripped["steps"]
        if not str(step.get("uses", "")).startswith("actions/checkout@")
    ]
    assert _runs_a_repo_script(stripped)
    assert not _checks_out(stripped)


def test_prepare_and_gate_jobs_run_release_plan_from_workflow_ref_not_candidate_sha() -> (
    None
):
    """P0-1 regression: never execute candidate_sha's release_plan.py against main's workflow YAML."""
    workflow = yaml.safe_load(WORKFLOW.read_text(encoding="utf-8"))
    jobs = workflow["jobs"]

    gate_jobs = (
        "pre_smoke_gate",
        "pre_publish_gate",
        "post_github_gate",
        "post_verify_gate",
        "post_pypi_gate",
        "post_publish_gate",
    )
    for job_id in gate_jobs:
        steps = jobs[job_id]["steps"]
        checkouts = [
            step
            for step in steps
            if str(step.get("uses", "")).startswith("actions/checkout@")
        ]
        assert len(checkouts) == 1, job_id
        with_cfg = checkouts[0].get("with") or {}
        assert "ref" not in with_cfg, (
            f"{job_id} must check out release_plan.py from the workflow's own ref, "
            f"not {with_cfg.get('ref')!r}"
        )
        assert ".github/scripts/release_plan.py" in str(
            with_cfg.get("sparse-checkout", "")
        )

    # prepare checks out _release_control from workflow's own ref (no ref:)
    # and invokes both release_plan.py and pypi_preflight.py from _release_control/.
    prepare_steps = jobs["prepare"]["steps"]
    control_checkout = next(
        (
            step
            for step in prepare_steps
            if str(step.get("uses", "")).startswith("actions/checkout@")
            and (step.get("with") or {}).get("path") == "_release_control"
        ),
        None,
    )
    assert control_checkout is not None, (
        "prepare must check out workflow control scripts at path: _release_control"
    )
    control_with = control_checkout.get("with") or {}
    assert "ref" not in control_with, (
        "_release_control checkout in prepare must use the workflow's own ref"
    )
    sparse = str(control_with.get("sparse-checkout", ""))
    for required in (
        ".github/scripts/release_plan.py",
        ".github/scripts/pypi_preflight.py",
        "src/soldr/__init__.py",
        "src/soldr/_env.py",
        "src/soldr/_env_keys.py",
        "src/soldr/_process.py",
    ):
        assert required in sparse, required

    plan_step = next(step for step in prepare_steps if step.get("id") == "plan")
    assert "python3 _release_control/.github/scripts/release_plan.py plan " in str(
        plan_step.get("run", "")
    )
    preflight_step = next(
        step
        for step in prepare_steps
        if "pypi_preflight.py" in str(step.get("run", ""))
    )
    assert (
        "python3 _release_control/.github/scripts/pypi_preflight.py "
        "--project soldr --min-headroom-bytes 300000000"
    ) in str(preflight_step.get("run", ""))
    assert "build_sdist" in jobs["pre_smoke_gate"]["needs"]
