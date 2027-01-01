"""CI summary names why each failed job failed (2026-12-04 stuck-PR triage).

Fixtures are trimmed from real soldr Linux x64 job logs of PRs #4571-#4584.
"""

from pathlib import Path

from conftest import load_script_module
from network_faults import canned_failure

ROOT = Path(__file__).parents[1]
REASONS = load_script_module(
    ROOT / ".github/scripts/ci_failure_reasons.py", "ci_failure_reasons"
)
SUMMARY = load_script_module(ROOT / ".github/scripts/ci_summary.py", "ci_summary")

TS = "2026-12-04T17:29:02.7967715Z "

DAEMON_STALL = f"""\
{TS} 1250.14 soldr: daemon has made no admissions or completions within the no-progress threshold; diagnostic dump: Ok
{TS} 1250.16 soldr: broker SESSION compile failed: soldr: ERROR: could not connect to the soldr daemon
{TS}error: could not compile `soldr-cli` (bin "soldr")
{TS}##[error]Process completed with exit code 101.
"""

TEST_FAILURES = f"""\
{TS}  215.01         FAIL [  58.111s] (2829/4903) soldr-cli::broker cli_broker_resurrection::issue_2476_sigstop_owner_is_fenced_after_lease_expiry
{TS}  215.01     soldr: broker resurrection did not complete: stable broker did not answer readiness
{TS}  215.01         FAIL [  29.169s] (2830/4903) soldr-cli::broker cli_broker_resurrection::issue_2554_env_json_against_mismatched_broker_stays_parseable
{TS}  982.23      Summary [ 976.347s] 4903 tests run: 4901 passed, 2 failed, 27 skipped
{TS}  982.23         FAIL [  58.111s] (2829/4903) soldr-cli::broker cli_broker_resurrection::issue_2476_sigstop_owner_is_fenced_after_lease_expiry
{TS}##[error]Process completed with exit code 100.
"""

RUNNER_SHUTDOWN = f"""\
{TS}  FAIL [ 462.636s] (100/4850) soldr-cli::cache_gc cli_cache_prune::cache_prune_target_dry_run_emits_json
{TS}##[error]The runner has received a shutdown signal. This can happen when the runner service is stopped.
{TS}##[error]The operation was canceled.
"""

BROKER_DEADLINE = f"""\
{TS}  105.01 soldr: broker first-response deadline exceeded (limit 10000ms) (request_id=1 phase=route-acquisition)
{TS}error: could not compile `dirs` (lib)
"""


def test_daemon_stall_is_named_and_marked_rerunnable():
    reason = REASONS.classify(DAEMON_STALL)
    assert reason.category == "soldr daemon stalled"
    assert reason.rerun
    assert "re-run" in reason.render()


def test_failed_tests_are_listed_once_each_and_outrank_their_own_output():
    reason = REASONS.classify(TEST_FAILURES)
    assert reason.category == "2 test(s) failed"
    assert "issue_2476_sigstop_owner_is_fenced_after_lease_expiry" in reason.detail
    assert reason.detail.count("issue_2476") == 1
    assert not reason.rerun


def test_runner_shutdown_outranks_tests_it_interrupted():
    reason = REASONS.classify(RUNNER_SHUTDOWN)
    assert reason.category == "runner shut down"
    assert "1 test(s) also failed" in reason.detail


def test_broker_deadline_is_infrastructure():
    assert REASONS.classify(BROKER_DEADLINE).category == "soldr broker unresponsive"


def test_compile_error_reports_the_rustc_error_line():
    log = f"{TS}error[E0425]: cannot find value `x` in this scope\n{TS}error: could not compile `soldr-cli`\n"
    reason = REASONS.classify(log)
    assert reason.category == "compile error"
    assert "E0425" in reason.detail


