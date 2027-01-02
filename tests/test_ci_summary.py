"""Always-running, fail-closed merge summary (setup-soldr#523)."""

import json
import sys
from dataclasses import replace
from functools import partial
from pathlib import Path

import pytest
import yaml
from network_faults import Reply, canned_client

from soldr._env import EnvKey

_SCRIPTS = Path(__file__).resolve().parents[1] / ".github" / "scripts"
if str(_SCRIPTS) not in sys.path:
    sys.path.insert(0, str(_SCRIPTS))  # pyright: ignore[reportSysPathMutation]

import ci_summary as SUMMARY  # noqa: E402

ROOT = Path(__file__).parents[1]
SHA = "a" * 40

# Clear ambient GitHub Actions runner env before every test so live runner vars
# (GITHUB_RUN_ID, GITHUB_REPOSITORY, GITHUB_STEP_SUMMARY, ...) never leak into
# deterministic unit tests (soldr#5545).
_AMBIENT_RUNNER_ENV_VARS: tuple[str, ...] = (
    "AUTHOR_PERMISSION",
    "CI_ATTEMPT_CANCELLED",
    "CI_MODE",
    "CI_NEEDS_JSON",
    "CI_SKIP_LINT",
    "CI_TRUSTED",
    "DOCS_ONLY",
    "EXPECTED_SHA",
    "GITHUB_ACTIONS",
    "GITHUB_EVENT_NAME",
    "GITHUB_EVENT_PATH",
    "GITHUB_JOB",
    "GITHUB_OUTPUT",
    "GITHUB_REF",
    "GITHUB_REPOSITORY",
    "GITHUB_RUN_ATTEMPT",
    "GITHUB_RUN_ID",
    "GITHUB_SERVER_URL",
    "GITHUB_SHA",
    "GITHUB_STEP_SUMMARY",
    "GITHUB_TOKEN",
    "GITHUB_WORKFLOW",
    "SELECTED_SHA",
)


@pytest.fixture(autouse=True)
def _isolate_ambient_github_env(monkeypatch: pytest.MonkeyPatch) -> None:
    for key in _AMBIENT_RUNNER_ENV_VARS:
        monkeypatch.delenv(key, raising=False)


def adapter():
    return {
        "schema_version": 1,
        "minimal_jobs": ["lint", "host"],
        "docs_jobs": ["docs-lint"],
        "test_jobs": ["extra-test"],
    }


def full_contract():
    return {
        "schema_version": 1,
        "required_jobs": ["lint", "host", "platform-smoke"],
        "targets": [
            {"triple": "board", "ci": {"build_job": "build", "run_job": "run"}}
        ],
    }


def doc(fields):
    return SUMMARY.JsonDocument(fields)


def check(needs, **overrides):
    inputs = {
        "mode": "full",
        "docs_only": False,
        "event_name": "pull_request",
        "author_permission": "read",
        "expected_sha": SHA,
        "selected_sha": SHA,
        **overrides,
    }
    return SUMMARY.summary_failures(
        doc(adapter()), doc(full_contract()), doc(needs), **inputs
    )


def passing():
    return {
        job: {"result": "success"}
        for job in SUMMARY.required_jobs(
            doc(adapter()), doc(full_contract()), "full", False
        )
        | {"build-linux-x64-mq", "python-tests"}
    }


@pytest.mark.parametrize(
    "state", ["missing", "skipped", "cancelled", "abandoned", "neutral", "failure"]
)
def test_green_aggregate_cannot_hide_one_unsuccessful_platform(state):
    needs = passing()
    if state == "missing":
        del needs["run"]
    else:
        needs["run"] = {"result": state}
    expected = f"run: {state}"
    if state in {"cancelled", "abandoned"}:
        expected += (
            " (execution unproven; runner capacity does not waive required "
            "coverage; rerun the lane)"
        )
    assert expected in check(needs, event_name="schedule")


def test_full_pass_binds_candidate_and_includes_the_test_tier():
    assert check(passing(), event_name="schedule") == []
    assert check(passing(), event_name="schedule", selected_sha="b" * 40)
    needs = passing()
    del needs["extra-test"]
    assert "extra-test: missing" in check(needs, event_name="schedule")


@pytest.mark.parametrize("permission", ["read", "triage", "none", "unknown", ""])
def test_external_author_cannot_downgrade_even_with_all_minimal_jobs_green(permission):
    assert "external or unresolved author requires full CI" in check(
        passing(), mode="minimal", author_permission=permission
    )


def test_trusted_minimal_does_not_require_skipped_full_jobs():
    needs = {
        job: {"result": "success"}
        for job in ["ci-mode", "path-selection", "lint", "host"]
    }
    assert check(needs, mode="minimal", author_permission="write") == []
    assert check(needs, mode="test", author_permission="write") == []
    assert check(
        needs, mode="minimal", author_permission="write", event_name="workflow_dispatch"
    )


def test_trusted_without_skip_lint_requires_the_minimal_gate():
    """A trusted head whose Lint job ran must not require the lint-docs stand-in.

    ci-mode reports `trusted` for any attested in-policy head but only reports
    `skip_lint` when the Lint gate carries a Ci-Attestation trailer. The
    workflow runs `lint` and never starts `lint-docs` in the second case, so
    requiring docs_jobs here made a green PR's summary permanently red.
    """
    needs = {
        job: {"result": "success"}
        for job in ["ci-mode", "path-selection", "lint", "host"]
    }
    assert (
        check(
            needs,
            mode="minimal",
            author_permission="admin",
            trusted=True,
            skip_lint=False,
        )
        == []
    )
    # Verified heads require no stand-in job.
    assert (
        check(
            needs,
            mode="minimal",
            author_permission="admin",
            trusted=True,
            skip_lint=True,
        )
        == []
    )


def test_skip_lint_requires_the_stand_in_and_the_host_suite():
    needs = {
        job: {"result": "success"} for job in ["ci-mode", "path-selection", "docs-lint"]
    }
    policy = {
        "mode": "minimal",
        "author_permission": "admin",
        "trusted": True,
        "skip_lint": True,
    }
    assert check(needs, **policy) == ["host: missing"]
    needs["host"] = {"result": "success"}
    assert check(needs, **policy) == []


def test_docs_gate_requires_successful_ci_mode_and_docs_lint():
    needs = {job: {"result": "success"} for job in ["ci-mode", "docs-lint"]}
    assert check(needs, mode="minimal", docs_only=True, author_permission="admin") == []
    needs["ci-mode"] = {"result": "failure"}
    assert check(needs, mode="minimal", docs_only=True, author_permission="admin")
    assert check(needs, docs_only=True)


def test_merge_group_requires_lint_python_and_mq_build():
    real_adapter = json.loads((ROOT / "ci/summary-contract.json").read_text())
    real_full = json.loads((ROOT / "ci/canonical-targets.json").read_text())

    def check_real(needs, **overrides):
        inputs = {
            "mode": "minimal",
            "docs_only": False,
            "event_name": "merge_group",
            "author_permission": "unknown",
            "expected_sha": SHA,
            "selected_sha": SHA,
            **overrides,
        }
        return SUMMARY.summary_failures(
            doc(real_adapter), doc(real_full), doc(needs), **inputs
        )

    green = {
        "ci-mode": {"result": "success"},
        "lint": {"result": "success"},
        "python-tests": {"result": "success"},
        "build-linux-x64": {"result": "skipped"},
        "build-linux-x64-mq": {"result": "success"},
        "path-selection": {"result": "skipped"},
    }
    assert check_real(green) == []
    without_python = {k: v for k, v in green.items() if k != "python-tests"}
    assert "python-tests: missing" in check_real(without_python)
    assert "lint: failure" in check_real({**green, "lint": {"result": "failure"}})
    assert "build-linux-x64-mq: failure" in check_real(
        {**green, "build-linux-x64-mq": {"result": "failure"}}
    )
    assert "build-linux-x64-mq: missing" in check_real(
        {k: v for k, v in green.items() if k != "build-linux-x64-mq"}
    )
    for job in ("python-tests", "build-linux-x64-mq"):
        assert f"{job}: skipped" in check_real({**green, job: {"result": "skipped"}})
    # Attested queue candidates require Linux and Python tests.
    attested = {
        **green,
        "lint": {"result": "skipped"},
        "lint-docs": {"result": "skipped"},
    }
    assert check_real(attested, trusted=True, skip_lint=True) == []
    for outputs in (
        {"skip_python_tests": "true"},
        {"plan": json.dumps({"skip_python_tests": True})},
        {"plan": json.dumps({"skip_python_tests": True}), "skip_python_tests": "false"},
    ):
        skipped = {**attested, "ci-mode": {"result": "success", "outputs": outputs}}
        failures = check_real(skipped, trusted=True, skip_lint=True)
        assert any("skip_python_tests=true" in message for message in failures)
    assert "build-linux-x64-mq: failure" in check_real(
        {**attested, "build-linux-x64-mq": {"result": "failure"}},
        trusted=True,
        skip_lint=True,
    )


def test_unknown_mode_fails_clearly():
    with pytest.raises(ValueError, match="unknown CI mode"):
        check(passing(), mode="")


def test_merge_queue_accepts_minimal_or_full():
    assert check(passing(), event_name="merge_group") == []
    assert "merge queue requires minimal or full CI" in check(
        passing(), event_name="merge_group", mode="test"
    )


def test_nightly_requires_full():
    assert check(passing(), event_name="schedule") == []
    assert any(
        "requires full CI" in failure
        for failure in check(passing(), event_name="schedule", mode="minimal")
    )


def test_main_push_requires_the_linux_test_tier():
    # ci_mode selects `test` for a main push; the hosted macOS/Windows-arm
    # matrix stays on nightly, candidate dispatch and ci-full.
    assert check(passing(), event_name="push", mode="test") == []
    for mode in ("minimal", "full"):
        assert "push to main requires the test tier" in check(
            passing(), event_name="push", mode=mode
        ), mode


def _job(name, conclusion: str | None = "success", status="completed"):
    return {"name": name, "status": status, "conclusion": conclusion}


def test_run_attempt_audit_passes_success_and_skipped():
    jobs = [
        _job("Lint"),
        _job("Cook size gate", "skipped"),
        _job("CI summary", None, "in_progress"),
    ]
    assert SUMMARY.run_attempt_failures(jobs) == []


@pytest.mark.parametrize(
    "conclusion", ["failure", "cancelled", "timed_out", "action_required", "neutral"]
)
def test_run_attempt_audit_fails_any_unsuccessful_job(conclusion):
    failures = SUMMARY.run_attempt_failures(
        [_job("Lint"), _job("CI Pre / plan", conclusion)]
    )
    assert failures == [f"job 'CI Pre / plan' concluded {conclusion}"]


def test_run_attempt_audit_fails_unfinished_and_empty():
    assert SUMMARY.run_attempt_failures(
        [_job("reld dogfood proof (linux x64)", None, "in_progress")]
    )
    assert SUMMARY.run_attempt_failures([]) == ["run attempt job list is empty"]


def test_run_attempt_audit_exempts_only_post_summary_jobs():
    jobs = [
        _job("End-of-queue cache janitor", None, "queued"),
        _job("Cancel run (bootstrap soldr failed)", "skipped"),
        _job("CI Pre / janitor", None, "in_progress"),
    ]
    assert SUMMARY.run_attempt_failures(jobs) == []


def test_run_attempt_audit_still_fails_a_finished_unordered_job():
    assert SUMMARY.run_attempt_failures([_job("CI Pre / janitor", "failure")])


def test_summary_needs_every_job_it_can_wait_for():
    """The audit is only sound if every non-exempt job finishes first."""
    workflow = yaml.safe_load((ROOT / ".github/workflows/ci.yml").read_text())
    jobs = workflow["jobs"]
    needs = set(jobs["ci-summary"]["needs"])
    for job_id, job in jobs.items():
        name = str(job.get("name", job_id))
        if (
            job_id == "ci-summary"
            or name.startswith(SUMMARY._AUDIT_EXEMPT_PREFIXES)
            or name.startswith(SUMMARY._AUDIT_UNORDERED_PREFIXES)
        ):
            continue
        assert job_id in needs, job_id


def test_test_adapter_must_add_real_jobs_beyond_minimal():
    declaration = adapter()
    declaration["test_jobs"] = ["lint", "host"]
    with pytest.raises(ValueError, match="test tier must add"):
        SUMMARY.required_jobs(doc(declaration), doc(full_contract()), "test", False)


@pytest.mark.parametrize("group", ["minimal_jobs", "docs_jobs", "test_jobs"])
def test_policy_checks_cannot_masquerade_as_test_jobs(group):
    declaration = adapter()
    declaration[group] = ["ci-mode"]
    with pytest.raises(ValueError, match="policy prerequisites"):
        SUMMARY.required_jobs(doc(declaration), doc(full_contract()), "full", False)


def test_build_only_target_cannot_pass_summary():
    contract = full_contract()
    contract["targets"][0]["ci"]["run_job"] = None
    assert SUMMARY.summary_failures(
        doc(adapter()),
        doc(contract),
        doc(passing()),
        mode="full",
        docs_only=False,
        event_name="schedule",
        author_permission="read",
        expected_sha=SHA,
        selected_sha=SHA,
    ) == ["board: no full-CI execution job"]


def runtime(**fakes: object):
    """The production runtime with the named fields replaced by typed fakes."""
    return replace(SUMMARY.SummaryRuntime(), **fakes)


# Real cancel and replacement lookups are never reached by these helpers: a test
# that expects one must pass its own fake, so an unexpected call fails loudly.
def _must_not_cancel(
    repository: str, run_id: str, token: str, /, *, runtime: SUMMARY.SummaryRuntime
) -> None:
    pytest.fail("a test reached the real force-cancel call")


