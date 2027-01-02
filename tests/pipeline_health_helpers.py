"""Shared fake command runner and payload builders for the `pipeline_health.py` tests."""

from __future__ import annotations

import json
import sys
from collections.abc import Sequence
from dataclasses import dataclass
from datetime import datetime, timezone
from pathlib import Path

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