def test_forbidden_warnings_outrank_later_numeric_cache_stats():
    # #5547: compilation succeeded. A later cache report said `error: 54`.
    log = f"""{TS}soldr ci-test: stage `nextest-compile` (pid 9838) exited with exit status: 0
{TS}soldr ci-test: stage `nextest-compile` emitted 2 forbidden warning(s) (soldr#5437):
{TS}  [soldr-warning] soldr: warning: off-profile cargo invocation (soldr#4195)
{TS}  [nextest-ignoring-test-threads] warning: ignoring --test-threads because --no-run is specified
{TS}##[error]Process completed with exit code 1.
{TS}  error: 54
"""
    reason = REASONS.classify(log)
    assert reason.category == "forbidden warnings"
    assert "nextest-compile" in reason.detail
    assert "off-profile" in reason.detail
    assert "--test-threads" in reason.detail
    assert "error: 54" not in reason.detail
    assert not reason.rerun


def test_warning_summary_does_not_hide_the_primary_error():
    warning = "soldr ci-test: stage `nextest-compile` emitted 1 forbidden warning(s)"
    for cause in ("error: could not compile `app`", "##[error]builder unavailable"):
        reason = REASONS.classify(f"{cause}\n{warning}\n")
        assert cause.removeprefix("##[error]") in reason.detail


def test_warning_sample_redacts_the_complete_token_before_truncation():
    token = "test-only-secret-spanning-the-boundary"
    log = (
        "soldr ci-test: stage `nextest-compile` emitted 1 forbidden warning(s)\n"
        + "  [soldr-warning] "
        + "x" * 94
        + token
    )
    reasons = REASONS.explain(
        [{"name": "Linux", "id": 1, "steps": []}],
        "example/project",
        token,
        failed={"Linux"},
        fetch=lambda *_: log,
    )
    assert "test-only" not in reasons[0].detail
    assert "[REDACTED]" in reasons[0].detail


def test_oversized_warning_count_does_not_expand_the_summary():
    log = (
        f"{TS}soldr ci-test: stage `nextest-compile` emitted "
        + "9" * 4096
        + " forbidden warning(s) (soldr#5437):\n"
        + f"{TS}##[error]Process completed with exit code 1.\n"
    )
    reason = REASONS.classify(log, "Run prescribed host validation")
    assert reason.category == "failed"
    assert "Run prescribed host validation" in reason.detail
    assert len(reason.render()) < 512


def test_numeric_stat_alone_is_not_a_compile_diagnostic():
    reason = REASONS.classify(f"{TS}  error: 54\n", "Host validation")
    assert reason.category == "failed"
    assert "Host validation" in reason.detail


def test_unknown_failure_falls_back_to_the_failed_step():
    reason = REASONS.classify(
        f"{TS}##[error]Process completed with exit code 1.\n",
        "Run prescribed host validation",
    )
    assert "Run prescribed host validation" in reason.detail


def test_explain_reads_only_failed_jobs_and_survives_a_missing_log():
    jobs = [
        {
            "name": "Linux x64",
            "id": 1,
            "steps": [
                {"name": "Run prescribed host validation", "conclusion": "failure"}
            ],
        },
        {"name": "Lint", "id": 2, "steps": []},
    ]

    def fetch(_repo, job_id, _token):
        if job_id == 1:
            raise OSError("410 Gone")
        raise AssertionError("must not fetch a job that did not fail")

    reasons = REASONS.explain(
        jobs, "forge-ci/soldr", "t", failed={"Linux x64"}, fetch=fetch
    )
    assert [item.job for item in reasons] == ["Linux x64"]
    assert "Run prescribed host validation" in reasons[0].detail


def test_explanations_annotate_but_never_change_the_verdict(monkeypatch):
    audit = [
        "job 'Linux x64 / x86_64-unknown-linux-gnu' concluded failure",
        "job 'Lint' concluded cancelled",
    ]
    monkeypatch.setattr(
        SUMMARY.ci_failure_reasons,
        "explain",
        lambda jobs, repo, token, failed: [
            REASONS.Explanation(name, "soldr daemon stalled: x") for name in failed
        ],
    )
    monkeypatch.delenv("GITHUB_STEP_SUMMARY", raising=False)
    out = SUMMARY.explain_audit_failures(audit, [])
    assert len(out) == len(audit)
    assert out[0].endswith("-- soldr daemon stalled: x")
    assert out[1] == audit[1]


