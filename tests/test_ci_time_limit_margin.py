"""CI time limits leave room for a slow runner (soldr#5260).

A limit exists to stop a hung job. One close to a job's normal duration also
kills healthy jobs whenever a host is busy. Each limit below must be at least
1.5x the slowest successful run.
"""

from __future__ import annotations

from pathlib import Path

import pytest
import yaml

WORKFLOWS = Path(__file__).resolve().parents[1] / ".github" / "workflows"
MARGIN = 1.5

# (workflow, job): slowest successful run in minutes, measured 2026-12-25 over
# recent dispatch, merge-queue and main runs. Raise a value when a slower
# healthy run appears.
SLOWEST_SUCCESS = {
    ("_bootstrap-e2e.yml", "bootstrap-e2e"): 17.4,
    ("_build-and-test.yml", "build-and-test"): 89.5,
    ("_ci-cross-build-linux.yml", "cross-build"): 44.9,
    # Cut off at 30 min while still compiling, on a Dell with load 207.
    ("ci.yml", "e2e-cross-bootstrap-soldr"): 30.0,
    ("ci.yml", "lint"): 46.2,
    ("ci.yml", "pep517-daemon-smoke"): 28.9,
    ("ci.yml", "python-tests"): 7.8,
    ("ci.yml", "reld-dogfood-proof-linux"): 24.1,
    ("ci.yml", "reld-live-fetch-windows-x64"): 7.5,
    ("ci.yml", "signed-lint"): 5.0,
    ("ci.yml", "wheel-cross-verify"): 44.9,
    ("cook-size-gate.yml", "cook-size-gate"): 24.1,
    ("setup-soldr-action.yml", "smoke"): 40.0,
}


@pytest.mark.parametrize(("workflow", "job_id"), sorted(SLOWEST_SUCCESS))
def test_limit_leaves_margin_over_the_slowest_success(
    workflow: str, job_id: str
) -> None:
    jobs = yaml.safe_load((WORKFLOWS / workflow).read_text(encoding="utf-8"))["jobs"]
    needed = SLOWEST_SUCCESS[workflow, job_id] * MARGIN
    assert jobs[job_id]["timeout-minutes"] >= needed
