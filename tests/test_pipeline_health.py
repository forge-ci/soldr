"""Unit tests for `ci/pipeline_health.py` circuit-breaker probe (soldr#5413)."""

from __future__ import annotations

import json

import pytest
from pipeline_health_helpers import (
    _cancelled_graphql,
    _CancelledCheckSpec,
    _fixed_clock,
    _green_routes,
    _make_runner,
    _mq_graphql,
    _MqEventSpec,
    _Route,
    _runs_json,
    _RunSpec,
    ph,
)


def test_green_pipeline_exits_zero(capsys: pytest.CaptureFixture[str]) -> None:
    runner = _make_runner(_green_routes())
    code = ph.main(["--json"], runner=runner, clock=_fixed_clock)
    assert code == 0
    payload = json.loads(capsys.readouterr().out)
    assert payload["verdict"] == "GREEN"
    assert payload["exit_code"] == 0
    assert all(sig["level"] == "OK" for sig in payload["signals"])


def test_degraded_daily_scheduled_streak_exits_one() -> None:
    routes = [
        _Route(
            "benchmark-stats.yml/runs?event=schedule",
            ph.CommandOutput(
                0,
                _runs_json(
                    [
                        _RunSpec(
                            2003,
                            "completed",
                            "failure",
                            "Bench",
                            "https://github.com/forge-ci/soldr/actions/runs/2003",
                        ),
                        _RunSpec(
                            2002,
                            "completed",
                            "failure",
                            "Bench",
                            "https://github.com/forge-ci/soldr/actions/runs/2002",
                        ),
                        _RunSpec(
                            2001,
                            "completed",
                            "failure",
                            "Bench",
                            "https://github.com/forge-ci/soldr/actions/runs/2001",
                        ),
                    ]
                ),
                "",
            ),
        ),
        *_green_routes(),
    ]
    report = ph.probe_pipeline_health(runner=_make_runner(routes), clock=_fixed_clock)
    assert report.verdict is ph.PipelineVerdict.DEGRADED
    assert ph.verdict_exit_code(report.verdict) == 1
    cb5 = next(
        s for s in report.signals if s.code is ph.SignalCode.CB5_SCHEDULED_SUITES
    )
    assert cb5.level is ph.SignalLevel.DEGRADED
    assert "Benchmark Stats (3x)" in cb5.summary


def test_degraded_weekly_scheduled_streak_exits_one() -> None:
    routes = [
        _Route(
            "win-gnu-smoke.yml/runs?event=schedule",
            ph.CommandOutput(
                0,
                _runs_json(
                    [
                        _RunSpec(
                            3002,
                            "completed",
                            "timed_out",
                            "win-gnu",
                            "https://github.com/forge-ci/soldr/actions/runs/3002",
                        ),
                        _RunSpec(
                            3001,
                            "completed",
                            "failure",
                            "win-gnu",
                            "https://github.com/forge-ci/soldr/actions/runs/3001",
                        ),
                    ]
                ),
                "",
            ),
        ),
        *_green_routes(),
    ]
    report = ph.probe_pipeline_health(runner=_make_runner(routes), clock=_fixed_clock)
    assert report.verdict is ph.PipelineVerdict.DEGRADED
    assert ph.verdict_exit_code(report.verdict) == 1
    cb5 = next(
        s for s in report.signals if s.code is ph.SignalCode.CB5_SCHEDULED_SUITES
    )
    assert "win-gnu link smoke (2x)" in cb5.summary