def _must_not_look_up_replacement(
    repository: str,
    run_id: str,
    token: str,
    /,
    *,
    event_name: str,
    head_sha: str,
    deadline: float | None,
    runtime: SUMMARY.SummaryRuntime,
) -> str:
    pytest.fail("a test reached the real replacement lookup")


def _completed_lint(*_args: str, runtime: SUMMARY.SummaryRuntime) -> list[object]:
    return [{"name": "Lint", "status": "completed", "conclusion": "success"}]


def _replacement(
    url: str,
    *_args: str,
    event_name: str,
    head_sha: str,
    deadline: float | None,
    runtime: SUMMARY.SummaryRuntime,
) -> str:
    return url


def cli_environment(tmp_path, monkeypatch, **fakes: object):
    """Write the CLI inputs and env; return (report path, argv, runtime)."""
    fakes.setdefault("list_attempt_jobs", _completed_lint)
    fakes.setdefault("force_cancel", _must_not_cancel)
    # No GITHUB_TOKEN here, so the real lookup returns "" without a call.
    fakes.setdefault("lookup_replacement", partial(_replacement, ""))
    adapter_path = tmp_path / "adapter.json"
    manifest_path = tmp_path / "full.json"
    report_path = tmp_path / "summary.json"
    adapter_path.write_text(json.dumps(adapter()))
    manifest_path.write_text(json.dumps(full_contract()))
    for key, value in {
        "CI_NEEDS_JSON": json.dumps(passing()),
        "CI_MODE": "full",
        "DOCS_ONLY": "false",
        "AUTHOR_PERMISSION": "read",
        "GITHUB_EVENT_NAME": "pull_request",
        "EXPECTED_SHA": SHA,
        "SELECTED_SHA": "b" * 40,
    }.items():
        monkeypatch.setenv(key, value)
    argv = [
        "--adapter",
        str(adapter_path),
        "--full-contract",
        str(manifest_path),
        "--report",
        str(report_path),
    ]
    return report_path, argv, runtime(**fakes)


def test_cli_failure_report_preserves_candidate_identity(tmp_path, monkeypatch):
    report_path, argv, rt = cli_environment(tmp_path, monkeypatch)
    assert SUMMARY.main(argv, runtime=rt) == 1
    report = json.loads(report_path.read_text())
    assert report["schema"] == "fleet-ci-summary/v1"
    assert report["expected_sha"] == SHA
    assert not report["success"]
    assert report["failures"]


@pytest.mark.parametrize(
    "permission, exit_code", [("read", 1), (None, 1), ("admin", 0)]
)
def test_rerun_summary_rechecks_permission_instead_of_cached_write(
    tmp_path, monkeypatch, permission, exit_code
):
    event_path = tmp_path / "event.json"
    event = {
        "pull_request": {
            "user": {"login": "author"},
            "head": {"sha": SHA},
            "labels": [],
        }
    }
    event_path.write_text(json.dumps(event))
    queries = []

    def lookup(payload, repository, token):
        queries.append((payload, repository, token))
        return permission

    report_path, argv, rt = cli_environment(
        tmp_path,
        monkeypatch,
        lookup_permission=lookup,
        lookup_pull_request=lambda *_: event,
    )
    monkeypatch.setenv("GITHUB_EVENT_PATH", str(event_path))
    monkeypatch.setenv("GITHUB_REPOSITORY", "o/r")
    monkeypatch.setenv("GITHUB_TOKEN", "test-token")
    monkeypatch.setenv("CI_MODE", "minimal")
    monkeypatch.setenv("AUTHOR_PERMISSION", "write")
    monkeypatch.setenv("SELECTED_SHA", SHA)
    assert SUMMARY.main(argv, runtime=rt) == exit_code
    assert queries == [(event, "o/r", "test-token")]
    report = json.loads(report_path.read_text())
    assert report["author_permission"] == (permission or "unknown")


def test_rerun_cannot_reuse_minimal_after_current_labels_require_more():
    test_event = {
        "pull_request": {"head": {"sha": SHA}, "labels": [{"name": "ci-test"}]}
    }
    test_failures = SUMMARY.current_selection_failures(
        test_event,
        mode="minimal",
        selected_sha=SHA,
        permission="admin",
        aliases=SUMMARY.ci_mode.LabelAliases(),
    )
    assert test_failures == ["current PR requires test CI; cached mode is minimal"]

    for raw_label in ("ci-full", "CI-FULL"):
        full_event = {
            "number": 5827,
            "pull_request": {
                "head": {"sha": SHA},
                "labels": [{"name": raw_label}],
            },
        }
        ban_failures = SUMMARY.current_selection_failures(
            full_event,
            mode="minimal",
            selected_sha=SHA,
            permission="admin",
            aliases=SUMMARY.ci_mode.LabelAliases(),
        )
        assert ban_failures
        assert any(
            "ci-full" in f.lower() and "banned" in f.lower() for f in ban_failures
        ), ban_failures
        assert not any("current PR requires full CI" in f for f in ban_failures), (
            ban_failures
        )


def test_current_head_and_legacy_labels_are_authoritative():
    event = {"pull_request": {"head": {"sha": "b" * 40}, "labels": []}}
    assert SUMMARY.current_selection_failures(
        event,
        mode="full",
        selected_sha=SHA,
        permission="admin",
        aliases=SUMMARY.ci_mode.LabelAliases(),
    )
    event["pull_request"]["head"]["sha"] = SHA
    event["pull_request"]["labels"] = [{"name": "ci:test"}]
    assert SUMMARY.current_selection_failures(
        event,
        mode="minimal",
        selected_sha=SHA,
        permission="admin",
        aliases=SUMMARY.ci_mode.LabelAliases(
            (SUMMARY.ci_mode.LabelAlias("ci:test", "ci-test"),)
        ),
    ) == ["current PR requires test CI; cached mode is minimal"]

    event["pull_request"]["labels"] = [{"name": "ci:full"}]
    ban_failures = SUMMARY.current_selection_failures(
        event,
        mode="test",
        selected_sha=SHA,
        permission="admin",
        aliases={"ci:full": "ci-full"},
    )
    assert ban_failures
    assert any("ci:full" in f and "banned" in f.lower() for f in ban_failures)
    assert not any("current PR requires full CI" in f for f in ban_failures)


def test_missing_current_metadata_fails_even_when_cached_full_is_green():
    assert SUMMARY.current_selection_failures(
        None,
        mode="full",
        selected_sha=SHA,
        permission="admin",
        aliases=SUMMARY.ci_mode.LabelAliases(),
    )


def test_cli_rerun_uses_live_labels_instead_of_original_event(tmp_path, monkeypatch):
    original = {"number": 5827, "pull_request": {"head": {"sha": SHA}, "labels": []}}
    current_test = {
        "number": 5827,
        "pull_request": {"head": {"sha": SHA}, "labels": [{"name": "ci-test"}]},
    }
    permission_inputs = []

    def permission(payload, *_):
        permission_inputs.append(payload)
        return "admin"

    report_path, argv, rt = cli_environment(
        tmp_path,
        monkeypatch,
        lookup_pull_request=lambda *_: current_test,
        lookup_permission=permission,
    )
    event_path = tmp_path / "event.json"
    event_path.write_text(json.dumps(original))
    monkeypatch.setenv("GITHUB_EVENT_PATH", str(event_path))
    monkeypatch.setenv("CI_MODE", "minimal")
    monkeypatch.setenv("SELECTED_SHA", SHA)
    assert SUMMARY.main(argv, runtime=rt) == 1
    assert permission_inputs == [current_test]
    assert (
        "current PR requires test CI; cached mode is minimal"
        in json.loads(report_path.read_text())["failures"]
    )

    # Live `ci-full` added after run start must emit the explicit ban error
    # and NEVER claim "current PR requires full CI".
    current_full = {
        "number": 5827,
        "pull_request": {"head": {"sha": SHA}, "labels": [{"name": "ci-full"}]},
    }
    rt = replace(rt, lookup_pull_request=lambda *_: current_full)
    assert SUMMARY.main(argv, runtime=rt) == 1
    full_failures = json.loads(report_path.read_text())["failures"]
    assert any(
        "ci-full" in f.lower() and "banned" in f.lower() and "./push" in f
        for f in full_failures
    ), full_failures
    assert not any("current PR requires full CI" in f for f in full_failures), (
        full_failures
    )


def test_merge_summary_runs_even_when_selector_or_required_cells_fail() -> None:
    """The summary is the stable merge context, so it must survive upstream failure.

    A skipped `Full coverage` job is not a merge summary: without an
    `always()` gate the context this change installs would simply not be
    reported on the runs where a decision is most needed.
    """
    jobs = yaml.safe_load((ROOT / ".github/workflows/ci.yml").read_text())["jobs"]
    summary = jobs.get("ci-summary")
    assert summary, "a skipped Full coverage job is not a merge summary"
    assert summary["name"] == "CI summary"
    # The closing-PR run only cancels its queued siblings; it reports nothing.
    assert summary["if"] == "${{ always() && needs.ci-mode.result != 'skipped' }}"
    assert set(jobs["full-coverage"]["needs"]) <= set(summary["needs"])
    assert {"lint-docs", "build-linux-x64-mq", "full-coverage"} <= set(summary["needs"])


def test_run_attempt_audit_allows_only_a_superseded_cache_janitor():
    assert (
        SUMMARY.run_attempt_failures([_job("CI Pre / Cache janitor", "cancelled")])
        == []
    )
    assert SUMMARY.run_attempt_failures([_job("CI Pre / Cache janitor", "failure")])
    assert SUMMARY.run_attempt_failures(
        [_job("CI Pre / Repository Actions cache budget", "cancelled")]
    )


def test_superseded_attempt_concludes_cancelled_not_failure(tmp_path, monkeypatch):
    """A superseded attempt's summary sees ci-mode cancelled and CI_MODE empty.

    It must cancel itself instead of reporting FAILURE on the PR head.
    """
    report_path, argv, rt = cli_environment(tmp_path, monkeypatch)
    monkeypatch.setenv("CI_MODE", "")
    monkeypatch.setenv("CI_ATTEMPT_CANCELLED", "true")
    calls = []
    rt = replace(
        rt,
        force_cancel=lambda *args, runtime: calls.append(args),
        cancel_grace_seconds=0.0,
    )
    SUMMARY.main(argv, runtime=rt)
    assert calls, "a cancelled attempt must cancel the summary job"
    assert not report_path.exists(), "no contract verdict on a cancelled attempt"


def test_cancelled_attempt_fails_closed_when_cancel_is_refused(tmp_path, monkeypatch):
    _, argv, rt = cli_environment(tmp_path, monkeypatch)
    monkeypatch.setenv("CI_ATTEMPT_CANCELLED", "true")

    def refuse(*_args: str, runtime: SUMMARY.SummaryRuntime) -> None:
        raise OSError("403")

    rt = replace(rt, force_cancel=refuse)
    assert SUMMARY.main(argv, runtime=rt) == 1


def test_live_attempt_still_fails_on_missing_mode(tmp_path, monkeypatch):
    _, argv, rt = cli_environment(
        tmp_path,
        monkeypatch,
        force_cancel=lambda *_, runtime: pytest.fail("must not cancel"),
    )
    monkeypatch.setenv("CI_MODE", "")
    monkeypatch.setenv("CI_ATTEMPT_CANCELLED", "false")
    assert SUMMARY.main(argv, runtime=rt) == 1


def test_summary_job_exposes_attempt_cancellation_and_can_cancel() -> None:
    summary = yaml.safe_load((ROOT / ".github/workflows/ci.yml").read_text())["jobs"][
        "ci-summary"
    ]
    # Status functions are invalid outside `if:`; an env use breaks the file.
    assert "cancelled()" not in str(summary.get("env", {}))
    flag, run = [
        s
        for s in summary["steps"]
        if "CI_ATTEMPT_CANCELLED" in s.get("run", "")
        or "ci_summary.py" in s.get("run", "")
    ]
    assert flag["if"] == "${{ cancelled() }}"
    assert "GITHUB_ENV" in flag["run"]
    assert run["if"] == "${{ success() || cancelled() }}"
    assert summary["permissions"]["actions"] == "write"


@pytest.mark.parametrize("flag", ["", "true"])
@pytest.mark.parametrize(
    "bad", ["failure", "timed_out", "startup_failure", "action_required"]
)
def test_cancelled_selector_cannot_hide_failed_job(tmp_path, monkeypatch, flag, bad):
    _, argv, rt = cli_environment(
        tmp_path,
        monkeypatch,
        list_attempt_jobs=lambda *_, runtime: [
            _job("CI mode", "cancelled"),
            _job("Required child", bad),
        ],
        force_cancel=lambda *_, runtime: pytest.fail("must not cancel"),
    )
    monkeypatch.setenv("CI_MODE", "")
    monkeypatch.setenv("CI_ATTEMPT_CANCELLED", flag)
    monkeypatch.setenv(
        "CI_NEEDS_JSON",
        json.dumps(
            {
                "ci-mode": {"result": "cancelled", "outputs": {}},
            }
        ),
    )
    assert SUMMARY.main(argv, runtime=rt) == 1


def test_cancelled_selector_without_flag_concludes_cancelled(
    tmp_path, monkeypatch, capsys
):
    calls = []
    report_path, argv, rt = cli_environment(
        tmp_path,
        monkeypatch,
        list_attempt_jobs=lambda *args, runtime: (
            calls.append(args)
            or [
                _job("CI mode", "cancelled"),
                _job("Lint", "cancelled"),
            ]
        ),
        force_cancel=lambda *_, runtime: None,
    )
    monkeypatch.delenv("CI_ATTEMPT_CANCELLED", raising=False)
    monkeypatch.setenv("CI_MODE", "")
    monkeypatch.setenv(
        "CI_NEEDS_JSON",
        json.dumps(
            {
                "ci-mode": {"result": "cancelled", "outputs": {}},
                "lint": {"result": "cancelled", "outputs": {}},
            }
        ),
    )

    # Model GitHub terminating the process after accepting force-cancel.
    def cancelled(_seconds):
        raise SystemExit(130)

    rt = replace(rt, sleep=cancelled)
    with pytest.raises(SystemExit) as result:
        SUMMARY.main(argv, runtime=rt)
    assert result.value.code == 130
    assert calls
    assert "concluding cancelled" in capsys.readouterr().out
    assert not report_path.exists()


