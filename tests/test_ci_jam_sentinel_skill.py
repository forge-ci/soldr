"""Unit tests for soldr-ci-sentinel skill and ci_jam_scan.py deterministic classifier."""

from __future__ import annotations

import json
import re
from pathlib import Path
from typing import Any

from conftest import load_script_module

REPO_ROOT = Path(__file__).resolve().parents[1]
SKILL_DIR = REPO_ROOT / ".claude" / "skills" / "soldr-ci-sentinel"
SKILL_MD = SKILL_DIR / "SKILL.md"

scan = load_script_module(SKILL_DIR / "ci_jam_scan.py", "soldr_ci_jam_scan")
tool_guard = load_script_module(
    REPO_ROOT / ".claude" / "hooks" / "tool_guard.py", "soldr_ci_sentinel_tool_guard"
)

FENCED_BASH_RE = re.compile(
    r"```(?:bash|sh|shell)\s*\n(.*?)```",
    re.DOTALL | re.IGNORECASE,
)


def _check(
    name: str,
    outcome: Any,
    *,
    run_id: int = 1001,
    job_id: int = 2001,
) -> Any:
    return scan.CheckEntry(
        name=name,
        workflow_name="CI",
        outcome=outcome,
        details_url=f"https://github.com/forge-ci/soldr/actions/runs/{run_id}/job/{job_id}",
        run_id=run_id,
        job_id=job_id,
    )


def _pr(
    number: int,
    *,
    is_draft: bool = False,
    has_auto_merge: bool = True,
    checks: tuple[Any, ...] = (),
) -> Any:
    return scan.PullRequestSnapshot(
        number=number,
        title=f"PR #{number}",
        is_draft=is_draft,
        head_ref_name=f"feat/pr-{number}",
        head_ref_oid=f"{number:040x}",
        base_ref_name="main",
        updated_at="2026-12-29T10:00:00Z",
        has_auto_merge=has_auto_merge,
        checks=checks,
    )


def _run(
    run_id: int,
    event: Any,
    conclusion: Any,
) -> Any:
    return scan.WorkflowRunSnapshot(
        database_id=run_id,
        event=event,
        head_sha="3bf975b67ab08ea2c88f6badc1604a23b2e0dad4",
        status=scan.RunStatus.COMPLETED,
        conclusion=conclusion,
        created_at="2026-12-29T11:27:26Z",
        display_title="CI",
    )


def test_clear_when_prs_and_main_are_healthy() -> None:
    prs = (
        _pr(
            5901,
            has_auto_merge=True,
            checks=(
                _check("Lint", scan.CheckOutcome.PASSING),
                _check("Linux x64", scan.CheckOutcome.PASSING),
            ),
        ),
        _pr(
            5902,
            is_draft=True,
            has_auto_merge=False,
            checks=(_check("Lint", scan.CheckOutcome.PENDING),),
        ),
    )
    runs = (
        _run(10, scan.WorkflowEvent.PUSH, scan.RunConclusion.SUCCESS),
        _run(11, scan.WorkflowEvent.MERGE_GROUP, scan.RunConclusion.SUCCESS),
    )

    report = scan.classify_jam_report(
        "forge-ci/soldr",
        prs,
        runs,
        scanned_at="2026-12-29T18:00:00Z",
    )
    assert report.verdict is scan.JamVerdict.CLEAR
    assert scan.verdict_exit_code(report.verdict) == 0
    assert report.clusters == ()
    assert report.stranded_green_ready_prs == ()
    assert not report.main_health.is_red


def test_jammed_when_two_or_more_ready_prs_share_failing_check() -> None:
    """Reproduces the #5875/#5870/#5863 Linux x64 contributor_mode jam cluster."""
    prs = (
        _pr(
            5875,
            checks=(
                _check("Linux x64", scan.CheckOutcome.FAILING, job_id=587501),
                _check("CI summary", scan.CheckOutcome.FAILING, job_id=587502),
            ),
        ),
        _pr(
            5870,
            checks=(
                _check("Linux x64", scan.CheckOutcome.FAILING, job_id=587001),
                _check("CI summary", scan.CheckOutcome.FAILING, job_id=587002),
            ),
        ),
        _pr(
            5863,
            checks=(
                _check("Linux x64", scan.CheckOutcome.FAILING, job_id=586301),
                _check("CI summary", scan.CheckOutcome.FAILING, job_id=586302),
            ),
        ),
    )
    runs = (_run(20, scan.WorkflowEvent.PUSH, scan.RunConclusion.SUCCESS),)

    report = scan.classify_jam_report(
        "forge-ci/soldr",
        prs,
        runs,
        scanned_at="2026-12-29T18:00:00Z",
    )
    assert report.verdict is scan.JamVerdict.JAMMED_STOP_THE_LINE
    assert scan.verdict_exit_code(report.verdict) == 2
    assert len(report.clusters) == 1
    cluster = report.clusters[0]
    assert cluster.is_jam is True
    assert cluster.signature == ("Linux x64",)
    assert cluster.ready_pr_numbers == (5875, 5870, 5863)
    assert cluster.draft_pr_numbers == ()


