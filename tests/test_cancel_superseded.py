"""Tests for `.github/scripts/cancel_superseded.py` (soldr#5454)."""

from __future__ import annotations

import email.message
import importlib.util
import sys
import urllib.error
from pathlib import Path
from typing import NoReturn

import pytest
import yaml
from network_faults import NetworkFailure, canned_failure

REPO_ROOT = Path(__file__).resolve().parents[1]
SCRIPT = REPO_ROOT / ".github" / "scripts" / "cancel_superseded.py"
CI_WORKFLOW = REPO_ROOT / ".github" / "workflows" / "ci.yml"

spec = importlib.util.spec_from_file_location("cancel_superseded", SCRIPT)
assert spec is not None and spec.loader is not None
cs = importlib.util.module_from_spec(spec)
sys.modules["cancel_superseded"] = cs
spec.loader.exec_module(cs)

REPO = "forge-ci/soldr"


def _http_error(code: int, run_id: int, *, secret: str = "") -> NetworkFailure:
    headers = email.message.Message()
    if secret:
        headers["Authorization"] = f"Bearer {secret}"
    return canned_failure(
        urllib.error.HTTPError(
            f"https://api.github.com/repos/{REPO}/actions/runs/{run_id}/cancel",
            code,
            f"HTTP {code} error {secret}".strip(),
            headers,
            None,
        )
    )


def test_superseded_selects_only_older_in_flight_runs_for_same_pr() -> None:
    current = {
        "id": 500,
        "head_branch": "gh-readonly-queue/main/pr-42-aaaa1111",
        "created_at": "2026-12-26T12:00:00Z",
        "status": "in_progress",
    }
    runs = [
        current,
        {
            "id": 490,
            "head_branch": "gh-readonly-queue/main/pr-42-bbbb2222",
            "created_at": "2026-12-26T11:00:00Z",
            "status": "in_progress",
        },
        {
            "id": 491,
            "head_branch": "gh-readonly-queue/main/pr-42-cccc3333",
            "created_at": "2026-12-26T11:30:00Z",
            "status": "queued",
        },
        {
            "id": 492,
            "head_branch": "gh-readonly-queue/main/pr-42-dddd4444",
            "created_at": "2026-12-26T11:40:00Z",
            "status": "completed",
        },
        {
            "id": 493,
            "head_branch": "gh-readonly-queue/main/pr-99-eeee5555",
            "created_at": "2026-12-26T11:00:00Z",
            "status": "in_progress",
        },
        {
            "id": 510,
            "head_branch": "gh-readonly-queue/main/pr-42-ffff6666",
            "created_at": "2026-12-26T12:05:00Z",
            "status": "queued",
        },
    ]
    assert cs.superseded(runs, current) == [490, 491]


@pytest.mark.parametrize(
    "policy", [cs.CancelPolicy.STRICT, cs.CancelPolicy.BEST_EFFORT]
)
def test_409_alone_is_benign_already_finished_without_warning(
    policy: object,
    tmp_path: Path,
    capsys: pytest.CaptureFixture[str],
) -> None:
    """soldr#5454: 409 alone is a benign race, never a failure."""
    summary_file = tmp_path / "summary.md"

    def fake_api(path: str, method: str = "GET") -> NoReturn:
        assert method == "POST"
        assert path.endswith("/101/cancel")
        raise _http_error(409, 101)

    summary = cs.cancel_runs(
        repo=REPO,
        pr_number=42,
        current_run_id=500,
        stale_run_ids=[101],
        policy=policy,
        api_call=fake_api,
    )
    cs.emit_diagnostics(summary, {"GITHUB_STEP_SUMMARY": str(summary_file)})
    out = capsys.readouterr().out

    assert summary.status is cs.CancelSummaryStatus.ALREADY_FINISHED
    assert summary.has_failures is False
    assert summary.exit_code == 0
    assert len(summary.already_finished_attempts) == 1
    assert summary.already_finished_attempts[0].outcome is (
        cs.CancelOutcomeKind.ALREADY_FINISHED
    )
    assert summary.already_finished_attempts[0].http_status == 409
    assert "::warning" not in out
    assert not summary_file.exists()


