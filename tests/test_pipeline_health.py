"""Unit tests for `ci/pipeline_health.py` circuit-breaker probe (soldr#5413)."""

from __future__ import annotations

import json
import sys
from collections.abc import Sequence
from dataclasses import dataclass
from datetime import datetime, timezone
from pathlib import Path

import pytest

ROOT = Path(__file__).resolve().parents[1]
if str(ROOT / "ci") not in sys.path:
    sys.path.insert(0, str(ROOT / "ci"))

import pipeline_health as ph  # noqa: E402  # pylint: disable=wrong-import-position

FIXED_NOW = datetime(2026, 12, 26, 20, 0, 0, tzinfo=timezone.utc)


def _fixed_clock() -> datetime:
    return FIXED_NOW


@dataclass(frozen=True)
class _Route:
    needle: str
    output: ph.CommandOutput


def _make_runner(
    routes: Sequence[_Route],
    *,
    default_stdout: str = '{"workflow_runs": []}',
) -> ph.CommandRunner:
    def _run(args: Sequence[str], _timeout: float) -> ph.CommandOutput:
        joined = " ".join(args)
        for route in routes:
            if route.needle in joined:
                return route.output
        return ph.CommandOutput(returncode=0, stdout=default_stdout, stderr="")

    return _run


@dataclass(frozen=True)
class _RunSpec:
    run_id: int
    status: str
    conclusion: str
    title: str
    url: str
    created_at: str = "2026-12-26T18:00:00Z"


@dataclass(frozen=True)
class _MqEventSpec:
    pr_num: int
    created_at: str
    reason: str


@dataclass(frozen=True)
class _CancelledCheckSpec:
    pr_num: int
    pr_title: str
    check_name: str
    conclusion: str
    check_id: int
    url: str


def _runs_json(items: Sequence[_RunSpec]) -> str:
    """Build GitHub Actions workflow_runs JSON from typed _RunSpec entries."""
    return json.dumps(
        {
            "workflow_runs": [
                {
                    "id": item.run_id,
                    "name": "CI",
                    "event": "push",
                    "head_branch": "main",
                    "head_sha": "a" * 40,
                    "status": item.status,
                    "conclusion": item.conclusion,
                    "display_title": item.title,
                    "html_url": item.url,
                    "created_at": item.created_at,
                }
                for item in items
            ]
        }
    )


def _mq_graphql(events: Sequence[_MqEventSpec]) -> str:
    return json.dumps(
        {
            "data": {
                "repository": {
                    "pullRequests": {
                        "nodes": [
                            {
                                "number": ev.pr_num,
                                "timelineItems": {
                                    "nodes": [
                                        {
                                            "createdAt": ev.created_at,
                                            "reason": ev.reason,
                                        }
                                    ]
                                },
                            }
                            for ev in events
                        ]
                    }
                }
            }
        }
    )


def _cancelled_graphql(items: Sequence[_CancelledCheckSpec]) -> str:
    return json.dumps(
        {
            "data": {
                "repository": {
                    "pullRequests": {
                        "nodes": [
                            {
                                "number": item.pr_num,
                                "title": item.pr_title,
                                "commits": {
                                    "nodes": [
                                        {
                                            "commit": {
                                                "statusCheckRollup": {
                                                    "contexts": {
                                                        "nodes": [
                                                            {
                                                                "name": item.check_name,
                                                                "conclusion": item.conclusion,
                                                                "databaseId": item.check_id,
                                                                "detailsUrl": item.url,
                                                            }
                                                        ]
                                                    }
                                                }
                                            }
                                        }
                                    ]
                                },
                            }
                            for item in items
                        ]
                    }
                }
            }
        }
    )