def test_failed_selector_with_empty_mode_still_fails(tmp_path, monkeypatch):
    _, argv, rt = cli_environment(
        tmp_path,
        monkeypatch,
        force_cancel=lambda *_, runtime: pytest.fail("must not cancel"),
    )
    monkeypatch.setenv("CI_MODE", "")
    monkeypatch.delenv("CI_ATTEMPT_CANCELLED", raising=False)
    monkeypatch.setenv(
        "CI_NEEDS_JSON", json.dumps({"ci-mode": {"result": "failure", "outputs": {}}})
    )
    assert SUMMARY.main(argv, runtime=rt) == 1


@pytest.mark.parametrize("outcome", ["success", "unfinished", "failure", "cancelled"])
def test_cli_retries_stale_job_snapshot(tmp_path, monkeypatch, capsys, outcome):
    snapshots = []
    sleeps = []

    def listing(*_args: str, runtime: SUMMARY.SummaryRuntime) -> list[object]:
        snapshots.append(True)
        if len(snapshots) == 1 or outcome == "unfinished":
            return [_job("Lint", None, "in_progress")]
        return [_job("Lint", outcome)]

    report_path, argv, rt = cli_environment(
        tmp_path, monkeypatch, list_attempt_jobs=listing, sleep=sleeps.append
    )
    monkeypatch.setenv("GITHUB_EVENT_NAME", "merge_group")
    monkeypatch.setenv("SELECTED_SHA", SHA)
    assert SUMMARY.main(argv, runtime=rt) == int(outcome != "success")
    report = json.loads(report_path.read_text())
    assert len(snapshots) == (8 if outcome == "unfinished" else 2)
    assert sleeps == [10] * (len(snapshots) - 1)
    assert "attempt 1/8" in capsys.readouterr().out
    if outcome == "unfinished":
        assert report["failures"] == ["job 'Lint' has not completed (in_progress)"]
    elif outcome != "success":
        assert report["failures"] == [f"job 'Lint' concluded {outcome}"]
    else:
        assert report["success"]


def test_failed_snapshot_without_job_id_links_the_current_attempt(
    tmp_path, monkeypatch
):
    report_path, argv, rt = cli_environment(
        tmp_path,
        monkeypatch,
        list_attempt_jobs=lambda *_, runtime: [_job("Lint", "failure")],
    )
    monkeypatch.setenv(EnvKey.GITHUB_EVENT_NAME.value, "merge_group")
    monkeypatch.setenv(EnvKey.SELECTED_SHA.value, SHA)
    monkeypatch.setenv(EnvKey.GITHUB_REPOSITORY.value, "example/fixture")
    monkeypatch.setenv(EnvKey.GITHUB_RUN_ID.value, "123456")
    monkeypatch.setenv(EnvKey.GITHUB_RUN_ATTEMPT.value, "2")
    assert SUMMARY.main(argv, runtime=rt) == 1
    match json.loads(report_path.read_text(encoding="utf-8")):
        case {"failures": [str() as failure]}:
            assert "job 'Lint' concluded failure" in failure
            assert "job id unavailable" in failure
            assert (
                "https://github.com/example/fixture/actions/runs/123456/attempts/2"
                in failure
            )
        case _:
            pytest.fail("expected one actionable failure in the summary report")


@pytest.mark.parametrize("conclusion", ["success", "failure", "cancelled"])
def test_job_snapshot_retry_never_waits_on_ci_pre(monkeypatch, conclusion):
    jobs = [
        _job("CI summary", None, "in_progress"),
        _job("End-of-queue cache janitor", None, "queued"),
        _job("CI Pre / plan", None, "in_progress"),
        _job("CI Pre / Cache janitor", "cancelled"),
        _job("Lint", conclusion),
    ]
    calls = []
    rt = runtime(
        list_attempt_jobs=lambda *args, runtime: calls.append(args) or jobs,
        sleep=lambda _: pytest.fail("must not wait on CI Pre"),
    )
    snapshot = SUMMARY.settled_run_attempt_jobs(
        "owner/repo", "123", "2", "token", runtime=rt
    )
    assert calls == [("owner/repo", "123", "2", "token")]
    assert SUMMARY.run_attempt_failures(snapshot) == (
        [] if conclusion == "success" else [f"job 'Lint' concluded {conclusion}"]
    )


def starved_probe():
    return {
        **_job("reld live fetch (macos arm64)", "cancelled"),
        "runner_id": 0,
        "runner_name": "",
        "steps": [],
    }


@pytest.mark.parametrize("runner_name", [None, ""])
def test_starved_nightly_probe(runner_name):
    assert SUMMARY.starved_nightly_probe(
        {**starved_probe(), "runner_name": runner_name}, "schedule"
    )


@pytest.mark.parametrize(
    "change",
    [
        {"conclusion": "failure"},
        {"status": "queued"},
        {"runner_id": 123},
        {"runner_name": "macos-runner"},
        {"steps": [{"name": "Set up job"}]},
        {"name": "Lint"},
    ],
)
def test_started_or_failed_probe_is_never_infrastructure(change):
    assert not SUMMARY.starved_nightly_probe({**starved_probe(), **change}, "schedule")


@pytest.mark.parametrize("field", ["runner_id", "runner_name", "steps"])
def test_incomplete_api_evidence_fails_closed(field):
    job = starved_probe()
    del job[field]
    assert not SUMMARY.starved_nightly_probe(job, "schedule")


@pytest.mark.parametrize(
    "event", ["pull_request", "merge_group", "push", "workflow_dispatch"]
)
def test_starvation_exception_is_nightly_only(event):
    assert not SUMMARY.starved_nightly_probe(starved_probe(), event)


@pytest.mark.parametrize("other_failure", [False, True])
def test_nightly_infrastructure_cancels_only_without_real_failures(
    tmp_path, monkeypatch, other_failure
):
    jobs = [
        starved_probe(),
        _job("Linux musl", "failure" if other_failure else "success"),
    ]
    cancelled = []
    report_path, argv, rt = cli_environment(
        tmp_path,
        monkeypatch,
        list_attempt_jobs=lambda *_, runtime: jobs,
        conclude_cancelled=lambda *, deadline=None, runtime: cancelled.append(True)
        or 97,
    )
    monkeypatch.setenv("GITHUB_EVENT_NAME", "schedule")
    monkeypatch.setenv("SELECTED_SHA", SHA)
    assert SUMMARY.main(argv, runtime=rt) == (1 if other_failure else 97)
    assert cancelled == ([] if other_failure else [True])
    report = json.loads(report_path.read_text())
    assert report["success"] is False
    assert report["infrastructure_jobs"] == [starved_probe()["name"]]
    assert bool(report["failures"]) == other_failure


def test_trusted_merge_queue_entry_is_accepted_without_an_author_permission():
    """ci-mode trusts a queue entry whose tree equals an attested PR head
    (forge-ci/ci.yml#538); merge_group carries no author, so the permission is
    "unknown". Rejecting it ejected every trusted entry from the queue (#4154).
    """
    needs = {
        job: {"result": "success"}
        for job in [
            "ci-mode",
            "path-selection",
            "lint",
            "host",
            "python-tests",
            "build-linux-x64-mq",
        ]
    }
    assert (
        check(
            needs,
            mode="minimal",
            author_permission="unknown",
            event_name="merge_group",
            trusted=True,
        )
        == []
    )
    # Trust never downgrades a run that must be full or push to main.
    for event in ("push", "workflow_dispatch", "schedule"):
        assert any(
            "attested skip is limited to" in f
            for f in check(needs, mode="minimal", event_name=event, trusted=True)
        ), event


@pytest.mark.parametrize(
    "outcome",
    [
        "success",
        "failure",
        "cancelled",
        "timed_out",
        "startup_failure",
        "action_required",
    ],
)
def test_empty_then_stale_snapshot_is_refreshed(tmp_path, monkeypatch, outcome):
    snapshots = iter(
        [
            [],
            [_job("Lint", None, "in_progress")],
            [_job("Lint", outcome)],
        ]
    )
    sleeps = []
    report_path, argv, rt = cli_environment(
        tmp_path,
        monkeypatch,
        list_attempt_jobs=lambda *_, runtime: next(snapshots),
        sleep=sleeps.append,
    )
    monkeypatch.setenv("GITHUB_EVENT_NAME", "merge_group")
    monkeypatch.setenv("SELECTED_SHA", SHA)
    assert SUMMARY.main(argv, runtime=rt) == int(outcome != "success")
    assert sleeps == [10, 10]
    assert json.loads(report_path.read_text())["failures"] == (
        [] if outcome == "success" else [f"job 'Lint' concluded {outcome}"]
    )


def test_empty_snapshot_exhaustion_fails_closed():
    calls, sleeps = [], []
    rt = runtime(
        list_attempt_jobs=lambda *_, runtime: calls.append(True) or [],
        sleep=sleeps.append,
    )
    jobs = SUMMARY.settled_run_attempt_jobs(
        "owner/repo", "123", "1", "token", runtime=rt
    )
    assert SUMMARY.run_attempt_failures(jobs) == ["run attempt job list is empty"]
    assert len(calls) == 8
    assert sleeps == [10] * 7


def test_pagination_does_not_trust_stale_total_count():
    pages = []
    # A full page with a stale total_count must not hide the next page's failure.
    batches = [
        [_job(f"job-{i}", "success") for i in range(100)],
        [_job("Linux", "failure")],
        [],
    ]

    replies = [
        Reply(json.dumps({"total_count": 100, "jobs": jobs}).encode())
        for jobs in batches
    ]
    http = canned_client(*replies, sent=pages)
    jobs = SUMMARY.list_run_attempt_jobs("owner/repo", "123", "1", "token", http=http)
    assert len(jobs) == 101
    assert SUMMARY.run_attempt_failures(jobs) == ["job 'Linux' concluded failure"]
    assert pages[-1].request.full_url.endswith("page=2")


def test_settled_run_attempt_jobs_respects_shared_deadline_and_fails_closed():
    now = [100.0]
    sleeps = []

    def fake_monotonic():
        return now[0]

    def fake_sleep(seconds):
        sleeps.append(seconds)
        now[0] += seconds

    rt = runtime(
        monotonic=fake_monotonic,
        sleep=fake_sleep,
        list_attempt_jobs=lambda *_, runtime: [
            {"name": "Lint", "status": "in_progress", "conclusion": None}
        ],
    )
    # 25s total budget with 10s cleanup headroom -> 15s polling budget -> sleeps 10s + 5s then stops
    jobs = SUMMARY.settled_run_attempt_jobs(
        "owner/repo", "123", "1", "token", deadline=125.0, runtime=rt
    )
    assert sleeps == [10.0, 5.0]
    assert SUMMARY.run_attempt_failures(jobs) == [
        "job 'Lint' has not completed (in_progress)"
    ]


def test_cancel_grace_fits_forge_quick_budget(monkeypatch):
    assert SUMMARY.SUMMARY_DEADLINE_SECONDS <= 90.0
    assert SUMMARY.CANCEL_GRACE_SECONDS <= 30
    sleeps = []
    rt = runtime(
        force_cancel=lambda *_, runtime: None,
        monotonic=lambda: 100.0,
        sleep=sleeps.append,
    )
    assert SUMMARY.conclude_cancelled_attempt(deadline=118.0, runtime=rt) == 1
    assert sleeps == [8.0]


def _real_contract_adapter() -> dict:
    return json.loads((ROOT / "ci/summary-contract.json").read_text(encoding="utf-8"))


@pytest.mark.parametrize("event_name", ["pull_request", "merge_group"])
def test_path_scoped_non_rust_skip_applies_only_to_pr(event_name):
    contract = _real_contract_adapter()
    needs = {
        "ci-mode": {"result": "success", "outputs": {"run_build_linux_x64": "false"}},
        "path-selection": {"result": "success"},
        "lint": {"result": "success"},
        "python-tests": {"result": "success"},
        "build-linux-x64": {"result": "skipped"},
    }
    failures = SUMMARY.summary_failures(
        doc(contract),
        doc(full_contract()),
        doc(needs),
        mode="minimal",
        docs_only=False,
        event_name=event_name,
        author_permission="admin" if event_name == "pull_request" else "unknown",
        expected_sha=SHA,
        selected_sha=SHA,
        run_build_linux_x64=False,
    )
    if event_name == "merge_group":
        assert "build-linux-x64-mq: missing" in failures
        assert any("run_build_linux_x64=false" in f for f in failures)
    else:
        assert failures == []


@pytest.mark.parametrize("event_name", ["pull_request", "merge_group"])
def test_only_merge_group_requires_host_on_a_true_selector(event_name):
    contract = _real_contract_adapter()
    host_job = (
        "build-linux-x64-mq" if event_name == "merge_group" else "build-linux-x64"
    )
    needs = {
        "ci-mode": {"result": "success", "outputs": {"run_build_linux_x64": "true"}},
        "path-selection": {"result": "success"},
        "lint": {"result": "success"},
        "python-tests": {"result": "success"},
        host_job: {"result": "skipped"},
    }
    failures = SUMMARY.summary_failures(
        doc(contract),
        doc(full_contract()),
        doc(needs),
        mode="minimal",
        docs_only=False,
        event_name=event_name,
        author_permission="admin" if event_name == "pull_request" else "unknown",
        expected_sha=SHA,
        selected_sha=SHA,
        run_build_linux_x64=True,
    )
    if event_name == "merge_group":
        assert "build-linux-x64-mq: skipped" in failures
    else:
        assert failures == []