@pytest.mark.parametrize(
    ("policy", "expected_exit"),
    [
        (cs.CancelPolicy.STRICT, 1),
        (cs.CancelPolicy.BEST_EFFORT, 0),
    ],
)
def test_mixed_409_403_429_5xx_distinguishes_every_outcome_and_reports_links(
    policy: object,
    expected_exit: int,
    tmp_path: Path,
    capsys: pytest.CaptureFixture[str],
) -> None:
    """soldr#5454: mixed 409/403/429/5xx reports run ID/link, status and remediation."""
    secret = "ghs_secretTokenDoNotLeak123"
    summary_file = tmp_path / "summary.md"
    outcomes_by_id: dict[int, BaseException | None] = {
        100: None,
        101: _http_error(409, 101),
        102: _http_error(403, 102, secret=secret),
        103: _http_error(429, 103),
        104: _http_error(503, 104),
        105: TimeoutError("timed out"),
    }

    def fake_api(path: str, method: str = "GET") -> None:
        assert method == "POST"
        run_id = int(path.split("/actions/runs/")[1].split("/")[0])
        err = outcomes_by_id[run_id]
        if err is not None:
            raise err

    summary = cs.cancel_runs(
        repo=REPO,
        pr_number=77,
        current_run_id=999,
        stale_run_ids=[100, 101, 102, 103, 104, 105],
        policy=policy,
        api_call=fake_api,
    )
    cs.emit_diagnostics(summary, {"GITHUB_STEP_SUMMARY": str(summary_file)})
    out = capsys.readouterr().out
    md = summary_file.read_text(encoding="utf-8")

    assert summary.status is cs.CancelSummaryStatus.PARTIAL_FAILURE
    assert summary.has_failures is True
    assert summary.exit_code == expected_exit
    assert [a.run_id for a in summary.cancelled_attempts] == [100]
    assert [a.run_id for a in summary.already_finished_attempts] == [101]
    assert [a.run_id for a in summary.failed_attempts] == [102, 103, 104, 105]

    by_id = {attempt.run_id: attempt for attempt in summary.attempts}
    assert by_id[100].outcome is cs.CancelOutcomeKind.CANCELLED
    assert by_id[101].outcome is cs.CancelOutcomeKind.ALREADY_FINISHED
    assert by_id[102].outcome is cs.CancelOutcomeKind.PERMISSION_DENIED
    assert by_id[102].http_status == 403
    assert by_id[103].outcome is cs.CancelOutcomeKind.RATE_LIMITED
    assert by_id[103].http_status == 429
    assert by_id[104].outcome is cs.CancelOutcomeKind.SERVER_ERROR
    assert by_id[104].http_status == 503
    assert by_id[105].outcome is cs.CancelOutcomeKind.TRANSPORT_ERROR
    assert by_id[105].http_status is None

    # Every genuine failure must surface its run ID, link, status, and remediation.
    for failed_id in (102, 103, 104, 105):
        url = f"https://github.com/{REPO}/actions/runs/{failed_id}"
        assert url in out
        assert url in md
        assert f"gh run cancel {failed_id} --repo {REPO}" in out
        assert f"gh run cancel {failed_id} --repo {REPO}" in md

    assert "permissions: actions: write" in out
    assert "category=permission-denied, status=HTTP 403" in out
    assert "category=rate-limited, status=HTTP 429" in out
    assert "category=server-error, status=HTTP 503" in out
    assert "category=transport-error, status=n/a" in out
    assert "cancellation incomplete (partial-failure" in out
    assert secret not in out
    assert secret not in md