def test_newer_main_workflow_dispatch_success_clears_degraded_weekly_streak() -> None:
    """soldr#5798: a newer passing main-branch workflow_dispatch recovery run
    clears a stale weekly scheduled failure streak immediately."""
    scheduled_json = json.dumps(
        {
            "workflow_runs": [
                {
                    "id": 52297791470,
                    "name": "Dylint Cache Acceptance",
                    "event": "schedule",
                    "head_branch": "main",
                    "head_sha": "2" * 40,
                    "status": "completed",
                    "conclusion": "failure",
                    "display_title": "Dylint Cache Acceptance",
                    "html_url": "https://github.com/forge-ci/soldr/actions/runs/52297791470",
                    "created_at": "2026-12-28T12:45:28Z",
                },
                {
                    "id": 50790549423,
                    "name": "Dylint Cache Acceptance",
                    "event": "schedule",
                    "head_branch": "main",
                    "head_sha": "3" * 40,
                    "status": "completed",
                    "conclusion": "failure",
                    "display_title": "Dylint Cache Acceptance",
                    "html_url": "https://github.com/forge-ci/soldr/actions/runs/50790549423",
                    "created_at": "2026-12-21T11:27:57Z",
                },
            ]
        }
    )
    dispatch_json = json.dumps(
        {
            "workflow_runs": [
                {
                    "id": 52372091078,
                    "name": "Dylint Cache Acceptance",
                    "event": "workflow_dispatch",
                    "head_branch": "main",
                    "head_sha": "4" * 40,
                    "status": "completed",
                    "conclusion": "success",
                    "display_title": "Dylint Cache Acceptance",
                    "html_url": "https://github.com/forge-ci/soldr/actions/runs/52372091078",
                    "created_at": "2026-12-28T19:47:39Z",
                }
            ]
        }
    )
    routes = [
        _Route(
            "dylint-cache-acceptance.yml/runs?event=schedule",
            ph.CommandOutput(0, scheduled_json, ""),
        ),
        _Route(
            "dylint-cache-acceptance.yml/runs?branch=main&event=workflow_dispatch",
            ph.CommandOutput(0, dispatch_json, ""),
        ),
        *_green_routes(),
    ]
    report = ph.probe_pipeline_health(runner=_make_runner(routes), clock=_fixed_clock)
    assert report.verdict is ph.PipelineVerdict.GREEN
    cb5 = next(
        s for s in report.signals if s.code is ph.SignalCode.CB5_SCHEDULED_SUITES
    )
    assert cb5.level is ph.SignalLevel.OK


def test_older_or_non_success_workflow_dispatch_does_not_clear_weekly_streak() -> None:
    """Only a newer completed SUCCESS dispatch on main clears a degraded streak."""
    scheduled_json = json.dumps(
        {
            "workflow_runs": [
                {
                    "id": 52297791470,
                    "name": "Dylint Cache Acceptance",
                    "event": "schedule",
                    "head_branch": "main",
                    "head_sha": "2" * 40,
                    "status": "completed",
                    "conclusion": "failure",
                    "display_title": "Dylint Cache Acceptance",
                    "html_url": "https://github.com/forge-ci/soldr/actions/runs/52297791470",
                    "created_at": "2026-12-28T12:45:28Z",
                },
                {
                    "id": 50790549423,
                    "name": "Dylint Cache Acceptance",
                    "event": "schedule",
                    "head_branch": "main",
                    "head_sha": "3" * 40,
                    "status": "completed",
                    "conclusion": "failure",
                    "display_title": "Dylint Cache Acceptance",
                    "html_url": "https://github.com/forge-ci/soldr/actions/runs/50790549423",
                    "created_at": "2026-12-21T11:27:57Z",
                },
            ]
        }
    )
    dispatch_json = json.dumps(
        {
            "workflow_runs": [
                {
                    "id": 52372091099,
                    "name": "Dylint Cache Acceptance",
                    "event": "workflow_dispatch",
                    "head_branch": "main",
                    "head_sha": "5" * 40,
                    "status": "completed",
                    "conclusion": "skipped",
                    "display_title": "Dylint Cache Acceptance",
                    "html_url": "https://github.com/forge-ci/soldr/actions/runs/52372091099",
                    "created_at": "2026-12-28T20:00:00Z",
                },
                {
                    "id": 50000000001,
                    "name": "Dylint Cache Acceptance",
                    "event": "workflow_dispatch",
                    "head_branch": "main",
                    "head_sha": "1" * 40,
                    "status": "completed",
                    "conclusion": "success",
                    "display_title": "Dylint Cache Acceptance",
                    "html_url": "https://github.com/forge-ci/soldr/actions/runs/50000000001",
                    "created_at": "2026-12-20T10:00:00Z",
                },
            ]
        }
    )
    routes = [
        _Route(
            "dylint-cache-acceptance.yml/runs?event=schedule",
            ph.CommandOutput(0, scheduled_json, ""),
        ),
        _Route(
            "dylint-cache-acceptance.yml/runs?branch=main&event=workflow_dispatch",
            ph.CommandOutput(0, dispatch_json, ""),
        ),
        *_green_routes(),
    ]
    report = ph.probe_pipeline_health(runner=_make_runner(routes), clock=_fixed_clock)
    assert report.verdict is ph.PipelineVerdict.DEGRADED
    cb5 = next(
        s for s in report.signals if s.code is ph.SignalCode.CB5_SCHEDULED_SUITES
    )
    assert cb5.level is ph.SignalLevel.DEGRADED
    assert "Dylint Cache Acceptance (2x)" in cb5.summary