def test_a_broken_explainer_leaves_the_audit_untouched(monkeypatch):
    audit = ["job 'Linux x64 / x86_64-unknown-linux-gnu' concluded failure"]

    def boom(*_args, **_kwargs):
        raise RuntimeError("api down")

    monkeypatch.setattr(SUMMARY.ci_failure_reasons, "explain", boom)
    assert SUMMARY.explain_audit_failures(audit, []) == audit


def test_explain_bounds_six_slow_fetches_to_remaining_deadline_with_fake_clock(
    monkeypatch,
):
    """soldr#5448: six slow log fetches must never exceed the shared monotonic deadline."""
    now = [100.0]
    monkeypatch.setattr(REASONS.time, "monotonic", lambda: now[0])

    jobs = [
        {
            "name": f"Target {i}",
            "id": 1000 + i,
            "conclusion": "failure",
            "html_url": f"https://github.com/forge-ci/soldr/actions/runs/77/job/{1000 + i}",
            "steps": [{"name": f"Run step {i}", "conclusion": "failure"}],
        }
        for i in range(6)
    ]
    observed_timeouts: list[float] = []

    def slow_fetch(_repo: str, _job_id: int, _token: str, *, timeout: float) -> str:
        observed_timeouts.append(timeout)
        now[0] += 12.0
        return f"{TS}error[E0425]: missing symbol\n"

    # 30s total remaining, 10s cleanup headroom -> 20s diagnostic budget.
    # First fetch uses 12s (budget left 8s), second fetch uses 12s (budget left 0s),
    # remaining 4 jobs MUST degrade immediately without making HTTP requests.
    explanations = REASONS.explain(
        jobs,
        "forge-ci/soldr",
        "ghs_secret_12345",
        failed={f"Target {i}" for i in range(6)},
        fetch=slow_fetch,
        deadline=130.0,
        cleanup_headroom=10.0,
        per_request_timeout=15.0,
    )
    assert len(explanations) == 6
    assert len(observed_timeouts) == 2
    assert observed_timeouts[0] == 15.0
    assert observed_timeouts[1] == 8.0
    assert explanations[0].log_status is REASONS.LogFetchStatus.OK
    assert explanations[1].log_status is REASONS.LogFetchStatus.OK
    for idx in range(2, 6):
        item = explanations[idx]
        assert item.log_status is REASONS.LogFetchStatus.DEADLINE_EXHAUSTED
        assert f"Run step {idx}" in item.detail
        assert f"/job/{1000 + idx}" in item.detail
        assert "deadline exhausted" in item.detail


def test_explain_degrades_explicitly_on_403_and_timeout_without_leaking_token():
    """soldr#5448: distinguish HTTP 403 denial and timeout while preserving step/URL and redacting secrets."""
    import io
    import urllib.error

    secret = "ghs_TopSecretLogToken999999"
    jobs = [
        {
            "name": "Linux x64",
            "id": 501,
            "conclusion": "failure",
            "html_url": "https://github.com/forge-ci/soldr/actions/runs/88/job/501",
            "steps": [
                {"name": "Run prescribed host validation", "conclusion": "failure"}
            ],
        },
        {
            "name": "Windows x64",
            "id": 502,
            "conclusion": "failure",
            "html_url": "https://github.com/forge-ci/soldr/actions/runs/88/job/502",
            "steps": [{"name": "Replay archive", "conclusion": "failure"}],
        },
    ]

    def fault_fetch(_repo: str, job_id: int, _token: str, *, timeout: float) -> str:
        if job_id == 501:
            error = urllib.error.HTTPError(
                url="https://api.github.com/jobs/501/logs",
                code=403,
                msg=f"Forbidden Bearer {secret}",
                hdrs={},  # type: ignore[arg-type]
                fp=io.BytesIO(b""),
            )
            raise canned_failure(error)
        raise canned_failure(TimeoutError("timed out"))

    explanations = REASONS.explain(
        jobs,
        "forge-ci/soldr",
        secret,
        failed={"Linux x64", "Windows x64"},
        fetch=fault_fetch,
    )
    by_job = {e.job: e for e in explanations}
    assert by_job["Linux x64"].log_status is REASONS.LogFetchStatus.DENIED_403
    assert "HTTP 403" in by_job["Linux x64"].detail
    assert "Run prescribed host validation" in by_job["Linux x64"].detail
    assert "/job/501" in by_job["Linux x64"].detail
    assert secret not in by_job["Linux x64"].detail

    assert by_job["Windows x64"].log_status is REASONS.LogFetchStatus.TIMEOUT
    assert "timed out" in by_job["Windows x64"].detail
    assert "Replay archive" in by_job["Windows x64"].detail
    assert "/job/502" in by_job["Windows x64"].detail


