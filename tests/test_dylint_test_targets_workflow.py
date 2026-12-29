"""soldr#5365: Dylint reaches test targets in full CI, not at the push.

`dylint_targets` keeps `./push` and the PR lanes on library and binary targets,
so the one place test code is linted is this step of the host lane. A finding
shows up with the nightly run, a day later at most.
"""

from __future__ import annotations

from pathlib import Path

import yaml

ROOT = Path(__file__).resolve().parent.parent
WORKFLOWS = ROOT / ".github" / "workflows"


def _load(name: str) -> dict:
    return yaml.safe_load((WORKFLOWS / name).read_text(encoding="utf-8"))


def test_host_lane_lints_test_targets_when_asked() -> None:
    workflow = _load("_build-and-test.yml")
    # PyYAML reads the `on:` key as the boolean True.
    declared = workflow[True]["workflow_call"]["inputs"]["dylint_test_targets"]
    assert declared["type"] == "boolean"
    assert declared["default"] is False
    steps = workflow["jobs"]["build-and-test"]["steps"]
    [step] = [
        s for s in steps if "--tests" in s.get("run", "") and "dylint" in s["run"]
    ]
    assert step["if"] == "inputs.dylint_test_targets"
    assert "--workspace --lib --bins --tests" in step["run"]
    assert "--target " not in step["run"], "host platform only"
    assert "continue-on-error" not in step, "a finding must turn the run red"


def test_full_ci_asks_for_it() -> None:
    job = _load("ci.yml")["jobs"]["build-linux-x64"]
    assert job["with"]["dylint_test_targets"] == (
        "${{ fromJSON(needs.ci-mode.outputs.plan).run_full_e2e }}"
    )
    # The nightly run is what bounds the delay to a day.
    assert _load("ci.yml")[True]["schedule"] == [{"cron": "17 7 * * *"}]
