"""soldr#4620: only default-branch writer events save Actions cache entries."""

import importlib.util
import re
import sys
from pathlib import Path

import pytest

REPO_ROOT = Path(__file__).resolve().parents[1]
SCRIPT = REPO_ROOT / ".github" / "scripts" / "actions_cache_save_policy.py"
WORKFLOW = REPO_ROOT / ".github" / "workflows" / "_build-and-test.yml"
POLICY_GATE = "steps.cache_save_policy.outputs.save == 'true'"


def _load():
    spec = importlib.util.spec_from_file_location("actions_cache_save_policy", SCRIPT)
    assert spec is not None and spec.loader is not None
    module = importlib.util.module_from_spec(spec)
    sys.modules["actions_cache_save_policy"] = module
    spec.loader.exec_module(module)
    return module


@pytest.mark.parametrize(
    ("event", "ref", "save"),
    [
        ("push", "refs/heads/main", True),
        ("schedule", "refs/heads/main", True),
        ("workflow_dispatch", "refs/heads/main", True),
        ("merge_group", "refs/heads/gh-readonly-queue/main/pr-1-abc", False),
        ("push", "refs/heads/gh-readonly-queue/main/pr-1-abc", False),
        ("pull_request", "refs/pull/1/merge", False),
        ("pull_request", "refs/heads/main", False),
        ("push", "refs/heads/feature", False),
        ("workflow_dispatch", "refs/heads/feature", False),
    ],
)
def test_policy(event: str, ref: str, save: bool) -> None:
    assert _load().decide(event, ref).save is save


def test_main_writes_the_github_output(
    tmp_path: Path, monkeypatch: pytest.MonkeyPatch
) -> None:
    out = tmp_path / "out"
    monkeypatch.setenv("GITHUB_OUTPUT", str(out))
    _load().main(["--event", "merge_group", "--ref", "refs/heads/gh-readonly-queue/x"])
    assert out.read_text(encoding="utf-8") == "save=false\n"


def test_every_cache_save_step_is_gated_by_the_policy() -> None:
    """No actions/cache/save step can run on a gh-readonly-queue ref."""
    workflow = WORKFLOW.read_text(encoding="utf-8")
    steps = re.split(r"\n      - name: ", workflow)
    saves = [step for step in steps if "uses: actions/cache/save@" in step]
    assert len(saves) == 3
    for step in saves:
        if_line = next(
            line for line in step.splitlines() if line.strip().startswith("if:")
        )
        assert POLICY_GATE in if_line, step.splitlines()[0]
        assert "github.event_name" not in if_line
    assert workflow.index("id: cache_save_policy") < workflow.index(
        "uses: actions/cache/save@"
    )