def test_degraded_cancelled_open_pr_checks_exits_one() -> None:
    routes = [
        _Route(
            "statusCheckRollup",
            ph.CommandOutput(
                0,
                _cancelled_graphql(
                    [
                        _CancelledCheckSpec(
                            5412,
                            "feat: something",
                            "CI Pre / Cache janitor",
                            "CANCELLED",
                            998877,
                            "https://github.com/forge-ci/soldr/runs/998877",
                        )
                    ]
                ),
                "",
            ),
        ),
        *_green_routes(),
    ]
    report = ph.probe_pipeline_health(runner=_make_runner(routes), clock=_fixed_clock)
    assert report.verdict is ph.PipelineVerdict.DEGRADED
    cb4 = next(
        s for s in report.signals if s.code is ph.SignalCode.CB4_CANCELLED_CHECKS
    )
    assert cb4.level is ph.SignalLevel.DEGRADED
    assert "CI Pre / Cache janitor" in cb4.summary
    assert "--annotations" in cb4.summary


def test_red_main_ci_exits_two() -> None:
    routes = [
        _Route(
            "ci.yml/runs?branch=main",
            ph.CommandOutput(
                0,
                _runs_json(
                    [
                        _RunSpec(
                            4001,
                            "completed",
                            "failure",
                            "CI",
                            "https://github.com/forge-ci/soldr/actions/runs/4001",
                        )
                    ]
                ),
                "",
            ),
        ),
        *_green_routes(),
    ]
    report = ph.probe_pipeline_health(runner=_make_runner(routes), clock=_fixed_clock)
    assert report.verdict is ph.PipelineVerdict.RED_STOP_THE_LINE
    assert ph.verdict_exit_code(report.verdict) == 2
    table = ph.format_health_table(report)
    assert "VERDICT: RED_STOP_THE_LINE" in table
    assert "https://github.com/forge-ci/soldr/actions/runs/4001" in table


def test_red_merge_queue_two_ejections_in_24h_exits_two() -> None:
    routes = [
        _Route(
            "ci.yml/runs?event=merge_group",
            ph.CommandOutput(
                0,
                _runs_json(
                    [
                        _RunSpec(
                            4101,
                            "completed",
                            "failure",
                            "MQ",
                            "https://github.com/forge-ci/soldr/actions/runs/4101",
                            created_at="2026-12-26T15:00:00Z",
                        )
                    ]
                ),
                "",
            ),
        ),
        _Route(
            "REMOVED_FROM_MERGE_QUEUE_EVENT",
            ph.CommandOutput(
                0,
                _mq_graphql(
                    [
                        _MqEventSpec(5401, "2026-12-26T10:00:00Z", "CHECKS_FAILED"),
                        _MqEventSpec(5402, "2026-12-26T15:00:00Z", "CHECKS_FAILED"),
                    ]
                ),
                "",
            ),
        ),
        *_green_routes(),
    ]
    report = ph.probe_pipeline_health(runner=_make_runner(routes), clock=_fixed_clock)
    assert report.verdict is ph.PipelineVerdict.RED_STOP_THE_LINE
    assert ph.verdict_exit_code(report.verdict) == 2
    cb2 = next(s for s in report.signals if s.code is ph.SignalCode.CB2_MERGE_QUEUE)
    assert cb2.level is ph.SignalLevel.RED
    assert "2 merge-queue ejections in 24h" in cb2.summary