@pytest.mark.parametrize("bad_state", ["failure", "cancelled", "abandoned"])
def test_failed_or_cancelled_build_linux_x64_fails_even_when_waived(bad_state):
    contract = _real_contract_adapter()
    needs = {
        "ci-mode": {"result": "success", "outputs": {"run_build_linux_x64": "false"}},
        "path-selection": {"result": "success"},
        "lint": {"result": "success"},
        "python-tests": {"result": "success"},
        "build-linux-x64": {"result": bad_state},
    }
    failures = SUMMARY.summary_failures(
        doc(contract),
        doc(full_contract()),
        doc(needs),
        mode="minimal",
        docs_only=False,
        event_name="merge_group",
        author_permission="unknown",
        expected_sha=SHA,
        selected_sha=SHA,
        run_build_linux_x64=False,
    )
    assert f"build-linux-x64: {bad_state}" in failures


@pytest.mark.parametrize(
    ("event_name", "mode"),
    [
        ("push", "test"),
        ("schedule", "full"),
        ("workflow_dispatch", "full"),
        ("pull_request", "full"),
        ("pull_request", "test"),
    ],
)
def test_only_release_fails_on_skipped_build_linux_x64(event_name, mode):
    contract = _real_contract_adapter()
    needs = {
        job: {"result": "success"}
        for job in SUMMARY.required_jobs(
            doc(contract), doc(full_contract()), mode, False
        )
    }
    needs["build-linux-x64"] = {"result": "skipped"}
    failures = SUMMARY.summary_failures(
        doc(contract),
        doc(full_contract()),
        doc(needs),
        mode=mode,
        docs_only=False,
        event_name=event_name,
        author_permission="admin",
        expected_sha=SHA,
        selected_sha=SHA,
        run_build_linux_x64=False,
    )
    if event_name in {"schedule", "workflow_dispatch"}:
        assert "build-linux-x64: skipped" in failures
    else:
        assert failures == []


@pytest.mark.parametrize("run_build_output, expected_exit", [("false", 1), ("true", 0)])
def test_cli_merge_group_reads_run_build_linux_x64_from_needs(
    tmp_path, monkeypatch, run_build_output, expected_exit
):
    report_path, argv, rt = cli_environment(
        tmp_path,
        monkeypatch,
        list_attempt_jobs=lambda *_, runtime: [
            _job("CI mode", "success"),
            _job("CI path selection", "success"),
            _job("Lint", "success"),
            _job("Python tests", "success"),
            _job("Linux x64", "skipped"),
            _job("Linux x64 (merge queue)", "success"),
        ],
    )
    adapter_path = tmp_path / "adapter.json"
    adapter_path.write_text(json.dumps(_real_contract_adapter()), encoding="utf-8")
    needs = {
        "ci-mode": {
            "result": "success",
            "outputs": {"run_build_linux_x64": run_build_output},
        },
        "path-selection": {"result": "success"},
        "lint": {"result": "success"},
        "python-tests": {"result": "success"},
        "build-linux-x64": {"result": "skipped"},
        "build-linux-x64-mq": {"result": "success"},
    }
    monkeypatch.setenv("CI_NEEDS_JSON", json.dumps(needs))
    monkeypatch.setenv("CI_MODE", "minimal")
    monkeypatch.setenv("DOCS_ONLY", "false")
    monkeypatch.setenv("GITHUB_EVENT_NAME", "merge_group")
    monkeypatch.setenv("SELECTED_SHA", SHA)
    assert SUMMARY.main(argv, runtime=rt) == expected_exit
    report = json.loads(report_path.read_text(encoding="utf-8"))
    assert report["expected_build_linux_x64"] == "success"
    assert report["success"] is (expected_exit == 0)


# ---------------------------------------------------------------------------
# soldr#5446, #5447, #5448 regression suite
# ---------------------------------------------------------------------------


def _setup_real_cli(
    tmp_path: Path,
    monkeypatch: pytest.MonkeyPatch,
    *,
    needs: dict,
    attempt_jobs: list[dict],
    event_name: str = "pull_request",
    mode: str = "minimal",
    docs_only: bool = False,
    skip_lint: bool = False,
    trusted: bool = False,
    author_permission: str = "admin",
    pr_number: int = 5433,
    run_id: str = "52014307171",
    attempt: str = "1",
    token: str = "ghs_test_secret_token_9999",
):
    adapter_path = tmp_path / "adapter.json"
    manifest_path = tmp_path / "full.json"
    report_path = tmp_path / "summary.json"
    step_summary_path = tmp_path / "step-summary.md"
    event_path = tmp_path / "event.json"
    adapter_path.write_text(json.dumps(_real_contract_adapter()), encoding="utf-8")
    manifest_path.write_text(
        (ROOT / "ci/canonical-targets.json").read_text(encoding="utf-8"),
        encoding="utf-8",
    )
    pr_event = {
        "number": pr_number,
        "pull_request": {
            "user": {"login": "zackees"},
            "head": {"sha": SHA},
            "labels": [],
        },
    }
    event_path.write_text(json.dumps(pr_event), encoding="utf-8")
    for key, value in {
        "CI_NEEDS_JSON": json.dumps(needs),
        "CI_MODE": mode,
        "DOCS_ONLY": "true" if docs_only else "false",
        "CI_SKIP_LINT": "true" if skip_lint else "false",
        "CI_TRUSTED": "true" if trusted else "false",
        "AUTHOR_PERMISSION": author_permission,
        "GITHUB_EVENT_NAME": event_name,
        "GITHUB_EVENT_PATH": str(event_path),
        "GITHUB_REPOSITORY": "forge-ci/soldr",
        "GITHUB_RUN_ID": run_id,
        "GITHUB_RUN_ATTEMPT": attempt,
        "GITHUB_SERVER_URL": "https://github.com",
        "GITHUB_TOKEN": token,
        "GITHUB_STEP_SUMMARY": str(step_summary_path),
        "EXPECTED_SHA": SHA,
        "SELECTED_SHA": SHA,
    }.items():
        monkeypatch.setenv(key, value)
    monkeypatch.delenv("CI_ATTEMPT_CANCELLED", raising=False)
    argv = [
        "--adapter",
        str(adapter_path),
        "--full-contract",
        str(manifest_path),
        "--report",
        str(report_path),
    ]
    rt = runtime(
        list_attempt_jobs=lambda *_, runtime: attempt_jobs,
        lookup_pull_request=lambda *_, timeout=20.0: pr_event,
        lookup_permission=lambda *_, timeout=20.0: author_permission,
        force_cancel=_must_not_cancel,
        lookup_replacement=_must_not_look_up_replacement,
    )
    return report_path, step_summary_path, argv, rt


def test_5433_skipped_linux_after_attested_lint_skip_emits_causal_diagnosis(
    tmp_path: Path, monkeypatch: pytest.MonkeyPatch, capsys: pytest.CaptureFixture[str]
) -> None:
    """soldr#5446 / #5433 / #5560: verify causal skipped-ancestor diagnosis for
    historical #5433 AND live CLI diagnosis when build-linux-x64-mq is skipped
    on an attested minimal PR."""
    gate_url = (
        "https://github.com/forge-ci/soldr/actions/runs/52014307171/job/160824272482"
    )
    consumer_url = (
        "https://github.com/forge-ci/soldr/actions/runs/52014307171/job/160824373135"
    )
    legacy_needs = {
        "ci-mode": {
            "result": "success",
            "outputs": {
                "mode": "minimal",
                "docs_only": "false",
                "effective_docs_only": "false",
                "skip_lint": "true",
                "run_build_linux_x64": "true",
                "expected_lint_result": "skipped",
            },
        },
        "lint": {"result": "skipped"},
        "lint-docs": {"result": "success"},
        "python-tests": {"result": "success"},
        "gate-build-linux-x64": {
            "result": "success",
            "outputs": {"allow_build_linux_x64": "true"},
        },
        "build-linux-x64": {"result": "skipped"},
    }
    legacy_attempt_jobs = [
        {
            "name": "CI mode",
            "id": 160824000001,
            "status": "completed",
            "conclusion": "success",
        },
        {
            "name": "Lint",
            "id": 160824000002,
            "status": "completed",
            "conclusion": "skipped",
        },
        {
            "name": "Lint (docs no-op)",
            "id": 160824000003,
            "status": "completed",
            "conclusion": "success",
        },
        {
            "name": "Python tests",
            "id": 160824000004,
            "status": "completed",
            "conclusion": "success",
        },
        {
            "name": "Gate Linux x64",
            "id": 160824272482,
            "html_url": gate_url,
            "status": "completed",
            "conclusion": "success",
        },
        {
            "name": "Linux x64",
            "id": 160824373135,
            "html_url": consumer_url,
            "status": "completed",
            "conclusion": "skipped",
            "runner_id": 0,
            "runner_name": "",
            "steps": [],
        },
    ]
    run_ctx = SUMMARY.ci_summary_diagnostics.RunContext(
        repository="forge-ci/soldr", run_id="52014307171", run_attempt="1"
    )
    candidate = SUMMARY.ci_summary_diagnostics.CandidateIdentity(
        kind=SUMMARY.ci_summary_diagnostics.CandidateKind.PR_HEAD,
        expected_sha=SHA,
        selected_sha=SHA,
        pr_number=5433,
    )
    legacy_diag = SUMMARY.ci_summary_diagnostics.diagnose_required_job(
        job_id="build-linux-x64",
        needs=legacy_needs,
        attempt_jobs=legacy_attempt_jobs,
        run_ctx=run_ctx,
        candidate=candidate,
        mode_label="minimal",
        skip_lint=True,
    )
    assert legacy_diag is not None
    legacy_line = legacy_diag.format_error_line()
    for expected_fragment in (
        "Required Linux x64 validation never started",
        "Gate Linux x64 allowed it",
        "Lint was intentionally skipped",
        "No runner was assigned because the job was skipped, not queued",
        "lost its explicit status guard",
        "test rerun will not fix a skipped job",
        gate_url,
        consumer_url,
    ):
        assert expected_fragment in legacy_line, expected_fragment
    assert (
        SUMMARY.ci_summary_diagnostics.skip_cause_wire(legacy_diag.cause)
        == "skipped_ancestor_guard"
    )
    assert legacy_diag.runner_assigned is False

    # Historical selector flags cannot revive a product build on a PR.
    mq_url = (
        "https://github.com/forge-ci/soldr/actions/runs/52014307171/job/160824373999"
    )
    needs = {
        "ci-mode": {
            "result": "success",
            "outputs": {
                "mode": "minimal",
                "docs_only": "false",
                "effective_docs_only": "false",
                "skip_lint": "true",
                "run_build_linux_x64": "true",
                "run_build_linux_x64_serial": "false",
                "run_build_linux_x64_mq": "false",
                "expected_lint_result": "never",
            },
        },
        "lint": {"result": "skipped"},
        "lint-docs": {"result": "success"},
        "python-tests": {"result": "success"},
        "build-linux-x64": {"result": "skipped"},
        "build-linux-x64-mq": {"result": "skipped"},
    }
    attempt_jobs = [
        _job("CI mode", "success"),
        _job("Lint", "skipped"),
        _job("Lint (docs no-op)", "success"),
        _job("Python tests", "success"),
        _job("Linux x64", "skipped"),
        {
            "name": "Linux x64 (merge queue)",
            "id": 160824373999,
            "html_url": mq_url,
            "status": "completed",
            "conclusion": "skipped",
            "runner_id": 0,
            "runner_name": "",
            "steps": [],
        },
    ]
    report_path, step_summary_path, argv, rt = _setup_real_cli(
        tmp_path,
        monkeypatch,
        needs=needs,
        attempt_jobs=attempt_jobs,
        skip_lint=True,
        trusted=True,
    )
    # Skipped jobs never ran; log fetcher must never be called for them.
    rt = replace(
        rt,
        fetch_log=lambda *_args, timeout=0.0: pytest.fail(
            "must not fetch logs for a skipped job"
        ),
    )

    assert SUMMARY.main(argv, runtime=rt) == 0
    report = json.loads(report_path.read_text(encoding="utf-8"))
    assert report["success"] is True
    assert report["candidate_kind"] == "pr_head"
    assert "PR #5433 head" in report["candidate_label"]
    assert report["failures"] == []
    assert "build-linux-x64-mq" not in report["required_jobs"]
    assert not step_summary_path.exists()
    assert "never started" not in capsys.readouterr().out


