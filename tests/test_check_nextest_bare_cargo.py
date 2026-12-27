from __future__ import annotations

from pathlib import Path

import yaml
from conftest import lint_lane_text, load_script_module

REPO_ROOT = Path(__file__).resolve().parents[1]
SCRIPT = REPO_ROOT / ".github" / "scripts" / "check_nextest_bare_cargo.py"
guard = load_script_module(SCRIPT)


def test_current_nextest_tree_has_no_literal_bare_cargo_launches() -> None:
    assert guard.ripgrep_bare_cargo() == ()


def test_ripgrep_names_a_new_literal_bare_cargo_launch(tmp_path: Path) -> None:
    source = tmp_path / "crates" / "demo" / "tests" / "fixture.rs"
    source.parent.mkdir(parents=True)
    source.write_text(
        'fn bad() { let _ = std::process::Command::new("cargo").status(); }\n',
        encoding="utf-8",
    )

    matches = guard.ripgrep_bare_cargo(tmp_path)
    assert len(matches) == 1
    assert "fixture.rs" in matches[0]
    assert 'Command::new("cargo")' in matches[0]


def test_lint_job_runs_the_ripgrep_guard() -> None:
    workflow_text = (REPO_ROOT / ".github" / "workflows" / "ci.yml").read_text(
        encoding="utf-8"
    )
    workflow = yaml.safe_load(workflow_text)
    jobs = workflow["jobs"]
    assert isinstance(jobs, dict)

    gate_jobs: list[str] = []
    for job_id, job in jobs.items():
        if not isinstance(job, dict):
            continue
        raw_steps = job.get("steps")
        if not isinstance(raw_steps, list):
            continue
        steps = [step for step in raw_steps if isinstance(step, dict)]
        gate_indices = [
            idx
            for idx, step in enumerate(steps)
            if "ci/local_gate.py" in str(step.get("run", ""))
        ]
        if not gate_indices:
            continue
        gate_jobs.append(job_id)

        rg_indices = [
            idx
            for idx, step in enumerate(steps)
            if step.get("name") == "Install ripgrep"
        ]
        assert len(rg_indices) == 1, (
            f"job {job_id!r} runs ci/local_gate.py and must have exactly one "
            f"'Install ripgrep' step (found {len(rg_indices)})"
        )
        rg_run = str(steps[rg_indices[0]].get("run", ""))
        assert "if command -v rg >/dev/null 2>&1; then exit 0; fi" in rg_run, (
            f"job {job_id!r} 'Install ripgrep' step must short-circuit when rg is present"
        )
        assert "apt-get install --no-install-recommends -y ripgrep" in rg_run, (
            f"job {job_id!r} 'Install ripgrep' step must install ripgrep"
        )
        assert rg_indices[0] < gate_indices[0], (
            f"job {job_id!r} must install ripgrep before running ci/local_gate.py"
        )

    assert {"lint", "pr-attest", "python-tests"}.issubset(set(gate_jobs)), (
        f"expected lint, pr-attest, and python-tests to run ci/local_gate.py; "
        f"got {gate_jobs}"
    )
    assert "check_nextest_bare_cargo.py" in lint_lane_text()