def test_cb2_red_on_active_merge_group_failure_with_single_ejection() -> None:
    routes = [
        _Route(
            "ci.yml/runs?event=merge_group",
            ph.CommandOutput(
                0,
                _runs_json(
                    [
                        _RunSpec(
                            4102,
                            "completed",
                            "failure",
                            "MQ",
                            "https://github.com/forge-ci/soldr/actions/runs/4102",
                            created_at="2026-12-26T19:00:00Z",
                        )
                    ]
                ),
                "",
            ),
        ),
        _Route(
            "REMOVED_FROM_MERGE_QUEUE_EVENT",
            ph.CommandOutput(
                0,
                _mq_graphql(
                    [
                        _MqEventSpec(5410, "2026-12-26T19:05:00Z", "CHECKS_FAILED"),
                    ]
                ),
                "",
            ),
        ),
        *_green_routes(),
    ]
    report = ph.probe_pipeline_health(runner=_make_runner(routes), clock=_fixed_clock)
    assert report.verdict is ph.PipelineVerdict.RED_STOP_THE_LINE
    assert ph.verdict_exit_code(report.verdict) == 2
    cb2 = next(s for s in report.signals if s.code is ph.SignalCode.CB2_MERGE_QUEUE)
    assert cb2.level is ph.SignalLevel.RED
    assert "#4102" in cb2.summary
    assert "#5410" in cb2.summary


def test_cb2_red_when_two_ejections_occur_after_latest_passing_merge_group() -> None:
    routes = [
        _Route(
            "ci.yml/runs?event=merge_group",
            ph.CommandOutput(
                0,
                _runs_json(
                    [
                        _RunSpec(
                            4103,
                            "completed",
                            "success",
                            "MQ",
                            "https://github.com/forge-ci/soldr/actions/runs/4103",
                            created_at="2026-12-26T16:00:00Z",
                        )
                    ]
                ),
                "",
            ),
        ),
        _Route(
            "REMOVED_FROM_MERGE_QUEUE_EVENT",
            ph.CommandOutput(
                0,
                _mq_graphql(
                    [
                        _MqEventSpec(5421, "2026-12-26T18:30:00Z", "MERGE_CONFLICT"),
                        _MqEventSpec(5422, "2026-12-26T19:15:00Z", "CHECKS_FAILED"),
                    ]
                ),
                "",
            ),
        ),
        *_green_routes(),
    ]
    report = ph.probe_pipeline_health(runner=_make_runner(routes), clock=_fixed_clock)
    assert report.verdict is ph.PipelineVerdict.RED_STOP_THE_LINE
    assert ph.verdict_exit_code(report.verdict) == 2
    cb2 = next(s for s in report.signals if s.code is ph.SignalCode.CB2_MERGE_QUEUE)
    assert cb2.level is ph.SignalLevel.RED
    assert "2 merge-queue ejections in 24h" in cb2.summary


def test_cb2_recovers_from_historical_ejections_when_newer_merge_group_passes() -> None:
    """soldr#5798: 2 prior ejections in 24h followed by a newer passing merge_group
    run downgrade CB-2 from RED_STOP_THE_LINE to advisory DEGRADED (does not block).
    """
    routes = [
        _Route(
            "ci.yml/runs?event=merge_group",
            ph.CommandOutput(
                0,
                _runs_json(
                    [
                        _RunSpec(
                            4104,
                            "completed",
                            "success",
                            "MQ",
                            "https://github.com/forge-ci/soldr/actions/runs/4104",
                            created_at="2026-12-26T18:00:00Z",
                        ),
                        _RunSpec(
                            4100,
                            "completed",
                            "failure",
                            "MQ",
                            "https://github.com/forge-ci/soldr/actions/runs/4100",
                            created_at="2026-12-26T15:00:00Z",
                        ),
                    ]
                ),
                "",
            ),
        ),
        _Route(
            "REMOVED_FROM_MERGE_QUEUE_EVENT",
            ph.CommandOutput(
                0,
                _mq_graphql(
                    [
                        _MqEventSpec(5796, "2026-12-26T10:00:00Z", "CHECKS_FAILED"),
                        _MqEventSpec(5797, "2026-12-26T15:00:00Z", "CHECKS_FAILED"),
                    ]
                ),
                "",
            ),
        ),
        *_green_routes(),
    ]
    report = ph.probe_pipeline_health(runner=_make_runner(routes), clock=_fixed_clock)
    assert report.verdict is ph.PipelineVerdict.DEGRADED
    assert ph.verdict_exit_code(report.verdict) == 1
    cb2 = next(s for s in report.signals if s.code is ph.SignalCode.CB2_MERGE_QUEUE)
    assert cb2.level is ph.SignalLevel.DEGRADED
    assert "recovered" in cb2.summary
    assert "#4104" in cb2.summary
    assert "#5796" in cb2.summary
    assert "#5797" in cb2.summary