@pytest.mark.parametrize(
    ("scenario", "needs_overrides", "api_linux", "expected_cause", "expected_fragment"),
    [
        (
            "denied-gate",
            {
                "gate-build-linux-x64": {
                    "result": "success",
                    "outputs": {"allow_build_linux_x64": "false"},
                },
                "lint": {"result": "success"},
            },
            {
                "status": "completed",
                "conclusion": "skipped",
                "runner_id": 0,
                "steps": [],
            },
            "gate_denied",
            "allow_build_linux_x64=false",
        ),
        (
            "failed-route",
            {"route": {"result": "failure"}, "lint": {"result": "skipped"}},
            {
                "status": "completed",
                "conclusion": "skipped",
                "runner_id": 0,
                "steps": [],
            },
            "upstream_failed",
            "upstream prerequisite(s) failed (route=failure)",
        ),
        (
            "missing-output",
            {
                "ci-mode": {
                    "result": "success",
                    "outputs": {"mode": "minimal", "run_build_linux_x64": "true"},
                },
                "lint": {"result": "success"},
            },
            {
                "status": "completed",
                "conclusion": "skipped",
                "runner_id": 0,
                "steps": [],
            },
            "missing_planner_output",
            "expected_lint_result",
        ),
        (
            "cancelled-upstream",
            {"lint": {"result": "cancelled"}},
            {
                "status": "completed",
                "conclusion": "skipped",
                "runner_id": 0,
                "steps": [],
            },
            "upstream_cancelled",
            "upstream prerequisite(s) were cancelled (lint=cancelled)",
        ),
        (
            "queued-not-skipped",
            {"lint": {"result": "success"}},
            {"status": "queued", "conclusion": None, "runner_id": 0, "steps": []},
            "queued_or_in_progress",
            "status=queued",
        ),
        (
            "direct-skipped-lint-no-gate",
            {
                "ci-mode": {
                    "result": "success",
                    "outputs": {
                        "mode": "minimal",
                        "run_build_linux_x64": "true",
                        "expected_lint_result": "skipped",
                    },
                },
                "lint": {"result": "skipped"},
            },
            {
                "status": "completed",
                "conclusion": "skipped",
                "runner_id": 0,
                "steps": [],
            },
            "skipped_ancestor_guard",
            "Lint was intentionally skipped",
        ),
    ],
)
def test_required_skip_diagnoses_all_causal_branches(
    scenario: str,
    needs_overrides: dict,
    api_linux: dict,
    expected_cause: str,
    expected_fragment: str,
) -> None:
    """soldr#5446: classify denied gate, failed route, missing output, cancelled, queued, skipped-lint."""
    needs = {
        "ci-mode": {
            "result": "success",
            "outputs": {
                "mode": "minimal",
                "run_build_linux_x64": "true",
                "expected_lint_result": "success",
            },
        },
        "build-linux-x64": {"result": "skipped"},
        **needs_overrides,
    }
    attempt_jobs = [
        {"name": "Linux x64", "id": 999, **api_linux},
    ]
    run_ctx = SUMMARY.ci_summary_diagnostics.RunContext(
        repository="forge-ci/soldr", run_id="100", run_attempt="1"
    )
    candidate = SUMMARY.ci_summary_diagnostics.CandidateIdentity(
        kind=SUMMARY.ci_summary_diagnostics.CandidateKind.PR_HEAD,
        expected_sha=SHA,
        selected_sha=SHA,
        pr_number=5433,
    )
    diag = SUMMARY.ci_summary_diagnostics.diagnose_required_job(
        job_id="build-linux-x64",
        needs=needs,
        attempt_jobs=attempt_jobs,
        run_ctx=run_ctx,
        candidate=candidate,
        mode_label="minimal",
        skip_lint=(scenario == "direct-skipped-lint-no-gate"),
    )
    assert diag is not None, scenario
    assert (
        SUMMARY.ci_summary_diagnostics.skip_cause_wire(diag.cause) == expected_cause
    ), scenario
    assert expected_fragment in diag.format_error_line(), diag.format_error_line()


@pytest.mark.parametrize("event_name", ["pull_request", "merge_group"])
def test_pr_and_merge_group_skipped_lint_and_docs_skip_pass_cleanly(
    tmp_path: Path, monkeypatch: pytest.MonkeyPatch, event_name: str
) -> None:
    """Docs and lint attestations do not waive either merge queue test job."""
    mq_result = "success" if event_name == "merge_group" else "skipped"
    mq_flag = "true" if event_name == "merge_group" else "false"
    needs = {
        "ci-mode": {
            "result": "success",
            "outputs": {
                "mode": "minimal",
                "docs_only": "false",
                "skip_lint": "true",
                "run_build_linux_x64": mq_flag,
                "run_build_linux_x64_serial": "false",
                "run_build_linux_x64_mq": mq_flag,
                "expected_lint_result": "never",
            },
        },
        "lint": {"result": "skipped"},
        "lint-docs": {"result": "success"},
        "python-tests": {"result": "success"},
        "build-linux-x64": {"result": "skipped"},
        "build-linux-x64-mq": {"result": mq_result},
    }
    attempt_jobs = [
        _job("CI mode", "success"),
        _job("Lint", "skipped"),
        _job("Lint (docs no-op)", "success"),
        _job("Python tests", "success"),
        _job("Linux x64", "skipped"),
        _job("Linux x64 (merge queue)", mq_result),
    ]
    report_path, _, argv, rt = _setup_real_cli(
        tmp_path,
        monkeypatch,
        needs=needs,
        attempt_jobs=attempt_jobs,
        event_name=event_name,
        skip_lint=True,
        trusted=True,
        author_permission="admin" if event_name == "pull_request" else "unknown",
    )
    assert SUMMARY.main(argv, runtime=rt) == 0
    report = json.loads(report_path.read_text(encoding="utf-8"))
    assert report["success"] is True
    assert report["candidate_kind"] == (
        "merge_group_tree" if event_name == "merge_group" else "pr_head"
    )
    assert "python-tests" in report["required_jobs"]
    if event_name == "merge_group":
        assert report["outcomes"]["python-tests"] == "success"

    # Legitimate docs-only skip on minimal PR / merge_group also passes.
    docs_needs = {
        "ci-mode": {
            "result": "success",
            "outputs": {
                "mode": "minimal",
                "docs_only": "true",
                "run_build_linux_x64": mq_flag,
            },
        },
        "lint": {"result": "skipped"},
        "lint-docs": {"result": "success"},
        "python-tests": {"result": "success"},
        "build-linux-x64": {"result": "skipped"},
        "build-linux-x64-mq": {"result": mq_result},
    }
    report_path, _, argv, rt = _setup_real_cli(
        tmp_path,
        monkeypatch,
        needs=docs_needs,
        attempt_jobs=[
            _job("CI mode", "success"),
            _job("Lint (docs no-op)", "success"),
            _job("Python tests", "success"),
            _job("Linux x64", "skipped"),
            _job("Linux x64 (merge queue)", mq_result),
        ],
        event_name=event_name,
        docs_only=True,
        author_permission="admin" if event_name == "pull_request" else "unknown",
    )
    assert SUMMARY.main(argv, runtime=rt) == 0
    docs_report = json.loads(report_path.read_text(encoding="utf-8"))
    assert docs_report["success"] is True
    assert docs_report["expected_build_linux_x64"] == mq_result


def test_python_tests_missing_and_failed_match_human_and_json_reports(
    tmp_path: Path, monkeypatch: pytest.MonkeyPatch, capsys: pytest.CaptureFixture[str]
) -> None:
    """soldr#5447: python-tests is modeled independently of needs presence and shared across validation/report."""
    base_needs = {
        "ci-mode": {"result": "success", "outputs": {"run_build_linux_x64": "true"}},
        "lint": {"result": "success"},
        "build-linux-x64": {"result": "success"},
    }
    # 1. Remove python-tests from otherwise green needs -> fails with wiring suggestion.
    report_path, step_path, argv, rt = _setup_real_cli(
        tmp_path,
        monkeypatch,
        needs=base_needs,
        attempt_jobs=[
            _job("CI mode", "success"),
            _job("Lint", "success"),
            _job("Linux x64", "success"),
            _job("Python tests", "success"),
        ],
    )
    assert SUMMARY.main(argv, runtime=rt) == 1
    out_missing = capsys.readouterr().out
    report_missing = json.loads(report_path.read_text(encoding="utf-8"))
    step_missing = step_path.read_text(encoding="utf-8")

    assert "python-tests" in report_missing["required_jobs"]
    assert report_missing["outcomes"]["python-tests"] == "missing"
    assert any("jobs.ci-summary.needs" in f for f in report_missing["failures"])
    assert "python-tests: missing" in out_missing
    assert "jobs.ci-summary.needs" in out_missing
    assert "jobs.ci-summary.needs" in step_missing

    # 2. Inject a failed python-tests entry -> appears in BOTH human output and JSON outcomes.
    step_path.unlink()
    failed_needs = {**base_needs, "python-tests": {"result": "failure"}}
    report_path, step_path, argv, rt = _setup_real_cli(
        tmp_path,
        monkeypatch,
        needs=failed_needs,
        attempt_jobs=[
            _job("CI mode", "success"),
            _job("Lint", "success"),
            _job("Linux x64", "success"),
            {
                "name": "Python tests",
                "id": 4242,
                "status": "completed",
                "conclusion": "failure",
                "steps": [{"name": "Run Python suites", "conclusion": "failure"}],
            },
        ],
    )
    rt = replace(
        rt,
        fetch_log=lambda *_args, timeout=0.0: (
            "##[error]pytest failed in test_ci_summary.py\n"
        ),
    )
    assert SUMMARY.main(argv, runtime=rt) == 1
    out_failed = capsys.readouterr().out
    report_failed = json.loads(report_path.read_text(encoding="utf-8"))
    assert "python-tests" in report_failed["required_jobs"]
    assert report_failed["outcomes"]["python-tests"] == "failure"
    assert any("python-tests: failure" in f for f in report_failed["failures"])
    assert "python-tests: failure" in out_failed


def test_divergent_5433_planner_docs_shortcut_on_test_tier_is_reported(
    tmp_path: Path, monkeypatch: pytest.MonkeyPatch, capsys: pytest.CaptureFixture[str]
) -> None:
    """soldr#5447: report exact tier, docs decision, and expected job set when planner diverges."""
    needs = {
        "ci-mode": {
            "result": "success",
            "outputs": {
                "mode": "test",
                "docs_only": "true",
                "run_build_linux_x64": "false",
                "expected_lint_result": "never",
            },
        },
        "lint": {"result": "skipped"},
        "lint-docs": {"result": "success"},
        "python-tests": {"result": "success"},
        "build-linux-x64": {"result": "skipped"},
        "e2e-linux-x64": {"result": "skipped"},
        "e2e-cross-bootstrap-soldr": {"result": "skipped"},
        "e2e-macos-arm64-build": {"result": "skipped"},
    }
    report_path, step_path, argv, rt = _setup_real_cli(
        tmp_path,
        monkeypatch,
        needs=needs,
        attempt_jobs=[_job("CI mode", "success"), _job("Python tests", "success")],
        mode="test",
        docs_only=True,
    )
    assert SUMMARY.main(argv, runtime=rt) == 1
    out = capsys.readouterr().out
    report = json.loads(report_path.read_text(encoding="utf-8"))
    step_md = step_path.read_text(encoding="utf-8")

    assert any(
        "planner/contract divergence" in f
        and "test tier" in f
        and "docs_only=true" in f
        and "python-tests" in f
        and "e2e-linux-x64" not in f
        for f in report["failures"]
    )
    assert "planner/contract divergence" in out
    assert "Planner / contract divergences" in step_md


def test_bootstrap_failure_with_sentinel_cancellation_retains_first_cause_and_report(
    tmp_path: Path, monkeypatch: pytest.MonkeyPatch, capsys: pytest.CaptureFixture[str]
) -> None:
    """soldr#5448: settle stale snapshot, retain first cause, write JSON report, do not blame cancelled siblings."""
    now = [1000.0]
    sleeps: list[float] = []

    def fake_monotonic() -> float:
        return now[0]

    def fake_sleep(seconds: float) -> None:
        sleeps.append(seconds)
        now[0] += seconds

    needs = {
        "ci-mode": {"result": "success", "outputs": {"run_build_linux_x64": "true"}},
        "lint": {"result": "success"},
        "python-tests": {"result": "success"},
        "build-linux-x64": {"result": "success"},
        "e2e-cross-bootstrap-soldr": {"result": "failure"},
        "e2e-linux-x64": {"result": "cancelled"},
        "e2e-macos-arm64-build": {"result": "cancelled"},
    }
    bootstrap_url = (
        "https://github.com/forge-ci/soldr/actions/runs/52014307171/job/9001"
    )
    snapshots = iter(
        [
            [
                {
                    "name": "bootstrap soldr for darwin/msvc cross-builds",
                    "id": 9001,
                    "status": "in_progress",
                    "conclusion": None,
                }
            ],
            [
                {
                    "name": "bootstrap soldr for darwin/msvc cross-builds",
                    "id": 9001,
                    "html_url": bootstrap_url,
                    "status": "completed",
                    "conclusion": "failure",
                    "started_at": "2026-12-27T00:00:00Z",
                    "completed_at": "2026-12-27T00:05:00Z",
                    "steps": [
                        {"name": "Build bootstrap soldr", "conclusion": "failure"}
                    ],
                },
                {
                    "name": "Cancel run (bootstrap soldr failed)",
                    "id": 9002,
                    "status": "completed",
                    "conclusion": "success",
                    "completed_at": "2026-12-27T00:05:02Z",
                },
                {
                    "name": "build",
                    "id": 9003,
                    "status": "completed",
                    "conclusion": "cancelled",
                    "completed_at": "2026-12-27T00:05:05Z",
                },
                {
                    "name": "cross-build aarch64-apple-darwin (linux host)",
                    "id": 9004,
                    "status": "completed",
                    "conclusion": "cancelled",
                    "completed_at": "2026-12-27T00:05:06Z",
                },
            ],
        ]
    )
    report_path, step_path, argv, rt = _setup_real_cli(
        tmp_path,
        monkeypatch,
        needs=needs,
        attempt_jobs=[],
        mode="test",
    )
    monkeypatch.setenv("CI_ATTEMPT_CANCELLED", "true")
    rt = replace(
        rt,
        monotonic=fake_monotonic,
        sleep=fake_sleep,
        list_attempt_jobs=lambda *_, runtime: next(snapshots),
        force_cancel=lambda *_, runtime: pytest.fail("must not cancel failed run"),
        fetch_log=lambda *_args,
        timeout=0.0: "error[E0425]: cannot find value `missing_sym` in this scope\n",
    )

    assert SUMMARY.main(argv, runtime=rt) == 1
    assert sleeps == [10.0]
    out = capsys.readouterr().out
    assert report_path.exists()
    report = json.loads(report_path.read_text(encoding="utf-8"))
    step_md = step_path.read_text(encoding="utf-8")

    assert report["success"] is False
    assert (
        report["first_cause"]["job"] == "bootstrap soldr for darwin/msvc cross-builds"
    )
    assert report["first_cause"]["step"] == "Build bootstrap soldr"
    assert report["first_cause"]["url"] == bootstrap_url
    assert set(report["cancelled_siblings"]) == {
        "build",
        "cross-build aarch64-apple-darwin (linux host)",
    }
    assert not any("concluded cancelled" in f for f in report["failures"])
    assert any("E0425" in f and bootstrap_url in f for f in report["failures"])
    assert "not root causes" in out
    assert "bootstrap soldr for darwin/msvc cross-builds" in step_md


