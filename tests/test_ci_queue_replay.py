"""Replay merge group decisions using the recorded GitHub event fields."""

from __future__ import annotations

import json
from pathlib import Path
from unittest.mock import AsyncMock

import pytest
from conftest import load_script_module

REPO_ROOT = Path(__file__).resolve().parents[1]
PLAN = load_script_module(REPO_ROOT / ".github" / "scripts" / "ci_plan.py", "ci_plan")


@pytest.mark.parametrize(
    ("writer_proof", "tests_proof", "lint", "python"),
    [
        (False, False, True, True),
        (False, True, True, True),
        (True, False, False, True),
        (True, True, False, False),
    ],
)
def test_queue_52683754791_decisions(
    tmp_path: Path,
    monkeypatch: pytest.MonkeyPatch,
    writer_proof: bool,
    tests_proof: bool,
    lint: bool,
    python: bool,
) -> None:
    """Replay the actual queue environment with missing, partial and complete evidence."""
    base = "d1ee5748d963e0eec60f6a6ac823fd7f0ebe4d1a"
    head = "46c872eca1e8d225a0b623b66177c1b274d661c9"
    ref = f"refs/heads/gh-readonly-queue/main/pr-5892-{base}"
    event = tmp_path / "event.json"
    event.write_text(
        json.dumps(
            {
                "merge_group": {
                    "base_sha": base,
                    "head_sha": head,
                    "head_ref": ref,
                    "base_ref": "refs/heads/main",
                }
            }
        ),
        encoding="utf-8",
    )
    output = tmp_path / "outputs"
    for key, value in {
        "GITHUB_EVENT_PATH": str(event),
        "GITHUB_EVENT_NAME": "merge_group",
        "GITHUB_OUTPUT": str(output),
        "GITHUB_SHA": head,
        "GITHUB_REF": ref,
        "AUTHOR_PERMISSION": "unknown",
        "FORGE_PR_IS_FORK": "false",
    }.items():
        monkeypatch.setenv(key, value)
    monkeypatch.setattr(
        PLAN,
        "changed_paths_for_event",
        AsyncMock(
            return_value=[
                ".github/workflows/ci.yml",
                "Cargo.lock",
                "tests/test_ci_plan.py",
            ]
        ),
    )
    assert (
        PLAN.main(
            [
                "--mode",
                "minimal",
                "--gate-skip-lint",
                "false",
                "--gate-reason",
                "surface-changed",
                "--owner-verified",
                str(writer_proof).lower(),
                "--tests-verified",
                str(tests_proof).lower(),
            ]
        )
        == 0
    )
    (record,) = output.read_text(encoding="utf-8").splitlines()
    key, data = record.split("=", 1)
    assert key == "plan"
    plan = json.loads(data)
    assert plan["expected_head_sha"] == head
    assert plan["run_lint"] is lint
    assert plan["skip_python_job"] is not python
    assert plan["run_build_linux_x64_mq"]
    assert not plan["run_full_e2e"]
    assert plan["reasons"] == {
        "gate": "surface-changed",
        "lint": "missing-or-invalid-proof" if lint else "verified-writer-proof",
        "python": "missing-or-invalid-proof" if python else "verified-pytest-and-sdist",
        "linux_queue": "queue-requires-runtime-tests",
    }
    contract = PLAN.parse_adapter_contract(
        json.loads(
            (REPO_ROOT / "ci" / "summary-contract.json").read_text(encoding="utf-8")
        )
    )
    required = PLAN.compute_required_job_plan(
        adapter=contract,
        full_required_jobs=frozenset(),
        mode=PLAN.CiModeKind.MINIMAL,
        event=PLAN.CiEventKind.MERGE_GROUP,
        docs_only=False,
        skip_lint=plan["skip_lint"],
        skip_python_job=plan["skip_python_job"],
    )
    assert ("lint" in required.required_jobs) is lint
    assert ("python-tests" in required.required_jobs) is python
    assert "build-linux-x64-mq" in required.required_jobs
