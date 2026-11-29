"""./push delegates to the prooft runner and attests lint only
(ci.yml GATE-014/017/019)."""

from __future__ import annotations

import re
from pathlib import Path

import yaml

ROOT = Path(__file__).resolve().parents[1]


def test_push_execs_prooft_from_one_pin() -> None:
    text = (ROOT / "push").read_text(encoding="utf-8")
    assert re.search(r"forge-ci/prooft@[0-9a-f]{40}", text)
    assert '"prooft", "--push", *sys.argv[1:]' in text


def test_push_runs_no_tests_and_no_bypass() -> None:
    text = (ROOT / "push").read_text(encoding="utf-8")
    for flag in ("--test", "--no-lint", "--no-proof", "--no-attest"):
        assert flag not in text, flag


def test_push_attests_only_the_complete_soldr_lint_lane() -> None:
    policy = yaml.safe_load((ROOT / "ci-attestations.yml").read_text(encoding="utf-8"))
    assert policy["lanes"] == {
        "ci-lint": {"stage": "lint", "run": ["soldr", "lint", "--check", "--host-only"]}
    }
    assert [
        gate for gate, spec in policy["gates"].items() if spec["lane"] == "ci-lint"
    ] == ["rust/all/lint"]
    assert not (ROOT / "ci" / "push_gate.py").exists()


def test_prooft_admission_runs_hosted_python_checks() -> None:
    workflow = yaml.safe_load(
        (ROOT / ".github" / "workflows" / "ci.yml").read_text(encoding="utf-8")
    )
    job = workflow["jobs"]["ci-mode"]
    gate = next(step for step in job["steps"] if step.get("id") == "gate")
    assert gate["if"] == "${{ steps.mode.outputs.prooft_attested != 'true' }}"
    legacy_checkout = next(
        step for step in job["steps"] if step.get("with", {}).get("path") == ".ci-lint"
    )
    assert legacy_checkout["if"] == gate["if"]
    assert job["outputs"]["skip_lint"] == "${{ steps.gate.outputs.skip_lint }}"
    assert any(
        step.get("run", "").endswith("ci/local_gate.py --lane lint")
        for step in workflow["jobs"]["lint"]["steps"]
    )