def test_pure_supersession_links_replacement_run_and_concludes_cancelled(
    tmp_path: Path, monkeypatch: pytest.MonkeyPatch, capsys: pytest.CaptureFixture[str]
) -> None:
    """soldr#5448: pure supersession preserves honest cancellation and links replacement run."""
    report_path, _, argv, rt = _setup_real_cli(
        tmp_path,
        monkeypatch,
        needs={"ci-mode": {"result": "cancelled", "outputs": {}}},
        attempt_jobs=[_job("CI mode", "cancelled"), _job("Lint", "cancelled")],
        run_id="5000",
        attempt="1",
    )
    monkeypatch.setenv("CI_MODE", "")
    monkeypatch.setenv("CI_ATTEMPT_CANCELLED", "true")
    replacement_url = "https://github.com/forge-ci/soldr/actions/runs/5009"
    cancel_calls: list[tuple] = []
    rt = replace(
        rt,
        lookup_replacement=partial(_replacement, replacement_url),
        force_cancel=lambda *args, runtime: cancel_calls.append(args),
        cancel_grace_seconds=0.0,
    )

    SUMMARY.main(argv, runtime=rt)
    out = capsys.readouterr().out
    assert cancel_calls
    assert not report_path.exists()
    assert replacement_url in out
    assert "https://github.com/forge-ci/soldr/actions/runs/5000/attempts/1" in out


def test_diagnostics_redact_secrets_from_errors_and_reports(
    tmp_path: Path, monkeypatch: pytest.MonkeyPatch, capsys: pytest.CaptureFixture[str]
) -> None:
    """soldr#5448: never leak bearer tokens or GITHUB_TOKEN into annotations, summary, or JSON."""
    secret = "ghs_SuperSecretTokenValue1234567890"
    needs = {
        "ci-mode": {"result": "success", "outputs": {"run_build_linux_x64": "true"}},
        "lint": {"result": "success"},
        "python-tests": {"result": "success"},
        "build-linux-x64": {"result": "success"},
    }
    report_path, step_path, argv, rt = _setup_real_cli(
        tmp_path,
        monkeypatch,
        needs=needs,
        attempt_jobs=[],
        event_name="merge_group",
        author_permission="unknown",
        token=secret,
    )

    def leak_error(*_args: str, runtime: SUMMARY.SummaryRuntime) -> list[object]:
        raise OSError(f"HTTP 403 Bearer {secret} denied for token {secret}")

    rt = replace(rt, list_attempt_jobs=leak_error)
    assert SUMMARY.main(argv, runtime=rt) == 1
    out = capsys.readouterr().out
    report_text = report_path.read_text(encoding="utf-8")
    assert secret not in out
    assert secret not in report_text
    assert "[REDACTED]" in report_text
    if step_path.exists():
        assert secret not in step_path.read_text(encoding="utf-8")


def test_ci_summary_diagnostics_display_names_and_prereqs_sync_with_ci_yml() -> None:
    """RED -> GREEN (#5565): every required job in contracts has synced display name and prereqs."""
    ci_workflow = yaml.safe_load(
        (ROOT / ".github" / "workflows" / "ci.yml").read_text(encoding="utf-8")
    )
    ci_jobs = ci_workflow["jobs"]
    summary_contract = json.loads(
        (ROOT / "ci" / "summary-contract.json").read_text(encoding="utf-8")
    )
    canonical_targets = json.loads(
        (ROOT / "ci" / "canonical-targets.json").read_text(encoding="utf-8")
    )

    required_ids: set[str] = set()
    for key in ("always_jobs", "minimal_jobs", "docs_jobs", "test_jobs"):
        required_ids.update(summary_contract.get(key, []))
    required_ids.update(SUMMARY.ci_full_coverage.EXTRA_REQUIRED)
    required_ids.add("full-coverage")
    for target in canonical_targets["targets"]:
        ci_cfg = target["ci"]
        required_ids.add(ci_cfg["build_job"])
        if ci_cfg.get("run_job"):
            required_ids.add(ci_cfg["run_job"])

    diag = SUMMARY.ci_summary_diagnostics
    display_names = diag._JOB_DISPLAY_NAMES
    prereqs = diag._JOB_PREREQUISITES

    for job_id in sorted(required_ids):
        assert job_id in ci_jobs, f"{job_id} missing from ci.yml"
        job_enum = diag.parse_ci_job_id(job_id)
        assert isinstance(job_enum, diag.CiJobId), (
            f"{job_id!r} missing from ci_summary_diagnostics.CiJobId"
        )
        expected_display = ci_jobs[job_id].get("name") or job_id
        assert display_names.get(job_enum) == expected_display, (
            f"_JOB_DISPLAY_NAMES[{job_enum!r}] = {display_names.get(job_enum)!r}, "
            f"expected {expected_display!r} from ci.yml"
        )
        assert job_enum in prereqs, f"{job_enum!r} missing from _JOB_PREREQUISITES"
        if job_id != "full-coverage":
            raw_needs = ci_jobs[job_id].get("needs", [])
            ci_needs = [raw_needs] if isinstance(raw_needs, str) else list(raw_needs)
            prereq_wires = {diag.ci_job_wire(p) for p in prereqs[job_enum]}
            missing_needs = set(ci_needs) - prereq_wires
            assert not missing_needs, (
                f"_JOB_PREREQUISITES[{job_enum!r}] missing ci.yml needs: {missing_needs}"
            )


def test_ci_summary_diagnostics_matches_cross_build_target_run_and_matrix_jobs() -> (
    None
):
    """RED -> GREEN (#5565): attempt-job resolution works for cross-build, target-run, and matrix jobs."""
    run_ctx = SUMMARY.ci_summary_diagnostics.RunContext(
        repository="forge-ci/soldr",
        run_id="777",
        run_attempt="1",
    )
    attempt_jobs = [
        {
            "name": "cross-build aarch64-apple-darwin (linux host)",
            "id": 101,
            "status": "in_progress",
            "conclusion": None,
            "html_url": "https://github.com/forge-ci/soldr/actions/runs/777/job/101",
        },
        {
            "name": "target-run x86_64-pc-windows-msvc / Run target",
            "id": 102,
            "status": "completed",
            "conclusion": "success",
            "html_url": "https://github.com/forge-ci/soldr/actions/runs/777/job/102",
        },
        {
            "name": "soldr wheel --target x86_64-pc-windows-msvc (tag vs bytes)",
            "id": 103,
            "status": "queued",
            "conclusion": None,
            "html_url": "https://github.com/forge-ci/soldr/actions/runs/777/job/103",
        },
        {
            "name": "pep517-daemon-smoke (ubuntu-24.04)",
            "id": 104,
            "status": "completed",
            "conclusion": "success",
            "html_url": "https://github.com/forge-ci/soldr/actions/runs/777/job/104",
        },
        {
            "name": "Setup soldr action smoke / Smoke",
            "id": 105,
            "status": "completed",
            "conclusion": "success",
            "html_url": "https://github.com/forge-ci/soldr/actions/runs/777/job/105",
        },
        {
            "name": "Lint (docs no-op)",
            "id": 106,
            "status": "completed",
            "conclusion": "success",
            "html_url": "https://github.com/forge-ci/soldr/actions/runs/777/job/106",
        },
        {
            "name": "Linux x64 (merge queue)",
            "id": 107,
            "status": "completed",
            "conclusion": "success",
            "html_url": "https://github.com/forge-ci/soldr/actions/runs/777/job/107",
        },
    ]

    resolve_url = SUMMARY.ci_summary_diagnostics.resolve_job_url
    assert (
        resolve_url("e2e-macos-arm64-build", attempt_jobs, run_ctx)
        == "https://github.com/forge-ci/soldr/actions/runs/777/job/101"
    )
    assert (
        resolve_url("e2e-windows-x64", attempt_jobs, run_ctx)
        == "https://github.com/forge-ci/soldr/actions/runs/777/job/102"
    )
    assert (
        resolve_url("wheel-cross-verify", attempt_jobs, run_ctx)
        == "https://github.com/forge-ci/soldr/actions/runs/777/job/103"
    )
    assert (
        resolve_url("pep517-daemon-smoke", attempt_jobs, run_ctx)
        == "https://github.com/forge-ci/soldr/actions/runs/777/job/104"
    )
    assert (
        resolve_url("setup-soldr-action", attempt_jobs, run_ctx)
        == "https://github.com/forge-ci/soldr/actions/runs/777/job/105"
    )
    # Must NOT collide with parenthesized sibling names.
    assert resolve_url("lint", attempt_jobs, run_ctx) == ""
    assert resolve_url("build-linux-x64", attempt_jobs, run_ctx) == ""

    # Missing-from-needs diagnosis for an in-progress cross-build must report
    # QUEUED_OR_IN_PROGRESS with its Consumer URL instead of "not found".
    diag = SUMMARY.ci_summary_diagnostics.diagnose_required_job(
        job_id="e2e-macos-arm64-build",
        needs={"ci-mode": {"result": "success", "outputs": {}}},
        attempt_jobs=attempt_jobs,
        run_ctx=run_ctx,
        candidate=SUMMARY.ci_summary_diagnostics.CandidateIdentity(
            kind=SUMMARY.ci_summary_diagnostics.CandidateKind.PR_HEAD,
            expected_sha=SHA,
            selected_sha=SHA,
        ),
        mode_label="test",
        skip_lint=False,
    )
    assert diag is not None
    assert diag.cause is SUMMARY.ci_summary_diagnostics.SkipCause.QUEUED_OR_IN_PROGRESS
    assert "not found in this run attempt" not in diag.summary
    assert any(
        link.label == "Consumer"
        and link.url == "https://github.com/forge-ci/soldr/actions/runs/777/job/101"
        for link in diag.links
    )


# ---------------------------------------------------------------------------
# ---------------------------------------------------------------------------
# soldr#5798 Item #11: Draft PR heavy-CI skip + ready_for_review trigger
# ---------------------------------------------------------------------------


def test_ci_yml_triggers_on_ready_for_review_and_respects_python_test_plan() -> None:
    workflow = yaml.safe_load(
        (ROOT / ".github" / "workflows" / "ci.yml").read_text(encoding="utf-8")
    )
    triggers = workflow.get("on", workflow[True])
    pr_types = triggers["pull_request"]["types"]
    assert "ready_for_review" in pr_types
    assert (
        workflow["jobs"]["python-tests"]["if"]
        == "${{ !fromJSON(needs.ci-mode.outputs.plan).skip_python_job }}"
    )


@pytest.mark.parametrize(
    ("mode", "author_permission"),
    [("minimal", "admin"), ("full", "read")],
)
def test_draft_pr_skip_produces_clean_ci_summary_when_live_pr_is_draft(
    tmp_path: Path,
    monkeypatch: pytest.MonkeyPatch,
    mode: str,
    author_permission: str,
) -> None:
    """Draft PR without opt-in label skips Linux x64 / Python tests / Lint and exits 0."""
    plan_json = json.dumps(
        {
            "draft_skip": True,
            "docs_only": False,
            "skip_lint": False,
            "skip_python_tests": True,
            "owner_unattested": False,
            "effective_docs_only": False,
            "run_build_linux_x64": False,
        }
    )
    needs = {
        "ci-mode": {
            "result": "success",
            "outputs": {"mode": mode, "plan": plan_json},
        },
        "lint": {"result": "skipped"},
        "lint-docs": {"result": "skipped"},
        "python-tests": {"result": "skipped"},
        "build-linux-x64": {"result": "skipped"},
        "build-linux-x64-mq": {"result": "skipped"},
    }
    attempt_jobs = [
        _job("CI mode", "success"),
        _job("Lint", "skipped"),
        _job("Lint (docs no-op)", "skipped"),
        _job("Python tests", "skipped"),
        _job("Linux x64", "skipped"),
        _job("Linux x64 (merge queue)", "skipped"),
    ]
    report_path, step_path, argv, rt = _setup_real_cli(
        tmp_path,
        monkeypatch,
        needs=needs,
        attempt_jobs=attempt_jobs,
        event_name="pull_request",
        mode=mode,
        author_permission=author_permission,
    )
    draft_event = {
        "number": 5807,
        "pull_request": {
            "draft": True,
            "user": {"login": "contributor"},
            "head": {"sha": SHA},
            "labels": [],
        },
    }
    rt = replace(rt, lookup_pull_request=lambda *_, timeout=20.0: draft_event)

    assert SUMMARY.main(argv, runtime=rt) == 0
    report = json.loads(report_path.read_text(encoding="utf-8"))
    assert report["success"] is True
    assert report["draft_skip"] is True
    assert report["required_jobs"] == ["ci-mode"]
    assert report["expected_build_linux_x64"] == "skipped"
    assert "Draft PR" in step_path.read_text(encoding="utf-8")


