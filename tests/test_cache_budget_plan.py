"""Exhaustive truth-table tests for `.github/scripts/cache_budget_plan.py` (soldr#5391, #5404)."""

from __future__ import annotations

import ast
import json
import sys
from pathlib import Path

import pytest
from conftest import load_script_module

REPO_ROOT = Path(__file__).resolve().parents[1]
SCRIPT = REPO_ROOT / ".github" / "scripts" / "cache_budget_plan.py"
PLAN = load_script_module(SCRIPT, "cache_budget_plan")


def _ctx(
    event: str,
    *,
    ref: str = "refs/heads/main",
    action: str = "",
    workflow_run_event: str = "",
    is_fork_pr: bool = False,
) -> object:
    return PLAN.EventContext(
        event_kind=PLAN.parse_event_kind(event),
        ref=ref,
        pr_action=PLAN.parse_pr_action(action),
        workflow_run_event=PLAN.parse_event_kind(workflow_run_event),
        is_fork_pr=is_fork_pr,
    )


@pytest.mark.parametrize(
    (
        "label",
        "event",
        "ref",
        "action",
        "workflow_run_event",
        "is_fork",
        "expected",
    ),
    [
        (
            "pr-same-repo-opened",
            "pull_request",
            "refs/pull/42/merge",
            "opened",
            "",
            False,
            (False, False, False, False),
        ),
        (
            "pr-fork-opened",
            "pull_request",
            "refs/pull/42/merge",
            "opened",
            "",
            True,
            (False, False, False, False),
        ),
        (
            "pr-same-repo-closed",
            "pull_request",
            "refs/pull/42/merge",
            "closed",
            "",
            False,
            (False, False, False, True),
        ),
        (
            "pr-fork-closed",
            "pull_request",
            "refs/pull/42/merge",
            "closed",
            "",
            True,
            (False, False, False, True),
        ),
        (
            "push-main",
            "push",
            "refs/heads/main",
            "",
            "",
            False,
            (False, False, False, False),
        ),
        (
            "push-feature-branch",
            "push",
            "refs/heads/feat/foo",
            "",
            "",
            False,
            (True, True, False, False),
        ),
        (
            "push-merge-queue-temp-branch",
            "push",
            "refs/heads/gh-readonly-queue/main/pr-123-deadbeef",
            "",
            "",
            False,
            (False, False, False, False),
        ),
        (
            "merge-group",
            "merge_group",
            "refs/heads/gh-readonly-queue/main/pr-123-deadbeef",
            "",
            "",
            False,
            (False, False, False, False),
        ),
        (
            "workflow-run-main",
            "workflow_run",
            "refs/heads/main",
            "completed",
            "push",
            False,
            (True, True, False, False),
        ),
        (
            "workflow-run-merge-group",
            "workflow_run",
            "refs/heads/main",
            "completed",
            "merge_group",
            False,
            (False, False, True, False),
        ),
        (
            "schedule",
            "schedule",
            "refs/heads/main",
            "",
            "",
            False,
            (True, True, False, False),
        ),
        (
            "workflow-dispatch",
            "workflow_dispatch",
            "refs/heads/main",
            "",
            "",
            False,
            (True, False, True, False),
        ),
    ],
)
def test_cache_budget_truth_table_has_at_most_one_janitor(
    label: str,
    event: str,
    ref: str,
    action: str,
    workflow_run_event: str,
    is_fork: bool,
    expected: tuple[bool, bool, bool, bool],
) -> None:
    decision = PLAN.decide_cache_budget(
        _ctx(
            event,
            ref=ref,
            action=action,
            workflow_run_event=workflow_run_event,
            is_fork_pr=is_fork,
        )
    )
    actual = (
        decision.run_ci_pre,
        decision.run_janitor,
        decision.run_queue_sweep,
        decision.run_closed_pr_cleanup,
    )
    assert actual == expected, label
    assert decision.janitor_holders() <= 1, (label, decision)


