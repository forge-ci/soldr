"""Exhaustive truth-table tests for `.github/scripts/cache_budget_plan.py` (soldr#5391, #5404)."""

from __future__ import annotations

import ast
import json
import sys
from dataclasses import dataclass
from pathlib import Path

import pytest
from conftest import load_script_module

REPO_ROOT = Path(__file__).resolve().parents[1]
SCRIPT = REPO_ROOT / ".github" / "scripts" / "cache_budget_plan.py"
PLAN = load_script_module(SCRIPT, "cache_budget_plan")


@dataclass(frozen=True)
class CacheBudgetExpected:
    run_ci_pre: bool
    run_janitor: bool
    run_budget: bool
    run_queue_sweep: bool
    run_closed_pr_cleanup: bool = False
    closed_pr_ref: str = ""


@dataclass(frozen=True)
class CiPreExpected:
    run_owner_attestation: bool
    run_cache_janitor: bool
    run_cache_budget: bool
    require_live_budget: bool


def _ctx(
    event: str,
    *,
    ref: str = "refs/heads/main",
    action: str = "",
    workflow_run_event: str = "",
    workflow_run_conclusion: str = "",
    is_fork_pr: bool = False,
    pr_number: int | None = None,
    default_branch: str = "main",
) -> object:
    return PLAN.EventContext(
        event_kind=PLAN.parse_event_kind(event),
        ref=ref,
        pr_action=PLAN.parse_pr_action(action),
        workflow_run_event=PLAN.parse_event_kind(workflow_run_event),
        is_fork_pr=is_fork_pr,
        workflow_run_conclusion=PLAN.parse_workflow_run_conclusion(
            workflow_run_conclusion
        ),
        pr_number=pr_number,
        default_branch=default_branch,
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
            CacheBudgetExpected(False, False, False, False),
        ),
        (
            "pr-fork-opened",
            "pull_request",
            "refs/pull/42/merge",
            "opened",
            "",
            True,
            CacheBudgetExpected(False, False, False, False),
        ),
        (
            "pr-same-repo-closed",
            "pull_request",
            "refs/pull/42/merge",
            "closed",
            "",
            False,
            CacheBudgetExpected(False, False, False, False, True, "refs/pull/42/merge"),
        ),
        (
            "pr-fork-closed",
            "pull_request",
            "refs/pull/42/merge",
            "closed",
            "",
            True,
            CacheBudgetExpected(False, False, False, False, True, "refs/pull/42/merge"),
        ),
        (
            "push-main",
            "push",
            "refs/heads/main",
            "",
            "",
            False,
            CacheBudgetExpected(False, False, False, False),
        ),
        (
            "push-feature-branch",
            "push",
            "refs/heads/feat/foo",
            "",
            "",
            False,
            CacheBudgetExpected(False, False, False, False),
        ),
        (
            "push-merge-queue-temp-branch",
            "push",
            "refs/heads/gh-readonly-queue/main/pr-123-deadbeef",
            "",
            "",
            False,
            CacheBudgetExpected(False, False, False, False),
        ),
        (
            "merge-group",
            "merge_group",
            "refs/heads/gh-readonly-queue/main/pr-123-deadbeef",
            "",
            "",
            False,
            CacheBudgetExpected(False, False, False, False),
        ),
        (
            "workflow-run-main",
            "workflow_run",
            "refs/heads/main",
            "completed",
            "push",
            False,
            CacheBudgetExpected(True, True, False, False),
        ),
        (
            "workflow-run-merge-group",
            "workflow_run",
            "refs/heads/main",
            "completed",
            "merge_group",
            False,
            CacheBudgetExpected(False, False, False, True),
        ),
        (
            "schedule",
            "schedule",
            "refs/heads/main",
            "",
            "",
            False,
            CacheBudgetExpected(True, True, True, False),
        ),
        (
            "workflow-dispatch",
            "workflow_dispatch",
            "refs/heads/main",
            "",
            "",
            False,
            CacheBudgetExpected(True, False, True, True),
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
    expected: CacheBudgetExpected,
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
    actual = CacheBudgetExpected(
        run_ci_pre=decision.run_ci_pre,
        run_janitor=decision.run_janitor,
        run_budget=decision.run_budget,
        run_queue_sweep=decision.run_queue_sweep,
        run_closed_pr_cleanup=decision.run_closed_pr_cleanup,
        closed_pr_ref=decision.closed_pr_ref,
    )
    assert actual == expected, label
    assert decision.janitor_holders() <= 1, (label, decision)
    expected_run_budget = decision.run_ci_pre and event != "workflow_run"
    assert decision.run_budget is expected_run_budget, (label, decision)


@pytest.mark.parametrize(
    "ref",
    [
        "refs/heads/feat/foo",
        "refs/heads/fix/5628-cache-budget",
        "refs/heads/main",
        "refs/heads/gh-readonly-queue/main/pr-123-deadbeef",
    ],
)
def test_cache_budget_disables_all_push_events_defense_in_depth(ref: str) -> None:
    """soldr#5628: push events never schedule cache-budget.yml jobs."""
    decision = PLAN.decide_cache_budget(_ctx("push", ref=ref))
    assert decision.run_ci_pre is False, ref
    assert decision.run_janitor is False, ref
    assert decision.run_budget is False, ref
    assert decision.run_queue_sweep is False, ref
    assert decision.summary == "push-disabled", ref
    assert decision.janitor_holders() == 0, ref


@pytest.mark.parametrize(
    ("label", "workflow_run_event"),
    [
        ("workflow-run-main-cancelled", "push"),
        ("workflow-run-merge-group-cancelled", "merge_group"),
    ],
)
def test_cache_budget_skips_cancelled_workflow_run(
    label: str, workflow_run_event: str
) -> None:
    decision = PLAN.decide_cache_budget(
        _ctx(
            "workflow_run",
            action="completed",
            workflow_run_event=workflow_run_event,
            workflow_run_conclusion="cancelled",
        )
    )
    assert decision.run_ci_pre is False, label
    assert decision.run_janitor is False, label
    assert decision.run_budget is False, label
    assert decision.run_queue_sweep is False, label
    assert decision.summary == "workflow-run-cancelled", label
    assert decision.janitor_holders() == 0, label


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
            CiPreExpected(False, False, True, True),
        ),
        (
            "ci-pr-fork",
            "pull_request",
            True,
            False,
            False,
            CiPreExpected(False, False, True, False),
        ),
        (
            "ci-push-main",
            "push",
            False,
            False,
            False,
            CiPreExpected(False, False, True, True),
        ),
        (
            "ci-merge-group",
            "merge_group",
            False,
            False,
            False,
            CiPreExpected(False, False, True, True),
        ),
        (
            "ci-owner-attestation",
            "pull_request",
            False,
            True,
            False,
            CiPreExpected(True, False, False, False),
        ),
        # Even if a caller omits run-janitor=false, PR and merge_group never enter janitor
        (
            "direct-pr-same-repo",
            "pull_request",
            False,
            False,
            True,
            CiPreExpected(False, False, True, True),
        ),
        (
            "direct-merge-group",
            "merge_group",
            False,
            False,
            True,
            CiPreExpected(False, False, True, True),
        ),
        # cache-budget.yml callers
        (
            "budget-push-feature",
            "push",
            False,
            False,
            True,
            CiPreExpected(False, True, True, True),
        ),
        (
            "budget-workflow-run-main",
            "workflow_run",
            False,
            False,
            True,
            CiPreExpected(False, True, False, False),
        ),
        (
            "budget-schedule",
            "schedule",
            False,
            False,
            True,
            CiPreExpected(False, True, True, True),
        ),
        (
            "budget-dispatch-no-janitor",
            "workflow_dispatch",
            False,
            False,
            False,
            CiPreExpected(False, False, True, True),
        ),
    ],
)
def test_ci_pre_truth_table(
    label: str,
    event: str,
    is_fork: bool,
    check_owner: bool,
    run_janitor_input: bool,
    expected: CiPreExpected,
) -> None:
    decision = PLAN.decide_ci_pre(
        _ctx(event, is_fork_pr=is_fork),
        check_owner_attestation=check_owner,
        run_janitor_input=run_janitor_input,
    )
    actual = CiPreExpected(
        run_owner_attestation=decision.run_owner_attestation,
        run_cache_janitor=decision.run_cache_janitor,
        run_cache_budget=decision.run_cache_budget,
        require_live_budget=decision.require_live_budget,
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
    assert set(lines) == {"plan"}
    payload = json.loads(lines["plan"])
    assert payload == {
        "run_ci_pre": True,
        "run_janitor": False,
        "run_budget": True,
        "run_queue_sweep": True,
        "summary": "workflow-dispatch",
        "run_closed_pr_cleanup": False,
        "closed_pr_ref": "",
        "default_branch": "main",
    }

    event_file = tmp_path / "closed-pr.json"
    event_file.write_text(
        json.dumps(
            {
                "action": "closed",
                "repository": {"full_name": "forge-ci/soldr", "default_branch": "main"},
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
    assert set(lines2) == {"plan"}
    payload2 = json.loads(lines2["plan"])
    assert payload2 == {
        "run_ci_pre": False,
        "run_janitor": False,
        "run_budget": False,
        "run_queue_sweep": False,
        "summary": "pull-request-closed",
        "run_closed_pr_cleanup": True,
        "closed_pr_ref": "refs/pull/99/merge",
        "default_branch": "main",
    }

    cancelled_file = tmp_path / "cancelled-wf-run.json"
    cancelled_file.write_text(
        json.dumps(
            {
                "action": "completed",
                "workflow_run": {
                    "event": "push",
                    "head_branch": "main",
                    "conclusion": "cancelled",
                },
            }
        ),
        encoding="utf-8",
    )
    out3 = tmp_path / "github_output_3"
    monkeypatch.setenv("GITHUB_EVENT_NAME", "workflow_run")
    monkeypatch.setenv("GITHUB_EVENT_PATH", str(cancelled_file))
    assert PLAN.main(["--surface", "cache-budget", "--github-output", str(out3)]) == 0
    lines3 = dict(
        line.split("=", 1) for line in out3.read_text(encoding="utf-8").splitlines()
    )
    assert set(lines3) == {"plan"}
    payload3 = json.loads(lines3["plan"])
    assert payload3 == {
        "run_ci_pre": False,
        "run_janitor": False,
        "run_budget": False,
        "run_queue_sweep": False,
        "summary": "workflow-run-cancelled",
        "run_closed_pr_cleanup": False,
        "closed_pr_ref": "",
        "default_branch": "main",
    }


def test_closed_pr_without_valid_number_fails_closed_and_propagates_default_branch() -> (
    None
):
    missing = PLAN.decide_cache_budget(
        _ctx("pull_request", ref="refs/heads/main", action="closed", pr_number=None)
    )
    assert missing.run_closed_pr_cleanup is False
    assert missing.closed_pr_ref == ""

    custom = PLAN.decide_cache_budget(
        _ctx(
            "pull_request",
            ref="refs/heads/main",
            action="closed",
            pr_number=777,
            default_branch="trunk",
        )
    )
    assert custom.run_closed_pr_cleanup is True
    assert custom.closed_pr_ref == "refs/pull/777/merge"
    assert custom.default_branch == "trunk"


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