def test_main_strict_vs_best_effort_end_to_end(
    tmp_path: Path,
    monkeypatch: pytest.MonkeyPatch,
    capsys: pytest.CaptureFixture[str],
) -> None:
    """soldr#5454: main() enforces strict by default and warns without blocking on best-effort."""
    summary_file = tmp_path / "summary.md"

    def fake_api(path: str, method: str = "GET") -> object:
        if method == "GET" and path == f"repos/{REPO}/actions/runs/500":
            return {
                "id": 500,
                "workflow_id": 1234,
                "head_branch": "gh-readonly-queue/main/pr-88-aaaa1111",
                "created_at": "2026-12-26T12:00:00Z",
                "status": "in_progress",
            }
        if method == "GET" and "status=in_progress" in path:
            return {
                "workflow_runs": [
                    {
                        "id": 480,
                        "head_branch": "gh-readonly-queue/main/pr-88-bbbb2222",
                        "created_at": "2026-12-26T11:00:00Z",
                        "status": "in_progress",
                    }
                ]
            }
        if method == "GET":
            return {"workflow_runs": []}
        if method == "POST" and path.endswith("/480/cancel"):
            raise _http_error(403, 480)
        raise AssertionError(f"unexpected call: {method} {path}")

    monkeypatch.setattr(cs, "api", fake_api)
    monkeypatch.setenv("GITHUB_REPOSITORY", REPO)
    monkeypatch.setenv("GITHUB_RUN_ID", "500")
    monkeypatch.setenv("GITHUB_STEP_SUMMARY", str(summary_file))

    assert cs.main([]) == 1
    out_strict = capsys.readouterr().out
    assert "cancellation incomplete (failed, policy=strict)" in out_strict
    assert f"https://github.com/{REPO}/actions/runs/480" in out_strict

    summary_file.write_text("", encoding="utf-8")
    assert cs.main(["--policy", "best-effort"]) == 0
    out_best = capsys.readouterr().out
    assert "cancellation incomplete (failed, policy=best-effort)" in out_best
    assert f"https://github.com/{REPO}/actions/runs/480" in out_best
    assert "480" in summary_file.read_text(encoding="utf-8")


def test_listing_failure_is_typed_and_respects_policy(
    tmp_path: Path,
    capsys: pytest.CaptureFixture[str],
) -> None:
    summary_file = tmp_path / "summary.md"

    def fail_get(path: str, method: str = "GET") -> NoReturn:
        assert method == "GET"
        raise _http_error(502, 500)

    env = {
        "GITHUB_REPOSITORY": REPO,
        "GITHUB_RUN_ID": "500",
        "GITHUB_STEP_SUMMARY": str(summary_file),
    }
    strict = cs.run_cancellation(env, policy=cs.CancelPolicy.STRICT, api_call=fail_get)
    assert strict.status is cs.CancelSummaryStatus.LISTING_FAILED
    assert strict.has_failures is True
    assert strict.exit_code == 1
    assert strict.listing_error is not None
    assert strict.listing_error.outcome is cs.CancelOutcomeKind.SERVER_ERROR
    assert strict.listing_error.http_status == 502

    best = cs.run_cancellation(
        env, policy=cs.CancelPolicy.BEST_EFFORT, api_call=fail_get
    )
    assert best.status is cs.CancelSummaryStatus.LISTING_FAILED
    assert best.exit_code == 0
    cs.emit_diagnostics(best, env)
    out = capsys.readouterr().out
    assert "::warning title=cancel-superseded::could not list superseded runs" in out
    assert "HTTP 502" in out
    assert "listing-failed" in summary_file.read_text(encoding="utf-8")


def test_ci_yml_cancel_superseded_uses_explicit_best_effort_policy() -> None:
    """soldr#5454: ci.yml explicitly opts into best-effort without WF-003 continue-on-error."""
    doc = yaml.safe_load(CI_WORKFLOW.read_text(encoding="utf-8"))
    job = doc["jobs"]["cancel-superseded"]
    assert "continue-on-error" not in job
    assert job["permissions"]["actions"] == "write"
    cancel_step = next(step for step in job["steps"] if step.get("name") == "Cancel")
    assert "continue-on-error" not in cancel_step
    assert "--policy best-effort" in str(cancel_step["run"])