@pytest.mark.parametrize(
    ("live_draft", "live_labels"),
    [
        (False, []),
        (True, [{"name": "ci-test"}]),
        (True, [{"name": "ci-run-draft"}]),
    ],
)
def test_rerun_of_draft_skip_fails_closed_after_ready_or_opt_in_label(
    tmp_path: Path,
    monkeypatch: pytest.MonkeyPatch,
    live_draft: bool,
    live_labels: list[dict[str, str]],
) -> None:
    """A cached draft-skip run cannot satisfy a PR once ready_for_review or opted in."""
    plan_json = json.dumps(
        {
            "draft_skip": True,
            "docs_only": False,
            "skip_lint": False,
            "skip_python_tests": True,
            "owner_unattested": False,
            "effective_docs_only": False,
            "run_build_linux_x64": False,
        }
    )
    needs = {
        "ci-mode": {
            "result": "success",
            "outputs": {"mode": "minimal", "plan": plan_json},
        },
        "lint": {"result": "skipped"},
        "python-tests": {"result": "skipped"},
        "build-linux-x64": {"result": "skipped"},
        "build-linux-x64-mq": {"result": "skipped"},
    }
    attempt_jobs = [
        _job("CI mode", "success"),
        _job("Lint", "skipped"),
        _job("Python tests", "skipped"),
        _job("Linux x64", "skipped"),
        _job("Linux x64 (merge queue)", "skipped"),
    ]
    report_path, _, argv, rt = _setup_real_cli(
        tmp_path,
        monkeypatch,
        needs=needs,
        attempt_jobs=attempt_jobs,
        event_name="pull_request",
        mode="minimal",
        author_permission="admin",
    )
    live_event = {
        "number": 5807,
        "pull_request": {
            "draft": live_draft,
            "user": {"login": "zackees"},
            "head": {"sha": SHA},
            "labels": live_labels,
        },
    }
    rt = replace(rt, lookup_pull_request=lambda *_, timeout=20.0: live_event)

    assert SUMMARY.main(argv, runtime=rt) == 1
    report = json.loads(report_path.read_text(encoding="utf-8"))
    assert report["success"] is False
    assert any("draft-skip" in f for f in report["failures"]), report["failures"]


def test_draft_pr_with_opt_in_or_ready_pr_requires_validation() -> None:
    """Draft PR opted in (draft_skip=False) or Ready PR still requires heavy lanes."""
    contract = _real_contract_adapter()
    needs = {
        "ci-mode": {"result": "success", "outputs": {"run_build_linux_x64": "true"}},
        "lint": {"result": "skipped"},
        "python-tests": {"result": "skipped"},
        "build-linux-x64": {"result": "skipped"},
    }
    failures = SUMMARY.summary_failures(
        doc(contract),
        doc(full_contract()),
        doc(needs),
        mode="full",
        docs_only=False,
        event_name="pull_request",
        author_permission="admin",
        expected_sha=SHA,
        selected_sha=SHA,
        draft_skip=False,
    )
    assert "build-linux-x64: skipped" not in failures
    assert "python-tests: skipped" in failures
    assert "lint: skipped" in failures


@pytest.mark.parametrize("event_name", ["merge_group", "push", "schedule"])
def test_non_pr_event_rejects_forged_draft_skip_in_summary(event_name: str) -> None:
    contract = _real_contract_adapter()
    mode = (
        "minimal"
        if event_name == "merge_group"
        else ("test" if event_name == "push" else "full")
    )
    needs = {
        "ci-mode": {"result": "success"},
        "lint": {"result": "skipped"},
        "python-tests": {"result": "skipped"},
        "build-linux-x64": {"result": "skipped"},
        "build-linux-x64-mq": {"result": "skipped"},
    }
    failures = SUMMARY.summary_failures(
        doc(contract),
        doc(full_contract()),
        doc(needs),
        mode=mode,
        docs_only=False,
        event_name=event_name,
        author_permission="unknown",
        expected_sha=SHA,
        selected_sha=SHA,
        run_build_linux_x64=False,
        draft_skip=True,
    )
    assert any("draft_skip=true" in f for f in failures), failures
    assert "python-tests: skipped" in failures


# ---------------------------------------------------------------------------
# soldr#5827 regression suite: ci-full ban, planned-lane completeness,
# attested-skip decoupling, and runner-capacity cancellation classification
# ---------------------------------------------------------------------------


def test_banned_pr_label_failures_rejects_ci_full_and_aliases() -> None:
    """soldr#5827: banned_pr_label_failures rejects ci-full (case-insensitive) and aliases."""
    assert SUMMARY.banned_pr_label_failures(["ci-test", "bug"]) == []
    assert SUMMARY.banned_pr_label_failures([{"name": "ci-test"}]) == []
    assert SUMMARY.banned_pr_label_failures(None) == []

    for labels in (["ci-full"], ["CI-FULL"], [{"name": "Ci-Full"}]):
        failures = SUMMARY.banned_pr_label_failures(labels, pr_number=5827)
        assert len(failures) == 1
        msg = failures[0]
        assert "#5827" in msg
        assert "ci-full" in msg.lower()
        assert "./push" in msg
        assert "target-replay.yml" in msg
        assert "workflow_dispatch" in msg

    alias_failures = SUMMARY.banned_pr_label_failures(
        ["CI:FULL"],
        pr_number=5827,
        label_aliases={"ci:full": "ci-full"},
    )
    assert len(alias_failures) == 1
    assert "CI:FULL" in alias_failures[0]
    assert "ci-full" in alias_failures[0].lower()


def test_cli_trigger_event_ci_full_fails_even_if_removed_live_or_mode_empty(
    tmp_path: Path, monkeypatch: pytest.MonkeyPatch, capsys: pytest.CaptureFixture[str]
) -> None:
    """soldr#5827: ci-full on triggering PR event fails closed even if removed live."""
    needs = {
        "ci-mode": {"result": "success", "outputs": {"run_build_linux_x64": "true"}},
        "lint": {"result": "success"},
        "python-tests": {"result": "success"},
        "build-linux-x64": {"result": "success"},
    }
    report_path, step_path, argv, rt = _setup_real_cli(
        tmp_path,
        monkeypatch,
        needs=needs,
        attempt_jobs=[
            _job("CI mode", "success"),
            _job("Lint", "success"),
            _job("Python tests", "success"),
            _job("Linux x64", "success"),
        ],
        mode="minimal",
        pr_number=5827,
    )
    trigger_event = {
        "number": 5827,
        "pull_request": {
            "user": {"login": "zackees"},
            "head": {"sha": SHA},
            "labels": [{"name": "ci-full"}],
        },
    }
    live_event = {
        "number": 5827,
        "pull_request": {
            "user": {"login": "zackees"},
            "head": {"sha": SHA},
            "labels": [],
        },
    }
    (tmp_path / "event.json").write_text(json.dumps(trigger_event), encoding="utf-8")
    rt = replace(rt, lookup_pull_request=lambda *_, timeout=20.0: live_event)

    assert SUMMARY.main(argv, runtime=rt) == 1
    out = capsys.readouterr().out
    report = json.loads(report_path.read_text(encoding="utf-8"))
    step_md = step_path.read_text(encoding="utf-8")
    assert report["success"] is False
    assert any(
        "ci-full" in f.lower() and "banned" in f.lower() for f in report["failures"]
    )
    assert not any("current PR requires full CI" in f for f in report["failures"])
    assert "ci-full" in out.lower()
    assert "target-replay.yml" in step_md

    # Even when ci-mode itself failed closed leaving CI_MODE empty, CI summary
    # still surfaces the explicit ci-full ban error.
    step_path.unlink()
    monkeypatch.setenv("CI_MODE", "")
    monkeypatch.setenv(
        "CI_NEEDS_JSON", json.dumps({"ci-mode": {"result": "failure", "outputs": {}}})
    )
    assert SUMMARY.main(argv, runtime=rt) == 1
    empty_mode_report = json.loads(report_path.read_text(encoding="utf-8"))
    assert any(
        "ci-full" in f.lower() and "banned" in f.lower()
        for f in empty_mode_report["failures"]
    )


@pytest.mark.parametrize(
    ("plan_flag", "expected_lanes", "expected_jobs"),
    [
        (
            "run_e2e_bootstrap",
            SUMMARY.PlannedLaneFlags(run_e2e_bootstrap=True),
            {"e2e-cross-bootstrap-soldr"},
        ),
        (
            "run_linux_gnu_e2e",
            SUMMARY.PlannedLaneFlags(run_linux_gnu_e2e=True),
            {
                "e2e-linux-x64-gnu-build",
                "e2e-linux-arm64-build",
                "e2e-linux-arm64",
            },
        ),
        (
            "run_linux_musl_e2e",
            SUMMARY.PlannedLaneFlags(run_linux_musl_e2e=True),
            {
                "e2e-linux-x64-musl-build",
                "e2e-linux-x64-musl",
                "e2e-linux-arm64-musl-build",
                "e2e-linux-arm64-musl",
            },
        ),
        (
            "run_windows_msvc_e2e",
            SUMMARY.PlannedLaneFlags(run_windows_msvc_e2e=True),
            {
                "e2e-windows-x64-build",
                "e2e-windows-x64",
                "e2e-windows-arm64-build",
                "e2e-windows-arm64",
            },
        ),
        (
            "run_windows_gnu_e2e",
            SUMMARY.PlannedLaneFlags(run_windows_gnu_e2e=True),
            {"e2e-windows-x64-gnu-build", "e2e-windows-x64-gnu"},
        ),
        (
            "run_macos_e2e",
            SUMMARY.PlannedLaneFlags(run_macos_e2e=True),
            {
                "e2e-macos-x64-build",
                "e2e-macos-x64",
                "e2e-macos-arm64-build",
                "e2e-macos-arm64",
            },
        ),
        (
            "run_wheel_cross",
            SUMMARY.PlannedLaneFlags(run_wheel_cross=True),
            {"wheel-cross-policy", "wheel-cross-verify"},
        ),
        (
            "run_pep517_smoke",
            SUMMARY.PlannedLaneFlags(run_pep517_smoke=True),
            {"pep517-daemon-smoke"},
        ),
        (
            "run_smoke_gates",
            SUMMARY.PlannedLaneFlags(run_smoke_gates=True),
            {"setup-soldr-action"},
        ),
    ],
)
def test_planned_lane_flags_enforce_exact_required_job_completeness(
    plan_flag: str,
    expected_lanes: SUMMARY.PlannedLaneFlags,
    expected_jobs: set[str],
) -> None:
    """soldr#5827: only release runs require the planned target jobs."""
    contract = _real_contract_adapter()
    full_doc = json.loads(
        (ROOT / "ci/canonical-targets.json").read_text(encoding="utf-8")
    )
    needs = {
        "ci-mode": {
            "result": "success",
            "outputs": {
                "plan": json.dumps({"run_build_linux_x64": True, plan_flag: True})
            },
        }
    }
    lanes = SUMMARY.parse_planned_lanes(doc(needs))
    assert lanes == expected_lanes
    plan = SUMMARY.build_required_job_plan(
        doc(contract),
        doc(full_doc),
        mode="minimal",
        docs_only=False,
        skip_lint=True,
        run_build_linux_x64=True,
        event_name="pull_request",
        planned_lanes=lanes,
    )
    assert set(plan.required_jobs) == {"ci-mode", "python-tests"}
    assert not expected_jobs.intersection(plan.required_jobs)
    release_plan = SUMMARY.build_required_job_plan(
        doc(contract),
        doc(full_doc),
        mode="full",
        docs_only=False,
        event_name="schedule",
        planned_lanes=lanes,
    )
    assert expected_jobs <= set(release_plan.required_jobs)
    assert {"build-linux-x64", "full-coverage", "lint", "python-tests"} <= set(
        release_plan.required_jobs
    )


def test_planned_lanes_cli_passes_when_green_and_fails_on_skip_and_base_sha_compat(
    tmp_path: Path, monkeypatch: pytest.MonkeyPatch
) -> None:
    """soldr#5827: target-scoped PR with attested skip_lint passes iff every planned lane succeeds."""
    plan_json = json.dumps(
        {
            "run_build_linux_x64": True,
            "skip_lint": True,
            "skip_python_job": True,
            "skip_python_tests": True,
            "skip_sdist": True,
            "run_e2e_bootstrap": True,
            "run_linux_gnu_e2e": True,
        }
    )
    green_needs = {
        "ci-mode": {"result": "success", "outputs": {"plan": plan_json}},
        "lint": {"result": "skipped"},
        "lint-docs": {"result": "skipped"},
        "python-tests": {"result": "success"},
        "build-linux-x64": {"result": "success"},
        "build-linux-x64-mq": {"result": "skipped"},
        "e2e-cross-bootstrap-soldr": {"result": "success"},
        "e2e-linux-x64-gnu-build": {"result": "success"},
        "e2e-linux-arm64-build": {"result": "success"},
        "e2e-linux-arm64": {"result": "success"},
    }
    attempt_jobs = [
        _job("CI mode", "success"),
        _job("Lint", "skipped"),
        _job("Lint (docs no-op)", "success"),
        _job("Python tests", "success"),
        _job("Linux x64", "success"),
        _job("Linux x64 (merge queue)", "skipped"),
        _job("bootstrap soldr for darwin/msvc cross-builds", "success"),
        _job("native-build x86_64-unknown-linux-gnu (glibc floor)", "success"),
        _job("cross-build aarch64-unknown-linux-gnu (linux host)", "success"),
        _job("target-run aarch64-unknown-linux-gnu", "success"),
    ]
    report_path, _, argv, rt = _setup_real_cli(
        tmp_path,
        monkeypatch,
        needs=green_needs,
        attempt_jobs=attempt_jobs,
        mode="minimal",
        skip_lint=True,
        trusted=True,
        author_permission="admin",
    )
    assert SUMMARY.main(argv, runtime=rt) == 0
    report = json.loads(report_path.read_text(encoding="utf-8"))
    assert report["success"] is True
    assert set(report["required_jobs"]) == {"ci-mode"}

    attested = {**green_needs, "python-tests": {"result": "skipped"}}
    monkeypatch.setenv("CI_NEEDS_JSON", json.dumps(attested))
    assert SUMMARY.main(argv, runtime=rt) == 0

    skipped_needs = {**attested, "ci-mode": {"result": "skipped"}}
    monkeypatch.setenv("CI_NEEDS_JSON", json.dumps(skipped_needs))
    assert SUMMARY.main(argv, runtime=rt) == 1
    bad_report = json.loads(report_path.read_text(encoding="utf-8"))
    assert bad_report["success"] is False
    assert any("ci-mode" in f for f in bad_report["failures"])

    # Base-SHA compat: when plan JSON omits all per-family keys, they default to False.
    old_needs = {
        "ci-mode": {
            "result": "success",
            "outputs": {"plan": json.dumps({"run_build_linux_x64": True})},
        }
    }
    assert SUMMARY.parse_planned_lanes(doc(old_needs)) == SUMMARY.PlannedLaneFlags()


