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
                    "created_at": "2026-12-26T18:00:00Z",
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
    cb2 = next(s for s in report.signals if s.code is ph.SignalCode.CB2_MERGE_QUEUE)
    assert cb2.level is ph.SignalLevel.RED
    assert "2 merge-queue ejections in 24h" in cb2.summary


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
    assert report.verdict is ph.PipelineVerdict.GREEN
    assert report.probe_error is not None
    assert "timed out" in report.probe_error