def test_cb2_mixed_recovered_and_single_post_pass_ejection_is_degraded() -> None:
    """1 prior ejection before passing run + 1 newer ejection after passing run
    has only 1 active ejection -> DEGRADED, not RED_STOP_THE_LINE.
    """
    routes = [
        _Route(
            "ci.yml/runs?event=merge_group",
            ph.CommandOutput(
                0,
                _runs_json(
                    [
                        _RunSpec(
                            4105,
                            "completed",
                            "success",
                            "MQ",
                            "https://github.com/forge-ci/soldr/actions/runs/4105",
                            created_at="2026-12-26T16:00:00Z",
                        )
                    ]
                ),
                "",
            ),
        ),
        _Route(
            "REMOVED_FROM_MERGE_QUEUE_EVENT",
            ph.CommandOutput(
                0,
                _mq_graphql(
                    [
                        _MqEventSpec(5430, "2026-12-26T10:00:00Z", "CHECKS_FAILED"),
                        _MqEventSpec(5431, "2026-12-26T18:30:00Z", "MERGE_CONFLICT"),
                    ]
                ),
                "",
            ),
        ),
        *_green_routes(),
    ]
    report = ph.probe_pipeline_health(runner=_make_runner(routes), clock=_fixed_clock)
    assert report.verdict is ph.PipelineVerdict.DEGRADED
    assert ph.verdict_exit_code(report.verdict) == 1
    cb2 = next(s for s in report.signals if s.code is ph.SignalCode.CB2_MERGE_QUEUE)
    assert cb2.level is ph.SignalLevel.DEGRADED
    assert "1 merge-queue ejection in 24h (#5431)" in cb2.summary
    assert "1 prior recovered" in cb2.summary


def test_cb2_fails_closed_red_when_passing_run_has_no_timestamp() -> None:
    routes = [
        _Route(
            "ci.yml/runs?event=merge_group",
            ph.CommandOutput(
                0,
                _runs_json(
                    [
                        _RunSpec(
                            4106,
                            "completed",
                            "success",
                            "MQ",
                            "https://github.com/forge-ci/soldr/actions/runs/4106",
                            created_at="",
                        )
                    ]
                ),
                "",
            ),
        ),
        _Route(
            "REMOVED_FROM_MERGE_QUEUE_EVENT",
            ph.CommandOutput(
                0,
                _mq_graphql(
                    [
                        _MqEventSpec(5440, "2026-12-26T10:00:00Z", "CHECKS_FAILED"),
                        _MqEventSpec(5441, "2026-12-26T15:00:00Z", "CHECKS_FAILED"),
                    ]
                ),
                "",
            ),
        ),
        *_green_routes(),
    ]
    report = ph.probe_pipeline_health(runner=_make_runner(routes), clock=_fixed_clock)
    assert report.verdict is ph.PipelineVerdict.RED_STOP_THE_LINE
    cb2 = next(s for s in report.signals if s.code is ph.SignalCode.CB2_MERGE_QUEUE)
    assert cb2.level is ph.SignalLevel.RED