def _green_routes() -> list[_Route]:
    return [
        _Route(
            "ci.yml/runs?branch=main",
            ph.CommandOutput(
                0,
                _runs_json(
                    [
                        _RunSpec(
                            1001,
                            "completed",
                            "success",
                            "CI",
                            "https://github.com/forge-ci/soldr/actions/runs/1001",
                        )
                    ]
                ),
                "",
            ),
        ),
        _Route(
            "ci.yml/runs?event=merge_group",
            ph.CommandOutput(
                0,
                _runs_json(
                    [
                        _RunSpec(
                            1002,
                            "completed",
                            "success",
                            "MQ",
                            "https://github.com/forge-ci/soldr/actions/runs/1002",
                        )
                    ]
                ),
                "",
            ),
        ),
        _Route(
            "auto-release.yml/runs",
            ph.CommandOutput(
                0,
                _runs_json(
                    [
                        _RunSpec(
                            1003,
                            "completed",
                            "failure",
                            "Release dry run abcdef",
                            "https://github.com/forge-ci/soldr/actions/runs/1003",
                        ),
                        _RunSpec(
                            1004,
                            "completed",
                            "success",
                            "Release abcdef",
                            "https://github.com/forge-ci/soldr/actions/runs/1004",
                        ),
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
                            "title": "release attempt v0.9.70 @ abcdef123456",
                            "html_url": "https://github.com/forge-ci/soldr/issues/5400",
                        }
                    ]
                ),
                "",
            ),
        ),
        _Route(
            "REMOVED_FROM_MERGE_QUEUE_EVENT",
            ph.CommandOutput(
                0,
                # An ejection older than 24h must be ignored.
                _mq_graphql(
                    [_MqEventSpec(5100, "2026-12-24T12:00:00Z", "MERGE_CONFLICT")]
                ),
                "",
            ),
        ),
        _Route(
            "statusCheckRollup",
            ph.CommandOutput(0, _cancelled_graphql([]), ""),
        ),
    ]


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


def test_fast_probe_fails_open_on_timeout() -> None:
    def _timeout(_args: Sequence[str], _timeout_s: float) -> ph.CommandOutput:
        return ph.CommandOutput(124, "", "command timed out after 5.0s")

    report = ph.probe_stop_the_line_fast(runner=_timeout, timeout=5.0)
    assert report.verdict is ph.PipelineVerdict.DEGRADED
    assert report.main_evidence is not None
    assert report.main_evidence.state is ph.WorkflowProbeState.UNAVAILABLE
    assert report.auto_release_evidence is not None
    assert report.auto_release_evidence.state is ph.WorkflowProbeState.UNAVAILABLE
    assert report.probe_error is not None
    assert "timed out" in report.probe_error
    assert "passing" not in report.summary
    assert report.next_action is ph.NextAction.VERIFY_UNAVAILABLE_EVIDENCE
    assert "ci/pipeline_health.py" in report.remediation


def test_fast_probe_red_main_plus_release_timeout_preserves_failure() -> None:
    routes = [
        _Route(
            "ci.yml/runs?branch=main",
            ph.CommandOutput(
                0,
                _runs_json(
                    [
                        _RunSpec(
                            8101,
                            "completed",
                            "failure",
                            "CI",
                            "https://github.com/forge-ci/soldr/actions/runs/8101",
                        )
                    ]
                ),
                "",
            ),
        ),
        _Route(
            "auto-release.yml/runs",
            ph.CommandOutput(124, "", "command timed out after 5.0s"),
        ),
    ]
    report = ph.probe_stop_the_line_fast(runner=_make_runner(routes), timeout=5.0)
    assert report.verdict is ph.PipelineVerdict.RED_STOP_THE_LINE
    assert report.main_evidence is not None
    assert report.main_evidence.state is ph.WorkflowProbeState.FAILED
    assert report.auto_release_evidence is not None
    assert report.auto_release_evidence.state is ph.WorkflowProbeState.UNAVAILABLE
    assert report.failing_urls == (
        "https://github.com/forge-ci/soldr/actions/runs/8101",
    )
    assert report.probe_error is not None
    assert "timed out" in report.probe_error
    assert "main CI run #8101 is red" in report.summary
    assert "Auto Release" in report.summary
    assert report.next_action is ph.NextAction.TRIAGE_RED_PIPELINE
    assert "https://github.com/forge-ci/soldr/actions/runs/8101" in report.remediation
    assert "ci/pipeline_health.py" in report.remediation