def test_attested_skip_lint_allowed_on_writer_ci_test_pr_and_rejected_on_clean_room() -> (
    None
):
    """ATTEST-NO-HOSTED-LINT (#5821/#5827): attested writer `ci-test` PRs skip
    hosted `lint` (`skip_lint=True`, `lint=skipped`, `lint-docs=skipped`),
    unattested `ci-test` PRs require `lint=success`, and clean-room / external
    events reject attested skip."""
    contract = _real_contract_adapter()
    full_doc = json.loads(
        (ROOT / "ci/canonical-targets.json").read_text(encoding="utf-8")
    )
    attested_ci_test_needs = {
        "ci-mode": {
            "result": "success",
            "outputs": {
                "plan": json.dumps(
                    {
                        "run_build_linux_x64": True,
                        "skip_lint": True,
                        "skip_python_tests": True,
                        "expected_lint_result": "skipped",
                    }
                )
            },
        },
        "lint": {"result": "skipped"},
        "lint-docs": {"result": "skipped"},
        "python-tests": {"result": "success"},
        "build-linux-x64": {"result": "success"},
        "e2e-linux-x64": {"result": "success"},
        "e2e-cross-bootstrap-soldr": {"result": "success"},
        "e2e-macos-arm64-build": {"result": "success"},
    }
    attested_plan = SUMMARY.build_required_job_plan(
        doc(contract),
        doc(full_doc),
        mode="test",
        docs_only=False,
        skip_lint=True,
        run_build_linux_x64=True,
        event_name="pull_request",
    )
    assert attested_plan.divergences == ()
    assert attested_plan.skip_lint is True
    assert attested_plan.expected_lint_result is SUMMARY.ci_plan.ExpectedJobResult.NEVER
    assert "lint" not in attested_plan.required_jobs
    assert "lint-docs" not in attested_plan.required_jobs
    assert "lint" in attested_plan.intentionally_skipped_jobs
    assert "build-linux-x64" not in attested_plan.required_jobs
    assert (
        SUMMARY.summary_failures(
            doc(contract),
            doc(full_doc),
            doc(attested_ci_test_needs),
            mode="test",
            docs_only=False,
            event_name="pull_request",
            author_permission="write",
            expected_sha=SHA,
            selected_sha=SHA,
            trusted=True,
            skip_lint=True,
        )
        == []
    )
    # Skipping ci-mode on an attested ci-test PR must fail closed.
    bad_mode_failures = SUMMARY.summary_failures(
        doc(contract),
        doc(full_doc),
        doc({**attested_ci_test_needs, "ci-mode": {"result": "skipped"}}),
        mode="test",
        docs_only=False,
        event_name="pull_request",
        author_permission="write",
        expected_sha=SHA,
        selected_sha=SHA,
        trusted=True,
        skip_lint=True,
    )
    assert any("ci-mode" in f for f in bad_mode_failures), bad_mode_failures

    # Unattested writer ci-test PR (`skip_lint=False`) still requires `lint=success`.
    ci_test_needs = {
        "ci-mode": {
            "result": "success",
            "outputs": {"run_build_linux_x64": "true", "skip_python_tests": "true"},
        },
        "lint": {"result": "success"},
        "lint-docs": {"result": "skipped"},
        "python-tests": {"result": "success"},
        "build-linux-x64": {"result": "success"},
        "e2e-linux-x64": {"result": "success"},
        "e2e-cross-bootstrap-soldr": {"result": "success"},
        "e2e-macos-arm64-build": {"result": "success"},
    }
    assert (
        SUMMARY.summary_failures(
            doc(contract),
            doc(full_doc),
            doc(ci_test_needs),
            mode="test",
            docs_only=False,
            event_name="pull_request",
            author_permission="write",
            expected_sha=SHA,
            selected_sha=SHA,
            trusted=True,
            skip_lint=False,
        )
        == []
    )
    # Clean-room events and external PRs must reject skip_lint=True.
    for event_name, mode, perm in (
        ("workflow_dispatch", "full", "unknown"),
        ("schedule", "full", "unknown"),
        ("push", "test", "unknown"),
        ("pull_request", "full", "read"),
        ("pull_request", "test", "read"),
    ):
        failures = SUMMARY.summary_failures(
            doc(contract),
            doc(full_doc),
            doc(ci_test_needs),
            mode=mode,
            docs_only=False,
            event_name=event_name,
            author_permission=perm,
            expected_sha=SHA,
            selected_sha=SHA,
            trusted=False,
            skip_lint=True,
        )
        assert any("attested skip is limited to" in f for f in failures), (
            event_name,
            mode,
            perm,
            failures,
        )


def test_runner_capacity_cancelled_is_classified_distinctly_and_stays_fail_closed(
    tmp_path: Path, monkeypatch: pytest.MonkeyPatch, capsys: pytest.CaptureFixture[str]
) -> None:
    """soldr#5827: zero-step unassigned cancelled jobs get RUNNER_CAPACITY_CANCELLED and fail closed."""
    diag_mod = SUMMARY.ci_summary_diagnostics
    job_url = "https://github.com/forge-ci/soldr/actions/runs/58270001/job/9901"
    starved_target_job = {
        "name": "run x86_64-apple-darwin archive (macOS Intel)",
        "id": 9901,
        "html_url": job_url,
        "status": "completed",
        "conclusion": "cancelled",
        "runner_id": 0,
        "runner_name": "",
        "labels": ["macos-15-intel"],
        "steps": [],
    }
    started_cancelled_job = {
        "name": "run aarch64-apple-darwin archive (macOS ARM)",
        "id": 9902,
        "status": "completed",
        "conclusion": "cancelled",
        "runner_id": 77,
        "runner_name": "GitHub Actions 7",
        "labels": ["macos-15"],
        "steps": [{"name": "Set up job", "conclusion": "success"}],
    }
    assert diag_mod.is_runner_capacity_cancelled(starved_target_job) is True
    assert (
        diag_mod.is_runner_capacity_cancelled(
            {**starved_target_job, "runner_id": None, "runner_name": None}
        )
        is True
    )
    assert diag_mod.is_runner_capacity_cancelled(started_cancelled_job) is False
    # Never classify a required target job as a nightly probe exception.
    assert SUMMARY.starved_nightly_probe(starved_target_job, "schedule") is False
    # Generalized nightly probe works for live windows probe too.
    assert (
        SUMMARY.starved_nightly_probe(
            {
                **_job("reld live fetch (windows x64)", "cancelled"),
                "runner_id": 0,
                "runner_name": "",
                "steps": [],
            },
            "schedule",
        )
        is True
    )

    plan_json = json.dumps(
        {
            "run_build_linux_x64": True,
            "run_e2e_bootstrap": True,
            "run_macos_e2e": True,
        }
    )
    needs = {
        "ci-mode": {"result": "success", "outputs": {"plan": plan_json}},
        "lint": {"result": "success"},
        "python-tests": {"result": "success"},
        "build-linux-x64": {"result": "success"},
        "e2e-cross-bootstrap-soldr": {"result": "success"},
        "e2e-macos-x64-build": {"result": "success"},
        "e2e-macos-x64": {"result": "cancelled"},
        "e2e-macos-arm64-build": {"result": "success"},
        "e2e-macos-arm64": {"result": "success"},
    }
    attempt_jobs = [
        _job("CI mode", "success"),
        _job("Lint", "success"),
        _job("Python tests", "success"),
        _job("Linux x64", "success"),
        _job("bootstrap soldr for darwin/msvc cross-builds", "success"),
        _job("cross-build x86_64-apple-darwin (linux host)", "success"),
        starved_target_job,
        _job("cross-build aarch64-apple-darwin (linux host)", "success"),
        _job("run aarch64-apple-darwin archive (macOS ARM)", "success"),
    ]
    report_path, step_path, argv, rt = _setup_real_cli(
        tmp_path,
        monkeypatch,
        needs=needs,
        attempt_jobs=attempt_jobs,
        mode="full",
        event_name="workflow_dispatch",
        run_id="58270001",
    )
    assert SUMMARY.main(argv, runtime=rt) == 1
    _ = capsys.readouterr().out
    report = json.loads(report_path.read_text(encoding="utf-8"))
    step_md = step_path.read_text(encoding="utf-8")

    assert report["success"] is False
    assert any(
        d["job"] == "e2e-macos-x64"
        and d["cause"] == "runner_capacity_cancelled"
        and d["runner_assigned"] is False
        for d in report["diagnostics"]
    ), report["diagnostics"]
    assert len(report["runner_capacity_cancellations"]) == 1
    cap_entry = report["runner_capacity_cancellations"][0]
    assert cap_entry["job"] == "run x86_64-apple-darwin archive (macOS Intel)"
    assert cap_entry["cause"] == "runner_capacity_cancelled"
    assert cap_entry["runner_labels"] == ["macos-15-intel"]
    assert "gh run rerun 58270001 --failed" in cap_entry["guidance"]
    assert "Runner-capacity cancellations" in step_md
    assert "macos-15-intel" in step_md
    assert "gh run rerun 58270001 --failed" in step_md


def test_ci_mode_failure_reports_upstream_job_failure_not_unknown_empty_mode(
    tmp_path: Path,
    monkeypatch: pytest.MonkeyPatch,
    capsys: pytest.CaptureFixture[str],
) -> None:
    """When `ci-mode` fails before emitting `outputs.plan`, report `ci-mode` failure clearly."""
    needs = {
        "ci-mode": {"result": "failure", "outputs": {}},
        "lint": {"result": "skipped"},
        "python-tests": {"result": "skipped"},
        "build-linux-x64": {"result": "skipped"},
    }
    report_path, _step_path, argv, rt = _setup_real_cli(
        tmp_path,
        monkeypatch,
        needs=needs,
        attempt_jobs=[_job("CI mode", "failure")],
        mode="",
        run_id="58720001",
    )
    assert SUMMARY.main(argv, runtime=rt) == 1
    out = capsys.readouterr().out
    report = json.loads(report_path.read_text(encoding="utf-8"))
    assert report["success"] is False
    assert any(
        "upstream job 'ci-mode' concluded 'failure' before emitting outputs.plan" in f
        for f in report["failures"]
    ), report["failures"]
    assert "unknown CI mode" not in out
    assert not any("unknown CI mode" in f for f in report["failures"])


@pytest.mark.parametrize(
    ("event_name", "mode", "permission"),
    [
        ("pull_request", "full", "read"),
        ("pull_request", "test", "write"),
        ("pull_request", "minimal", "write"),
        ("merge_group", "full", ""),
        ("merge_group", "minimal", ""),
        ("push", "test", ""),
        ("push", "full", ""),
    ],
)
def test_routine_ci_rejects_skipped_validation_even_with_stale_build_flags(
    event_name: str, mode: str, permission: str
) -> None:
    adapter = doc(_real_contract_adapter())
    full = doc(json.loads((ROOT / "ci/canonical-targets.json").read_text()))
    lanes = SUMMARY.PlannedLaneFlags(
        run_e2e_bootstrap=True,
        run_linux_gnu_e2e=True,
        run_linux_musl_e2e=True,
        run_windows_msvc_e2e=True,
        run_windows_gnu_e2e=True,
        run_macos_e2e=True,
        run_wheel_cross=True,
        run_pep517_smoke=True,
        run_smoke_gates=True,
    )
    plan = SUMMARY.build_required_job_plan(
        adapter,
        full,
        mode=mode,
        docs_only=False,
        event_name=event_name,
        planned_lanes=lanes,
    )
    expected_jobs = {"ci-mode", "lint", "python-tests"}
    if event_name == "merge_group":
        expected_jobs.add("build-linux-x64-mq")
    assert set(plan.required_jobs) == expected_jobs
    green = {job: {"result": "success"} for job in plan.required_jobs}
    for skipped in (None, *expected_jobs):
        needs = green if skipped is None else {**green, skipped: {"result": "skipped"}}
        failures = SUMMARY.summary_failures(
            adapter,
            full,
            doc(needs),
            mode=mode,
            docs_only=False,
            event_name=event_name,
            author_permission=permission,
            expected_sha=SHA,
            selected_sha=SHA,
            planned_lanes=lanes,
        )
        if skipped is None:
            expected = (
                ["push to main requires the test tier"]
                if event_name == "push" and mode == "full"
                else []
            )
            assert failures == expected
        else:
            assert f"{skipped}: skipped" in failures


def test_main_reuse_requires_successful_signed_merge_receipt():
    jobs = {
        **passing(),
        "lint": {"result": "skipped"},
        "signed-reused-lint": {"result": "success"},
    }
    needs = {
        **jobs,
        "ci-mode": {
            "result": "success",
            "outputs": {"plan": json.dumps({"run_signed_reused_lint": True})},
        },
    }
    inputs = {"mode": "test", "event_name": "push", "skip_lint": True}
    assert check(needs, **inputs) == []
    unsigned = {**needs, "signed-reused-lint": {"result": "skipped"}}
    assert "signed-reused-lint: skipped" in check(unsigned, **inputs)
    assert check(jobs, **inputs)
