"""`ci/pipeline_health.py` fast/full probe, job parsing and capacity tests (soldr#5413)."""

from __future__ import annotations

import json
from collections.abc import Sequence

import pytest
from pipeline_health_helpers import (
    _cancelled_graphql,
    _CancelledCheckSpec,
    _fixed_clock,
    _green_routes,
    _make_runner,
    _Route,
    _runs_json,
    _RunSpec,
    ph,
)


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