def test_fast_probe_red_release_plus_main_timeout_preserves_failure() -> None:
    routes = [
        _Route(
            "ci.yml/runs?branch=main",
            ph.CommandOutput(124, "", "command timed out after 5.0s"),
        ),
        _Route(
            "auto-release.yml/runs",
            ph.CommandOutput(
                0,
                _runs_json(
                    [
                        _RunSpec(
                            8202,
                            "completed",
                            "failure",
                            "Release deadbeef",
                            "https://github.com/forge-ci/soldr/actions/runs/8202",
                        )
                    ]
                ),
                "",
            ),
        ),
    ]
    report = ph.probe_stop_the_line_fast(runner=_make_runner(routes), timeout=5.0)
    assert report.verdict is ph.PipelineVerdict.RED_STOP_THE_LINE
    assert report.main_evidence is not None
    assert report.main_evidence.state is ph.WorkflowProbeState.UNAVAILABLE
    assert report.auto_release_evidence is not None
    assert report.auto_release_evidence.state is ph.WorkflowProbeState.FAILED
    assert report.failing_urls == (
        "https://github.com/forge-ci/soldr/actions/runs/8202",
    )
    assert report.probe_error is not None
    assert report.next_action is ph.NextAction.TRIAGE_RED_PIPELINE
    assert "https://github.com/forge-ci/soldr/actions/runs/8202" in report.remediation


@pytest.mark.parametrize(
    "bad_payload",
    [
        "{not valid json",
        "",
        '{"message": "API rate limit exceeded"}',
        '{"workflow_runs": "not-a-list"}',
        '{"workflow_runs": ["not-an-object"]}',
        '{"workflow_runs": [{"id": 0, "status": "completed"}]}',
    ],
)
def test_fast_probe_malformed_json_is_degraded_unavailable_never_green(
    bad_payload: str,
) -> None:
    routes = [
        _Route(
            "ci.yml/runs?branch=main",
            ph.CommandOutput(0, bad_payload, ""),
        ),
        _Route(
            "auto-release.yml/runs",
            ph.CommandOutput(
                0,
                _runs_json(
                    [
                        _RunSpec(
                            8302,
                            "completed",
                            "success",
                            "Release abcdef",
                            "https://github.com/forge-ci/soldr/actions/runs/8302",
                        )
                    ]
                ),
                "",
            ),
        ),
    ]
    report = ph.probe_stop_the_line_fast(runner=_make_runner(routes), timeout=5.0)
    assert report.verdict is ph.PipelineVerdict.DEGRADED
    assert report.main_evidence is not None
    assert report.main_evidence.state is ph.WorkflowProbeState.UNAVAILABLE
    assert report.auto_release_evidence is not None
    assert report.auto_release_evidence.state is ph.WorkflowProbeState.PASSED
    assert report.probe_error is not None
    assert "main CI: passing" not in report.summary
    assert "unavailable" in report.summary
    assert report.next_action is ph.NextAction.VERIFY_UNAVAILABLE_EVIDENCE
    assert "ci/pipeline_health.py" in report.remediation


def test_fast_probe_only_active_main_runs_is_degraded_pending() -> None:
    routes = [
        _Route(
            "ci.yml/runs?branch=main",
            ph.CommandOutput(
                0,
                _runs_json(
                    [
                        _RunSpec(
                            8401,
                            "in_progress",
                            "",
                            "CI",
                            "https://github.com/forge-ci/soldr/actions/runs/8401",
                        )
                    ]
                ),
                "",
            ),
        ),
        _Route(
            "auto-release.yml/runs",
            ph.CommandOutput(
                0,
                _runs_json(
                    [
                        _RunSpec(
                            8402,
                            "completed",
                            "success",
                            "Release abcdef",
                            "https://github.com/forge-ci/soldr/actions/runs/8402",
                        )
                    ]
                ),
                "",
            ),
        ),
    ]
    report = ph.probe_stop_the_line_fast(runner=_make_runner(routes), timeout=5.0)
    assert report.verdict is ph.PipelineVerdict.DEGRADED
    assert report.probe_error is None
    assert report.main_ci is None
    assert report.main_evidence is not None
    assert report.main_evidence.state is ph.WorkflowProbeState.PENDING
    assert report.main_evidence.run is not None
    assert report.main_evidence.run.run_id == 8401
    assert report.auto_release_evidence is not None
    assert report.auto_release_evidence.state is ph.WorkflowProbeState.PASSED
    assert "main CI: passing" not in report.summary
    assert "pending" in report.summary
    assert "in_progress" in report.summary
    assert report.next_action is ph.NextAction.WAIT_OR_VERIFY_PENDING
    assert "ci/pipeline_health.py" in report.remediation