def test_cb2_ignores_normal_merged_queue_removals() -> None:
    """soldr#5798: GitHub emits RemovedFromMergeQueueEvent(reason='merged') for
    every PR that merges cleanly through the merge queue; those are NOT ejections.
    """
    routes = [
        _Route(
            "REMOVED_FROM_MERGE_QUEUE_EVENT",
            ph.CommandOutput(
                0,
                _mq_graphql(
                    [
                        _MqEventSpec(5796, "2026-12-26T18:10:00Z", "merged"),
                        _MqEventSpec(5797, "2026-12-26T19:10:00Z", "MERGED"),
                    ]
                ),
                "",
            ),
        ),
        *_green_routes(),
    ]
    report = ph.probe_pipeline_health(runner=_make_runner(routes), clock=_fixed_clock)
    assert report.verdict is ph.PipelineVerdict.GREEN
    assert ph.verdict_exit_code(report.verdict) == 0
    cb2 = next(s for s in report.signals if s.code is ph.SignalCode.CB2_MERGE_QUEUE)
    assert cb2.level is ph.SignalLevel.OK
    assert cb2.summary == "0 merge-queue ejections in 24h"


def test_red_auto_release_and_duplicate_attempt_issues_exit_two() -> None:
    routes = [
        _Route(
            "auto-release.yml/runs",
            ph.CommandOutput(
                0,
                _runs_json(
                    [
                        _RunSpec(
                            5001,
                            "completed",
                            "failure",
                            "Release deadbeef",
                            "https://github.com/forge-ci/soldr/actions/runs/5001",
                        )
                    ]
                ),
                "",
            ),
        ),
        _Route(
            "issues?state=open",
            ph.CommandOutput(
                0,
                json.dumps(
                    [
                        {
                            "number": 5400,
                            "title": "release attempt v0.9.70 @ aaaa11112222",
                            "html_url": "https://github.com/forge-ci/soldr/issues/5400",
                        },
                        {
                            "number": 5401,
                            "title": "release attempt v0.9.70 @ aaaa11112222",
                            "html_url": "https://github.com/forge-ci/soldr/issues/5401",
                        },
                    ]
                ),
                "",
            ),
        ),
        *_green_routes(),
    ]
    report = ph.probe_pipeline_health(runner=_make_runner(routes), clock=_fixed_clock)
    assert report.verdict is ph.PipelineVerdict.RED_STOP_THE_LINE
    cb3 = next(s for s in report.signals if s.code is ph.SignalCode.CB3_AUTO_RELEASE)
    assert cb3.level is ph.SignalLevel.RED
    assert "Auto Release run #5001 failed" in cb3.summary
    assert "2 duplicate open release attempt issues" in cb3.summary


def test_annotations_cli_parses_failed_and_cancelled_jobs(
    capsys: pytest.CaptureFixture[str],
) -> None:
    routes = [
        _Route(
            "actions/runs/98765/jobs",
            ph.CommandOutput(
                0,
                json.dumps(
                    {
                        "jobs": [
                            {
                                "id": 111,
                                "name": "Lint",
                                "status": "completed",
                                "conclusion": "success",
                                "html_url": "https://example.invalid/111",
                            },
                            {
                                "id": 222,
                                "name": "CI Pre / Cache janitor",
                                "status": "completed",
                                "conclusion": "cancelled",
                                "html_url": "https://example.invalid/222",
                            },
                            {
                                "id": 333,
                                "name": "macOS ARM64 smoke",
                                "status": "completed",
                                "conclusion": "failure",
                                "html_url": "https://example.invalid/333",
                            },
                        ]
                    }
                ),
                "",
            ),
        ),
        _Route(
            "check-runs/222/annotations",
            ph.CommandOutput(
                0,
                json.dumps(
                    [
                        {
                            "annotation_level": "failure",
                            "title": "Concurrency cancel",
                            "message": "The run was canceled by a newer commit.",
                            "path": ".github/workflows/ci-pre.yml",
                            "start_line": 12,
                        }
                    ]
                ),
                "",
            ),
        ),
        _Route(
            "check-runs/333/annotations",
            ph.CommandOutput(0, json.dumps([]), ""),
        ),
    ]
    code = ph.main(["--annotations", "98765", "--json"], runner=_make_runner(routes))
    assert code == 0
    payload = json.loads(capsys.readouterr().out)
    assert payload["run_id"] == 98765
    anns = payload["annotations"]
    assert len(anns) == 2
    assert anns[0]["job_id"] == 222
    assert anns[0]["job_conclusion"] == "cancelled"
    assert anns[0]["level"] == "failure"
    assert "newer commit" in anns[0]["message"]
    assert anns[1]["job_id"] == 333
    assert anns[1]["title"] == "no-annotations"