@pytest.mark.parametrize(
    (
        "label",
        "event",
        "is_fork",
        "check_owner",
        "run_janitor_input",
        "expected",
    ),
    [
        # ci.yml passes run_janitor_input=False -> PR and main push NEVER run janitor
        (
            "ci-pr-same-repo",
            "pull_request",
            False,
            False,
            False,
            (False, False, True, True),
        ),
        (
            "ci-pr-fork",
            "pull_request",
            True,
            False,
            False,
            (False, False, True, False),
        ),
        (
            "ci-push-main",
            "push",
            False,
            False,
            False,
            (False, False, True, True),
        ),
        (
            "ci-merge-group",
            "merge_group",
            False,
            False,
            False,
            (False, False, True, True),
        ),
        (
            "ci-owner-attestation",
            "pull_request",
            False,
            True,
            False,
            (True, False, False, False),
        ),
        # Even if a caller omits run-janitor=false, PR and merge_group never enter janitor
        (
            "direct-pr-same-repo",
            "pull_request",
            False,
            False,
            True,
            (False, False, True, True),
        ),
        (
            "direct-merge-group",
            "merge_group",
            False,
            False,
            True,
            (False, False, True, True),
        ),
        # cache-budget.yml callers
        (
            "budget-push-feature",
            "push",
            False,
            False,
            True,
            (False, True, True, True),
        ),
        (
            "budget-workflow-run-main",
            "workflow_run",
            False,
            False,
            True,
            (False, True, False, False),
        ),
        (
            "budget-schedule",
            "schedule",
            False,
            False,
            True,
            (False, True, True, True),
        ),
        (
            "budget-dispatch-no-janitor",
            "workflow_dispatch",
            False,
            False,
            False,
            (False, False, True, True),
        ),
    ],
)
def test_ci_pre_truth_table(
    label: str,
    event: str,
    is_fork: bool,
    check_owner: bool,
    run_janitor_input: bool,
    expected: tuple[bool, bool, bool, bool],
) -> None:
    decision = PLAN.decide_ci_pre(
        _ctx(event, is_fork_pr=is_fork),
        check_owner_attestation=check_owner,
        run_janitor_input=run_janitor_input,
    )
    actual = (
        decision.run_owner_attestation,
        decision.run_cache_janitor,
        decision.run_cache_budget,
        decision.require_live_budget,
    )
    assert actual == expected, label


def test_cli_writes_expected_outputs_for_workflow_dispatch_and_closed_pr(
    tmp_path: Path, monkeypatch: pytest.MonkeyPatch
) -> None:
    out = tmp_path / "github_output"
    monkeypatch.setenv("GITHUB_EVENT_NAME", "workflow_dispatch")
    monkeypatch.setenv("GITHUB_REF", "refs/heads/main")
    monkeypatch.delenv("GITHUB_EVENT_PATH", raising=False)
    monkeypatch.setenv("GITHUB_OUTPUT", str(out))
    assert PLAN.main(["--surface", "cache-budget"]) == 0
    lines = dict(
        line.split("=", 1) for line in out.read_text(encoding="utf-8").splitlines()
    )
    assert lines["run_ci_pre"] == "true"
    assert lines["run_janitor"] == "false"
    assert lines["run_queue_sweep"] == "true"
    assert lines["run_closed_pr_cleanup"] == "false"

    event_file = tmp_path / "closed-pr.json"
    event_file.write_text(
        json.dumps(
            {
                "action": "closed",
                "repository": {"full_name": "forge-ci/soldr"},
                "pull_request": {
                    "number": 99,
                    "head": {"repo": {"full_name": "outsider/soldr"}},
                },
            }
        ),
        encoding="utf-8",
    )
    out2 = tmp_path / "github_output_2"
    monkeypatch.setenv("GITHUB_EVENT_NAME", "pull_request")
    monkeypatch.setenv("GITHUB_EVENT_PATH", str(event_file))
    monkeypatch.setenv("GITHUB_REPOSITORY", "forge-ci/soldr")
    assert PLAN.main(["--surface", "cache-budget", "--github-output", str(out2)]) == 0
    lines2 = dict(
        line.split("=", 1) for line in out2.read_text(encoding="utf-8").splitlines()
    )
    assert lines2["run_closed_pr_cleanup"] == "true"
    assert lines2["run_ci_pre"] == "false"
    assert lines2["run_queue_sweep"] == "false"


def test_cache_budget_plan_script_is_stdlib_only() -> None:
    tree = ast.parse(SCRIPT.read_text(encoding="utf-8"))
    imported: set[str] = set()
    for node in ast.walk(tree):
        if isinstance(node, ast.Import):
            imported.update(alias.name.split(".")[0] for alias in node.names)
        elif isinstance(node, ast.ImportFrom) and node.module:
            imported.add(node.module.split(".")[0])
    non_stdlib = {
        name
        for name in imported
        if name not in {"__future__", "soldr"} and name not in sys.stdlib_module_names
    }
    assert not non_stdlib, non_stdlib