def test_fast_probe_only_dry_run_releases_is_degraded_no_applicable_run() -> None:
    routes = [
        _Route(
            "ci.yml/runs?branch=main",
            ph.CommandOutput(
                0,
                _runs_json(
                    [
                        _RunSpec(
                            8501,
                            "completed",
                            "success",
                            "CI",
                            "https://github.com/forge-ci/soldr/actions/runs/8501",
                        )
                    ]
                ),
                "",
            ),
        ),
        _Route(
            "auto-release.yml/runs",
            ph.CommandOutput(
                0,
                _runs_json(
                    [
                        _RunSpec(
                            8502,
                            "completed",
                            "success",
                            "Release dry run abcdef",
                            "https://github.com/forge-ci/soldr/actions/runs/8502",
                        )
                    ]
                ),
                "",
            ),
        ),
    ]
    report = ph.probe_stop_the_line_fast(runner=_make_runner(routes), timeout=5.0)
    assert report.verdict is ph.PipelineVerdict.DEGRADED
    assert report.probe_error is None
    assert report.main_evidence is not None
    assert report.main_evidence.state is ph.WorkflowProbeState.PASSED
    assert report.auto_release is None
    assert report.auto_release_evidence is not None
    assert report.auto_release_evidence.state is ph.WorkflowProbeState.NO_APPLICABLE_RUN
    assert "Auto Release: passing" not in report.summary
    assert "dry-run" in report.summary
    assert report.next_action is ph.NextAction.VERIFY_MISSING_APPLICABLE_RUN
    assert "ci/pipeline_health.py" in report.remediation


def test_fast_probe_actually_green_pair_is_green() -> None:
    routes = [
        _Route(
            "ci.yml/runs?branch=main",
            ph.CommandOutput(
                0,
                _runs_json(
                    [
                        _RunSpec(
                            8601,
                            "completed",
                            "success",
                            "CI",
                            "https://github.com/forge-ci/soldr/actions/runs/8601",
                        )
                    ]
                ),
                "",
            ),
        ),
        _Route(
            "auto-release.yml/runs",
            ph.CommandOutput(
                0,
                _runs_json(
                    [
                        _RunSpec(
                            8602,
                            "completed",
                            "success",
                            "Release abcdef",
                            "https://github.com/forge-ci/soldr/actions/runs/8602",
                        )
                    ]
                ),
                "",
            ),
        ),
    ]
    report = ph.probe_stop_the_line_fast(runner=_make_runner(routes), timeout=5.0)
    assert report.verdict is ph.PipelineVerdict.GREEN
    assert report.probe_error is None
    assert report.failing_urls == ()
    assert report.main_evidence is not None
    assert report.main_evidence.state is ph.WorkflowProbeState.PASSED
    assert report.auto_release_evidence is not None
    assert report.auto_release_evidence.state is ph.WorkflowProbeState.PASSED
    assert report.summary == "main CI: passing | Auto Release: passing"
    assert report.next_action is ph.NextAction.NONE
    assert report.remediation == ""


def test_full_probe_preserves_red_main_when_release_times_out(
    capsys: pytest.CaptureFixture[str],
) -> None:
    routes = [
        _Route(
            "ci.yml/runs?branch=main",
            ph.CommandOutput(
                0,
                _runs_json(
                    [
                        _RunSpec(
                            8701,
                            "completed",
                            "failure",
                            "CI",
                            "https://github.com/forge-ci/soldr/actions/runs/8701",
                        )
                    ]
                ),
                "",
            ),
        ),
        _Route(
            "auto-release.yml/runs",
            ph.CommandOutput(124, "", "command timed out after 15.0s"),
        ),
        *_green_routes(),
    ]
    code = ph.main([], runner=_make_runner(routes), clock=_fixed_clock)
    assert code == 2
    out = capsys.readouterr().out
    assert "VERDICT: RED_STOP_THE_LINE" in out
    assert "https://github.com/forge-ci/soldr/actions/runs/8701" in out
    assert "Probe warnings:" in out
    assert "Next action:" in out


