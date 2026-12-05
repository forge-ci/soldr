"""CI summary names why each failed job failed (2026-12-04 stuck-PR triage).

Fixtures are trimmed from real soldr Linux x64 job logs of PRs #4571-#4584.
"""

from pathlib import Path

from conftest import load_script_module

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
    assert "Run prescribed host validation" in reasons[0].reason


def test_explanations_annotate_but_never_change_the_verdict(monkeypatch):
    audit = [
        "job 'Linux x64 / x86_64-unknown-linux-gnu' concluded failure",
        "job 'Lint' concluded cancelled",
    ]
    monkeypatch.setitem(
        SUMMARY.REASONS,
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

    monkeypatch.setitem(SUMMARY.REASONS, "explain", boom)
    assert SUMMARY.explain_audit_failures(audit, []) == audit