def test_jammed_when_three_or_more_draft_prs_share_ci_mode_failure() -> None:
    """Reproduces the 9-agent #5848..#5856 stale-base CI mode pileup."""
    prs = tuple(
        _pr(
            number,
            is_draft=True,
            has_auto_merge=False,
            checks=(
                _check("CI mode", scan.CheckOutcome.FAILING, job_id=number * 10),
                _check("CI summary", scan.CheckOutcome.FAILING, job_id=number * 10 + 1),
            ),
        )
        for number in (5848, 5849, 5850, 5851)
    )
    runs = (_run(30, scan.WorkflowEvent.PUSH, scan.RunConclusion.SUCCESS),)

    report = scan.classify_jam_report(
        "forge-ci/soldr",
        prs,
        runs,
        scanned_at="2026-12-29T18:00:00Z",
    )
    assert report.verdict is scan.JamVerdict.JAMMED_STOP_THE_LINE
    assert scan.verdict_exit_code(report.verdict) == 2
    assert len(report.clusters) == 1
    cluster = report.clusters[0]
    assert cluster.is_jam is True
    assert cluster.signature == ("CI mode",)
    assert cluster.ready_pr_numbers == ()
    assert cluster.draft_pr_numbers == (5851, 5850, 5849, 5848)


def test_degraded_when_green_ready_prs_lose_auto_merge() -> None:
    """Reproduces #5864/#5694 MQ-eviction stranding with autoMergeRequest == None."""
    prs = (
        _pr(
            5864,
            is_draft=False,
            has_auto_merge=False,
            checks=(
                _check("Lint", scan.CheckOutcome.PASSING),
                _check("CI summary", scan.CheckOutcome.PASSING),
            ),
        ),
        _pr(
            5694,
            is_draft=False,
            has_auto_merge=False,
            checks=(
                _check("Lint", scan.CheckOutcome.PASSING),
                _check("CI summary", scan.CheckOutcome.PASSING),
            ),
        ),
    )
    runs = (_run(40, scan.WorkflowEvent.PUSH, scan.RunConclusion.SUCCESS),)

    report = scan.classify_jam_report(
        "forge-ci/soldr",
        prs,
        runs,
        scanned_at="2026-12-29T18:00:00Z",
    )
    assert report.verdict is scan.JamVerdict.DEGRADED
    assert scan.verdict_exit_code(report.verdict) == 1
    assert [p.number for p in report.stranded_green_ready_prs] == [5864, 5694]


def test_json_serialization_and_exit_code_mapping() -> None:
    assert scan.verdict_exit_code(scan.JamVerdict.CLEAR) == 0
    assert scan.verdict_exit_code(scan.JamVerdict.DEGRADED) == 1
    assert scan.verdict_exit_code(scan.JamVerdict.JAMMED_STOP_THE_LINE) == 2

    prs = (
        _pr(
            5864,
            has_auto_merge=False,
            checks=(_check("Lint", scan.CheckOutcome.PASSING),),
        ),
    )
    runs = (_run(50, scan.WorkflowEvent.PUSH, scan.RunConclusion.SUCCESS),)
    report = scan.classify_jam_report(
        "forge-ci/soldr",
        prs,
        runs,
        scanned_at="2026-12-29T18:00:00Z",
    )
    payload = json.loads(json.dumps(report.to_json_dict()))
    assert payload["repo"] == "forge-ci/soldr"
    assert payload["verdict"] == "DEGRADED"
    assert payload["exit_code"] == 1
    stranded = payload["stranded_green_ready_prs"]
    assert len(stranded) == 1
    assert stranded[0]["number"] == 5864


def test_sentinel_skill_exists_covers_contract_and_passes_tool_guard() -> None:
    assert SKILL_MD.is_file(), f"missing skill: {SKILL_MD}"
    text = SKILL_MD.read_text(encoding="utf-8")
    assert text.startswith("---\n")
    for marker in (
        "name: soldr-ci-sentinel",
        "ci_jam_scan.py",
        "pipeline_health.py",
        "RED -> GREEN",
        "pr-stack-land",
    ):
        assert marker in text, f"{SKILL_MD} missing {marker!r}"
    assert "zackees/soldr" not in text

    violations: list[str] = []
    for match in FENCED_BASH_RE.finditer(text):
        for raw_line in match.group(1).splitlines():
            stripped = raw_line.strip()
            if not stripped or stripped.startswith("#"):
                continue
            blocked = tool_guard.check_command(stripped)
            if blocked is not None:
                tool, reason = blocked
                violations.append(f"`{stripped}` blocked ({tool}): {reason}")
    assert violations == [], "tool_guard blocked skill commands:\n" + "\n".join(
        violations
    )