def test_full_probe_malformed_or_incomplete_sources_are_degraded_never_green(
    capsys: pytest.CaptureFixture[str],
) -> None:
    # 1. Malformed JSON on main CI -> DEGRADED (exit 1), CB-1 UNAVAILABLE.
    bad_json_routes = [
        _Route("ci.yml/runs?branch=main", ph.CommandOutput(0, "{broken", "")),
        *_green_routes(),
    ]
    code = ph.main(["--json"], runner=_make_runner(bad_json_routes), clock=_fixed_clock)
    assert code == 1
    payload = json.loads(capsys.readouterr().out)
    assert payload["verdict"] == "DEGRADED"
    cb1 = next(sig for sig in payload["signals"] if sig["code"] == "CB-1")
    assert cb1["level"] == "DEGRADED"
    assert cb1["evidence_state"] == "unavailable"
    assert payload["probe_errors"]
    assert payload["next_action"] == "verify_unavailable_evidence"
    assert "ci/pipeline_health.py" in payload["remediation"]

    # 2. Only active main runs -> DEGRADED (exit 1), CB-1 PENDING.
    active_routes = [
        _Route(
            "ci.yml/runs?branch=main",
            ph.CommandOutput(
                0,
                _runs_json(
                    [
                        _RunSpec(
                            8801,
                            "queued",
                            "",
                            "CI",
                            "https://github.com/forge-ci/soldr/actions/runs/8801",
                        )
                    ]
                ),
                "",
            ),
        ),
        *_green_routes(),
    ]
    active_report = ph.probe_pipeline_health(
        runner=_make_runner(active_routes), clock=_fixed_clock
    )
    assert active_report.verdict is ph.PipelineVerdict.DEGRADED
    cb1_sig = next(
        s for s in active_report.signals if s.code is ph.SignalCode.CB1_MAIN_CI
    )
    assert cb1_sig.level is ph.SignalLevel.DEGRADED
    assert cb1_sig.evidence_state is ph.WorkflowProbeState.PENDING

    # 3. Only dry-run Auto Release runs -> DEGRADED (exit 1), CB-3 NO_APPLICABLE_RUN.
    dry_run_routes = [
        _Route(
            "auto-release.yml/runs",
            ph.CommandOutput(
                0,
                _runs_json(
                    [
                        _RunSpec(
                            8901,
                            "completed",
                            "success",
                            "Release dry run abcdef",
                            "https://github.com/forge-ci/soldr/actions/runs/8901",
                        )
                    ]
                ),
                "",
            ),
        ),
        *_green_routes(),
    ]
    dry_report = ph.probe_pipeline_health(
        runner=_make_runner(dry_run_routes), clock=_fixed_clock
    )
    assert dry_report.verdict is ph.PipelineVerdict.DEGRADED
    cb3_sig = next(
        s for s in dry_report.signals if s.code is ph.SignalCode.CB3_AUTO_RELEASE
    )
    assert cb3_sig.level is ph.SignalLevel.DEGRADED
    assert cb3_sig.evidence_state is ph.WorkflowProbeState.NO_APPLICABLE_RUN
    assert "dry-run" in cb3_sig.summary


def test_parse_run_jobs_strict_preserves_runner_and_steps_with_backwards_compat() -> (
    None
):
    payload = json.dumps(
        {
            "jobs": [
                {
                    "id": 101,
                    "name": "macOS ARM64 smoke",
                    "status": "completed",
                    "conclusion": "cancelled",
                    "html_url": "https://example.invalid/101",
                    "runner_id": None,
                    "runner_name": None,
                    "steps": [],
                },
                {
                    "id": 102,
                    "name": "Build Linux x64",
                    "status": "completed",
                    "conclusion": "cancelled",
                    "html_url": "https://example.invalid/102",
                    "runner_id": 42,
                    "runner_name": "GitHub Actions 4",
                    "steps": [{"name": "checkout"}, {"name": "build"}],
                },
                {
                    "id": 103,
                    "name": "Legacy Fixture Job",
                    "status": "completed",
                    "conclusion": "success",
                    "html_url": "https://example.invalid/103",
                },
            ]
        }
    )
    parsed = ph.parse_run_jobs_strict(payload)
    assert parsed.status is ph.PayloadParseStatus.OK
    assert len(parsed.jobs) == 3

    starved, assigned, legacy = parsed.jobs
    assert starved.runner_id is None
    assert starved.runner_name is None
    assert starved.steps_count == 0

    assert assigned.runner_id == 42
    assert assigned.runner_name == "GitHub Actions 4"
    assert assigned.steps_count == 2

    assert legacy.runner_id is None
    assert legacy.runner_name is None
    assert legacy.steps_count == 0