def test_merge_group_ref_eviction_is_classified_as_infrastructure() -> None:
    # soldr#5669 (FLAKE-06): GitHub evicts temporary merge-group refs when the
    # queue rebuilds, producing `upload-pack: not our ref` during checkout.
    log = (
        f"{TS}fatal: remote error: upload-pack: not our ref "
        "0123456789abcdef0123456789abcdef01234567\n"
        f"{TS}##[error]The process '/usr/bin/git' failed with exit code 128\n"
    )
    reason = REASONS.classify(log, "Checkout")
    assert reason.category == "merge-queue ref evicted"
    assert reason.rerun
    assert "re-run" in reason.render()

    assert SUMMARY.is_merge_group_ref_eviction("merge_group", reason.render())
    assert SUMMARY.is_merge_group_ref_eviction(
        "merge_group", "fatal: remote error: upload-pack: not our ref deadbeef"
    )
    assert not SUMMARY.is_merge_group_ref_eviction("pull_request", reason.render())
    assert not SUMMARY.is_merge_group_ref_eviction("merge_group", "compile error")

    pairs = [
        SUMMARY.ci_summary_diagnostics.ReasonPair(
            job="Linux x64 (merge queue)", detail=reason.render()
        ),
        SUMMARY.ci_summary_diagnostics.ReasonPair(
            job="Lint", detail="compile error: missing ;"
        ),
    ]
    assert SUMMARY.merge_group_ref_eviction_jobs("merge_group", pairs) == [
        "Linux x64 (merge queue)"
    ]
    assert SUMMARY.merge_group_ref_eviction_jobs("pull_request", pairs) == []


def test_runner_capacity_cancellation_diagnostic_skips_log_fetch_and_guides_rerun() -> (
    None
):
    """soldr#5827: zero-step unassigned cancelled job is classified as RUNNER_CAPACITY_CANCELLED."""
    diag_mod = SUMMARY.ci_summary_diagnostics
    run_ctx = diag_mod.RunContext(
        repository="forge-ci/soldr",
        run_id="987654",
        run_attempt="1",
    )
    candidate = diag_mod.CandidateIdentity(
        kind=diag_mod.CandidateKind.PR_HEAD,
        expected_sha="a" * 40,
        selected_sha="a" * 40,
        pr_number=5827,
    )
    starved_job = {
        "name": "target-run aarch64-pc-windows-msvc",
        "id": 4444,
        "html_url": "https://github.com/forge-ci/soldr/actions/runs/987654/job/4444",
        "status": "completed",
        "conclusion": "cancelled",
        "runner_id": None,
        "runner_name": "",
        "labels": ["windows-11-arm"],
        "steps": [],
    }
    diag = diag_mod.diagnose_required_job(
        job_id="e2e-windows-arm64",
        needs={
            "ci-mode": {"result": "success", "outputs": {}},
            "e2e-windows-arm64-build": {"result": "success"},
            "e2e-windows-arm64": {"result": "cancelled"},
        },
        attempt_jobs=[starved_job],
        run_ctx=run_ctx,
        candidate=candidate,
        mode_label="minimal",
        skip_lint=False,
    )
    assert diag is not None
    assert diag.cause is diag_mod.SkipCause.RUNNER_CAPACITY_CANCELLED
    assert diag.runner_assigned is False
    assert "windows-11-arm" in diag.summary or "windows-11-arm" in diag.next_step
    assert "gh run rerun 987654 --failed" in diag.next_step

    # Audit explainer must never fetch logs for a cancelled zero-step job.
    audit = SUMMARY.run_attempt_failures([starved_job])
    assert audit == ["job 'target-run aarch64-pc-windows-msvc' concluded cancelled"]
    explained = SUMMARY.explain_audit_failures(audit, [starved_job])
    assert explained == audit