def test_classify_job_cancellation_variants() -> None:
    starved_none = ph.RunJob(
        job_id=1,
        name="macOS ARM64 smoke",
        status=ph.RunStatus.COMPLETED,
        conclusion=ph.RunConclusion.CANCELLED,
        html_url="https://example.invalid/1",
        runner_id=None,
        runner_name=None,
        steps_count=0,
    )
    assert (
        ph.classify_job_cancellation(starved_none)
        is ph.CancellationKind.RUNNER_CAPACITY_STARVED
    )

    starved_zero = ph.RunJob(
        job_id=2,
        name="win-gnu link smoke",
        status=ph.RunStatus.COMPLETED,
        conclusion=ph.RunConclusion.CANCELLED,
        html_url="https://example.invalid/2",
        runner_id=0,
        runner_name="",
        steps_count=0,
    )
    assert (
        ph.classify_job_cancellation(starved_zero)
        is ph.CancellationKind.RUNNER_CAPACITY_STARVED
    )

    for sentinel_name in (
        "CI Pre / Cache janitor",
        "Cancel run (bootstrap failure)",
        "cancel-superseded",
    ):
        sentinel_job = ph.RunJob(
            job_id=3,
            name=sentinel_name,
            status=ph.RunStatus.COMPLETED,
            conclusion=ph.RunConclusion.CANCELLED,
            html_url="https://example.invalid/3",
            runner_id=None,
            runner_name=None,
            steps_count=0,
        )
        assert (
            ph.classify_job_cancellation(sentinel_job)
            is ph.CancellationKind.SUPERSEDED_OR_SENTINEL
        )

    assigned_midflight = ph.RunJob(
        job_id=4,
        name="Build Linux x64",
        status=ph.RunStatus.COMPLETED,
        conclusion=ph.RunConclusion.CANCELLED,
        html_url="https://example.invalid/4",
        runner_id=19,
        runner_name="GitHub Actions 19",
        steps_count=3,
    )
    assert (
        ph.classify_job_cancellation(assigned_midflight) is ph.CancellationKind.UNKNOWN
    )

    ran_steps_no_runner = ph.RunJob(
        job_id=5,
        name="Build Linux x64",
        status=ph.RunStatus.COMPLETED,
        conclusion=ph.RunConclusion.CANCELLED,
        html_url="https://example.invalid/5",
        runner_id=None,
        runner_name=None,
        steps_count=1,
    )
    assert (
        ph.classify_job_cancellation(ran_steps_no_runner) is ph.CancellationKind.UNKNOWN
    )

    not_cancelled = ph.RunJob(
        job_id=6,
        name="macOS ARM64 smoke",
        status=ph.RunStatus.COMPLETED,
        conclusion=ph.RunConclusion.FAILURE,
        html_url="https://example.invalid/6",
        runner_id=None,
        runner_name=None,
        steps_count=0,
    )
    assert ph.classify_job_cancellation(not_cancelled) is ph.CancellationKind.UNKNOWN


def test_cb4_surfaces_runner_capacity_starvation_and_stays_degraded(
    capsys: pytest.CaptureFixture[str],
) -> None:
    pure_signal = ph.evaluate_cb4_cancelled_checks(
        [
            ph.CancelledPrCheck(
                pr_number=5824,
                pr_title="feat: classify starvation",
                check_name="E2E macOS ARM64",
                check_run_id=77002,
                html_url="https://github.com/forge-ci/soldr/actions/runs/77001/job/77002",
                cancellation_kind=ph.CancellationKind.RUNNER_CAPACITY_STARVED,
            )
        ]
    )
    assert pure_signal.level is ph.SignalLevel.DEGRADED
    assert pure_signal.cancellation_kind is ph.CancellationKind.RUNNER_CAPACITY_STARVED
    assert "runner_capacity_starved" in pure_signal.summary
    assert "runner capacity starvation" in pure_signal.summary.lower()
    assert "not a main code regression" in pure_signal.summary.lower()

    routes = [
        _Route(
            "statusCheckRollup",
            ph.CommandOutput(
                0,
                _cancelled_graphql(
                    [
                        _CancelledCheckSpec(
                            5824,
                            "feat: classify starvation",
                            "E2E macOS ARM64",
                            "CANCELLED",
                            77002,
                            "https://github.com/forge-ci/soldr/actions/runs/77001/job/77002",
                        )
                    ]
                ),
                "",
            ),
        ),
        _Route(
            "actions/runs/77001/jobs",
            ph.CommandOutput(
                0,
                json.dumps(
                    {
                        "jobs": [
                            {
                                "id": 77002,
                                "name": "E2E macOS ARM64",
                                "status": "completed",
                                "conclusion": "cancelled",
                                "html_url": "https://github.com/forge-ci/soldr/actions/runs/77001/job/77002",
                                "runner_id": None,
                                "runner_name": None,
                                "steps": [],
                            }
                        ]
                    }
                ),
                "",
            ),
        ),
        *_green_routes(),
    ]
    code = ph.main(["--json"], runner=_make_runner(routes), clock=_fixed_clock)
    assert code == 1
    payload = json.loads(capsys.readouterr().out)
    assert payload["verdict"] == "DEGRADED"
    cb4 = next(sig for sig in payload["signals"] if sig["code"] == "CB-4")
    assert cb4["level"] == "DEGRADED"
    assert cb4["cancellation_kind"] == "runner_capacity_starved"
    assert "runner_capacity_starved" in cb4["summary"]
    assert "not a main code regression" in cb4["summary"].lower()


def test_cb5_surfaces_runner_capacity_starvation_and_stays_degraded(
    capsys: pytest.CaptureFixture[str],
) -> None:
    routes = [
        _Route(
            "macos-recovery-replay.yml/runs?event=schedule",
            ph.CommandOutput(
                0,
                _runs_json(
                    [
                        _RunSpec(
                            6003,
                            "completed",
                            "cancelled",
                            "macOS Recovery",
                            "https://github.com/forge-ci/soldr/actions/runs/6003",
                        ),
                        _RunSpec(
                            6002,
                            "completed",
                            "cancelled",
                            "macOS Recovery",
                            "https://github.com/forge-ci/soldr/actions/runs/6002",
                        ),
                        _RunSpec(
                            6001,
                            "completed",
                            "cancelled",
                            "macOS Recovery",
                            "https://github.com/forge-ci/soldr/actions/runs/6001",
                        ),
                    ]
                ),
                "",
            ),
        ),
        _Route(
            "actions/runs/6003/jobs",
            ph.CommandOutput(
                0,
                json.dumps(
                    {
                        "jobs": [
                            {
                                "id": 60031,
                                "name": "macOS Recovery",
                                "status": "completed",
                                "conclusion": "cancelled",
                                "html_url": "https://github.com/forge-ci/soldr/actions/runs/6003/job/60031",
                                "runner_id": 0,
                                "runner_name": None,
                                "steps": [],
                            }
                        ]
                    }
                ),
                "",
            ),
        ),
        *_green_routes(),
    ]
    code = ph.main(["--json"], runner=_make_runner(routes), clock=_fixed_clock)
    assert code == 1
    payload = json.loads(capsys.readouterr().out)
    assert payload["verdict"] == "DEGRADED"
    cb5 = next(sig for sig in payload["signals"] if sig["code"] == "CB-5")
    assert cb5["level"] == "DEGRADED"
    assert cb5["cancellation_kind"] == "runner_capacity_starved"
    assert "runner_capacity_starved" in cb5["summary"]
    assert "not a main code regression" in cb5["summary"].lower()

    suite = next(
        s
        for s in payload["scheduled"]
        if s["workflow_file"] == "macos-recovery-replay.yml"
    )
    assert suite["degraded"] is True
    assert suite["cancellation_kind"] == "runner_capacity_starved"

    report = ph.probe_pipeline_health(runner=_make_runner(routes), clock=_fixed_clock)
    table = ph.format_health_table(report)
    assert "runner_capacity_starved" in table


def test_annotations_surfaces_runner_capacity_starved_cancellation_kind(
    capsys: pytest.CaptureFixture[str],
) -> None:
    routes = [
        _Route(
            "actions/runs/98766/jobs",
            ph.CommandOutput(
                0,
                json.dumps(
                    {
                        "jobs": [
                            {
                                "id": 444,
                                "name": "E2E Windows ARM64",
                                "status": "completed",
                                "conclusion": "cancelled",
                                "html_url": "https://example.invalid/444",
                                "runner_id": None,
                                "runner_name": None,
                                "steps": [],
                            }
                        ]
                    }
                ),
                "",
            ),
        ),
        _Route(
            "check-runs/444/annotations",
            ph.CommandOutput(0, json.dumps([]), ""),
        ),
    ]
    code = ph.main(["--annotations", "98766", "--json"], runner=_make_runner(routes))
    assert code == 0
    payload = json.loads(capsys.readouterr().out)
    (ann,) = payload["annotations"]
    assert ann["job_id"] == 444
    assert ann["cancellation_kind"] == "runner_capacity_starved"
    assert "runner_capacity_starved" in ann["message"]
