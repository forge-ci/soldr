"""Tests for `.github/scripts/forge_route.py` (soldr#4653 Phase 2)."""

from __future__ import annotations

import importlib.util
import json
import sys
from functools import partial
from pathlib import Path

import pytest
from network_faults import Reply, canned_client, canned_failure

SCRIPT = Path(__file__).resolve().parents[1] / ".github" / "scripts" / "forge_route.py"
spec = importlib.util.spec_from_file_location("forge_route", SCRIPT)
assert spec is not None and spec.loader is not None
fr = importlib.util.module_from_spec(spec)
sys.modules["forge_route"] = fr
spec.loader.exec_module(fr)

LABELS = ["self-hosted", "forge-pool"]
ORG = "forge-ci"


def _read_outputs(path: Path) -> list[str]:
    return path.read_text(encoding="utf-8").splitlines()


def _status(*hosts: object) -> dict:
    return {
        "schema": "forge-ci.pool-status",
        "version": 1,
        "orgs": {ORG: {"state": "ok", "dispatcher": {"hosts": list(hosts)}}},
    }


def _healthy_status() -> dict:
    return _status({"age_s": 2, "labels": LABELS, "hold": None})


def test_busy_and_queued_dispatcher_is_available() -> None:
    busy = {
        "age_s": 5,
        "labels": LABELS,
        "idle": 0,
        "busy": 24,
        "room": 0,
        "spare": 0,
        "queued": 10,
        "hold": None,
    }
    assert fr.pool_unavailable(_status(busy), ORG, LABELS) is False


def test_all_matching_hosts_drained_are_unavailable_even_with_busy_runners() -> None:
    drained = {
        "age_s": 4,
        "labels": LABELS,
        "busy": 8,
        "hold": {"reason": "drain", "age_s": 20},
    }
    assert fr.pool_unavailable(_status(drained, drained), ORG, LABELS) is True
    busy = {**drained, "hold": None, "spare": 0}
    assert fr.pool_unavailable(_status(drained, busy), ORG, LABELS) is False


def test_pressure_hold_is_available() -> None:
    pressured = {
        "age_s": 4,
        "labels": LABELS,
        "spare": 0,
        "hold": {"reason": "cache", "age_s": 20},
    }
    assert fr.pool_unavailable(_status(pressured), ORG, LABELS) is False


def test_no_online_matching_dispatcher_is_unavailable() -> None:
    stale = {"age_s": 181, "labels": LABELS, "hold": None}
    other = {"age_s": 4, "labels": ["self-hosted", "forge-quick"]}
    assert fr.pool_unavailable(_status(stale, other), ORG, LABELS) is True
    assert fr.pool_unavailable(_status(), ORG, LABELS) is True
    status = _status()
    status["orgs"][ORG]["dispatcher"] = None
    assert fr.pool_unavailable(status, ORG, LABELS) is True


@pytest.mark.parametrize(
    "status",
    [
        None,
        {"schema": "unexpected"},
        {"schema": "forge-ci.pool-status", "version": True, "orgs": {}},
        _status(None),
        _status({"age_s": float("nan"), "labels": LABELS, "hold": None}),
        _status({"age_s": True, "labels": LABELS, "hold": None}),
        _status({"age_s": -1, "labels": LABELS, "hold": None}),
    ],
)
def test_unknown_status_keeps_the_pool_preference(status: object) -> None:
    assert fr.pool_unavailable(status, ORG, LABELS) is None


def test_drain_reason_is_case_insensitive_and_age_boundary_holds() -> None:
    drained_upper = {
        "age_s": 180,
        "labels": LABELS,
        "hold": {"reason": "DRAINING", "age_s": 5},
    }
    assert fr.pool_unavailable(_status(drained_upper), ORG, LABELS) is True
    at_boundary = {"age_s": 180, "labels": LABELS, "hold": None}
    assert fr.pool_unavailable(_status(at_boundary), ORG, LABELS) is False


def test_http_exception_fails_safe_to_hosted() -> None:
    """soldr#5403: Signal transport error falls back to hosted runners."""
    import http.client

    def incomplete(_org: str) -> object:
        raise canned_failure(http.client.IncompleteRead(b"partial"))

    decision = fr.decide_route(
        {
            "GITHUB_EVENT_NAME": "push",
            "FORGE_ORG": ORG,
            "FORGE_POOL_LABELS": json.dumps(LABELS),
            "FORGE_QUICK_LABELS": json.dumps(["self-hosted", "forge-quick"]),
        },
        fetch_status=incomplete,
    )
    assert decision.eligible is False
    assert decision.pool_unavailable is True
    assert decision.lease_eligible is False
    assert json.loads(decision.runs_on) == "ubuntu-24.04"
    assert json.loads(decision.quick_runs_on) == ["self-hosted", "forge-quick"]
    assert decision.detail == "signal-transport-error"
    assert decision.outcome is fr.RouteOutcome.SIGNAL_TRANSPORT_ERROR
    assert decision.signal_probe is not None
    assert decision.signal_probe.category is fr.SignalProbeCategory.TRANSPORT_ERROR


def test_main_unexpected_exception_falls_back_to_hosted(
    tmp_path: Path, monkeypatch: pytest.MonkeyPatch, capsys: pytest.CaptureFixture[str]
) -> None:
    out = tmp_path / "out"
    monkeypatch.setenv("GITHUB_OUTPUT", str(out))
    monkeypatch.setattr(
        fr,
        "decide_route",
        lambda _env, **_deps: (_ for _ in ()).throw(RuntimeError("boom")),
    )
    assert fr.main() == 0
    assert "::warning title=route::" in capsys.readouterr().out
    lines = _read_outputs(out)
    assert "eligible=false" in lines
    assert 'runs-on="ubuntu-24.04"' in lines
    assert "reason=route-error:RuntimeError" in lines


def test_decide_route_eligible_with_lease_class() -> None:
    env = {
        "GITHUB_EVENT_NAME": "push",
        "FORGE_ORG": ORG,
        "FORGE_POOL_LABELS": json.dumps(LABELS),
        "FORGE_POOL_LEASE_CLASS": "linux-x64-large",
    }
    decision = fr.decide_route(env, fetch_status=lambda _org: _healthy_status())
    assert decision.eligible is True
    assert decision.pool_unavailable is False
    assert decision.lease_eligible is True
    assert json.loads(decision.runs_on) == LABELS
    assert json.loads(decision.lease_fallback) == LABELS
    assert decision.detail == "pool-eligible"


def test_decide_route_same_repo_pr_is_eligible(tmp_path: Path) -> None:
    event = tmp_path / "event.json"
    event.write_text(
        json.dumps(
            {
                "repository": {"full_name": "forge-ci/soldr"},
                "pull_request": {"head": {"repo": {"full_name": "forge-ci/soldr"}}},
            }
        ),
        encoding="utf-8",
    )
    env = {
        "GITHUB_EVENT_NAME": "pull_request",
        "GITHUB_REPOSITORY": "forge-ci/soldr",
        "GITHUB_EVENT_PATH": str(event),
        "FORGE_ORG": ORG,
        "FORGE_POOL_LABELS": json.dumps(LABELS),
    }
    decision = fr.decide_route(env, fetch_status=lambda _org: _healthy_status())
    assert decision.eligible is True
    assert decision.lease_eligible is False
    assert json.loads(decision.runs_on) == LABELS


@pytest.mark.parametrize(
    "case",
    ["fork-repo", "missing-event", "corrupt-event", "pull-request-target", "fork-flag"],
)
def test_decide_route_fails_closed_for_forks_without_calling_signal(
    tmp_path: Path, case: str
) -> None:
    env = {
        "FORGE_ORG": ORG,
        "FORGE_POOL_LABELS": json.dumps(LABELS),
        "FORGE_POOL_LEASE_CLASS": "linux-x64-large",
        "GITHUB_REPOSITORY": "forge-ci/soldr",
    }
    if case == "fork-repo":
        ev = tmp_path / "ev.json"
        ev.write_text(
            json.dumps(
                {"pull_request": {"head": {"repo": {"full_name": "outsider/soldr"}}}}
            ),
            encoding="utf-8",
        )
        env["GITHUB_EVENT_NAME"] = "pull_request"
        env["GITHUB_EVENT_PATH"] = str(ev)
    elif case == "missing-event":
        env["GITHUB_EVENT_NAME"] = "pull_request"
    elif case == "corrupt-event":
        ev = tmp_path / "bad.json"
        ev.write_text("{bad", encoding="utf-8")
        env["GITHUB_EVENT_NAME"] = "pull_request"
        env["GITHUB_EVENT_PATH"] = str(ev)
    elif case == "pull-request-target":
        env["GITHUB_EVENT_NAME"] = "pull_request_target"
    else:
        env["FORGE_PR_IS_FORK"] = "1"

    def must_not_call(_org: str) -> object:
        raise AssertionError("Signal must not be queried for forks")

    decision = fr.decide_route(env, fetch_status=must_not_call)
    assert decision.eligible is False
    assert decision.lease_eligible is False
    assert decision.pool_unavailable is False
    assert json.loads(decision.runs_on) == "ubuntu-24.04"
    assert json.loads(decision.quick_runs_on) == "ubuntu-24.04"
    assert json.loads(decision.lease_fallback) == "ubuntu-24.04"
    assert decision.detail == "fork-pr"


@pytest.mark.parametrize(
    ("mode", "raw_labels", "expected_reason"),
    [
        ("hosted", json.dumps(LABELS), "mode-hosted"),
        ("", "", "no-pool-labels"),
        ("", "not-json", "no-pool-labels"),
        ("", "[]", "no-pool-labels"),
    ],
)
def test_decide_route_hosted_kill_switch_and_missing_labels(
    mode: str, raw_labels: str, expected_reason: str
) -> None:
    env = {
        "GITHUB_EVENT_NAME": "push",
        "FORGE_ORG": ORG,
        "FORGE_POOL_MODE": mode,
        "FORGE_POOL_LABELS": raw_labels,
    }
    decision = fr.decide_route(env, fetch_status=lambda _org: _healthy_status())
    assert decision.eligible is False
    assert json.loads(decision.runs_on) == "ubuntu-24.04"
    assert decision.detail == expected_reason


@pytest.mark.parametrize("unavailable", [True, False, None])
def test_main_writes_normalized_github_outputs(
    unavailable: bool | None, tmp_path: Path, monkeypatch: pytest.MonkeyPatch
) -> None:
    if unavailable is not None:
        status = _status() if unavailable else _healthy_status()
        client = canned_client(Reply(json.dumps(status).encode()))
    else:
        client = canned_client(TimeoutError())

    out = tmp_path / "out"
    monkeypatch.setenv("GITHUB_OUTPUT", str(out))
    monkeypatch.setenv("GITHUB_EVENT_NAME", "push")
    monkeypatch.setenv("FORGE_POOL_LABELS", json.dumps(LABELS))
    monkeypatch.setenv("FORGE_QUICK_LABELS", json.dumps(["self-hosted", "forge-quick"]))
    monkeypatch.setenv("FORGE_ORG", ORG)
    monkeypatch.setenv("FORGE_POOL_LEASE_CLASS", "linux-x64-large")
    monkeypatch.delenv("FORGE_POOL_MODE", raising=False)
    monkeypatch.delenv("FORGE_PR_IS_FORK", raising=False)
    assert fr.main(http=client) == 0

    use_pool = unavailable is False
    expected_runs_on = json.dumps(LABELS) if use_pool else json.dumps("ubuntu-24.04")
    expected_quick = json.dumps(["self-hosted", "forge-quick"])
    expected_eligible = "true" if use_pool else "false"
    expected_reason = (
        "pool-unavailable"
        if unavailable is True
        else ("pool-eligible" if unavailable is False else "signal-timeout")
    )
    assert _read_outputs(out) == [
        f"eligible={expected_eligible}",
        f"pool-unavailable={str(not use_pool).lower()}",
        f"lease-eligible={expected_eligible}",
        f"runs-on={expected_runs_on}",
        f"runner-map={fr.runner_map(expected_runs_on)}",
        f"quick-runs-on={expected_quick}",
        f"lease-fallback={expected_runs_on}",
        f"reason={expected_reason}",
    ]


# ---------------------------------------------------------------------------
# Sanitized Signal outage / HTTP / bad JSON / healthy diagnostics (soldr#5454)
# ---------------------------------------------------------------------------


def test_signal_timeout_surfaces_distinct_category_route_and_owner(
    tmp_path: Path, capsys: pytest.CaptureFixture[str]
) -> None:
    """soldr#5454: timeout produces distinct typed result and actionable summary."""
    import urllib.error

    summary = tmp_path / "summary.md"
    env = {
        "GITHUB_EVENT_NAME": "push",
        "FORGE_ORG": ORG,
        "FORGE_POOL_LABELS": json.dumps(LABELS),
        "FORGE_QUICK_LABELS": json.dumps(["self-hosted", "forge-quick"]),
        "GITHUB_STEP_SUMMARY": str(summary),
    }

    def wrapped_timeout(_org: str) -> object:
        raise canned_failure(urllib.error.URLError(TimeoutError("timed out")))

    decision = fr.decide_route(env, fetch_status=wrapped_timeout)
    out = capsys.readouterr().out

    assert decision.eligible is False
    assert decision.pool_unavailable is True
    assert decision.outcome is fr.RouteOutcome.SIGNAL_TIMEOUT
    assert decision.detail == "signal-timeout"
    assert decision.selected_route == "hosted (ubuntu-24.04)"
    assert decision.signal_probe is not None
    assert decision.signal_probe.category is fr.SignalProbeCategory.TIMEOUT
    assert decision.signal_probe.http_status is None
    assert decision.signal_probe.owner == fr.SIGNAL_OPERATORS

    assert "::warning title=route::" in out
    assert "category=signal-timeout" in out
    assert "status=n/a" in out
    assert "selected route=hosted (ubuntu-24.04)" in out
    assert fr.SIGNAL_OPERATORS in out
    assert "Signal status unknown" not in out

    md = summary.read_text(encoding="utf-8")
    assert "Runner Routing Fallback" in md
    assert "`signal-timeout`" in md
    assert "hosted (ubuntu-24.04)" in md
    assert fr.SIGNAL_OPERATORS in md


@pytest.mark.parametrize(
    ("code", "expected_owner"),
    [
        (403, fr.SIGNAL_AND_REPO_ADMINS),
        (429, fr.SIGNAL_OPERATORS),
        (503, fr.SIGNAL_OPERATORS),
    ],
)
def test_signal_http_rejection_reports_status_owner_and_redacts_credentials(
    code: int,
    expected_owner: str,
    tmp_path: Path,
    capsys: pytest.CaptureFixture[str],
) -> None:
    """soldr#5454: HTTP errors include sanitized status/owner and never leak secrets."""
    import email.message
    import urllib.error

    secret_token = "ghp_secretRoutingToken987654321"
    summary = tmp_path / "summary.md"
    env = {
        "GITHUB_EVENT_NAME": "push",
        "FORGE_ORG": ORG,
        "FORGE_POOL_LABELS": json.dumps(LABELS),
        "GITHUB_STEP_SUMMARY": str(summary),
    }

    def reject(_org: str) -> object:
        headers = email.message.Message()
        headers["Authorization"] = f"Bearer {secret_token}"
        raise canned_failure(
            urllib.error.HTTPError(
                f"https://signal.forge-ci.com/v1/pool?token={secret_token}",
                code,
                f"Denied Bearer {secret_token}",
                headers,
                None,
            )
        )

    decision = fr.decide_route(env, fetch_status=reject)
    out = capsys.readouterr().out
    md = summary.read_text(encoding="utf-8")

    assert decision.eligible is False
    assert decision.pool_unavailable is True
    assert decision.outcome is fr.RouteOutcome.SIGNAL_HTTP_ERROR
    assert decision.detail == f"signal-http-{code}"
    assert decision.signal_probe is not None
    assert decision.signal_probe.category is fr.SignalProbeCategory.HTTP_ERROR
    assert decision.signal_probe.http_status == code
    assert decision.signal_probe.owner == expected_owner

    assert f"category=signal-http-error, status=HTTP {code}" in out
    assert "selected route=hosted (ubuntu-24.04)" in out
    assert expected_owner in out
    assert secret_token not in out
    assert secret_token not in md
    assert secret_token not in decision.detail


def test_signal_bad_json_and_malformed_payload_are_distinct(
    tmp_path: Path,
    capsys: pytest.CaptureFixture[str],
) -> None:
    """soldr#5454: bad JSON vs malformed Signal schema produce distinct typed results."""
    summary = tmp_path / "summary.md"
    env = {
        "GITHUB_EVENT_NAME": "push",
        "FORGE_ORG": ORG,
        "FORGE_POOL_LABELS": json.dumps(LABELS),
        "GITHUB_STEP_SUMMARY": str(summary),
    }

    # Bad JSON: a gateway answers 200 with an HTML page.
    page = Reply(b"<html>502 Bad Gateway</html>")
    fetch_status = partial(fr.fetch_pool_status, http=canned_client(page))
    bad_json = fr.decide_route(env, fetch_status=fetch_status)
    out_json = capsys.readouterr().out
    assert bad_json.outcome is fr.RouteOutcome.SIGNAL_INVALID_JSON
    assert bad_json.detail == "signal-invalid-json"
    assert bad_json.signal_probe is not None
    assert bad_json.signal_probe.category is fr.SignalProbeCategory.INVALID_JSON
    assert "category=signal-invalid-json" in out_json

    # Valid JSON but malformed Signal schema.
    malformed = fr.decide_route(
        env, fetch_status=lambda _org: {"schema": "wrong-schema", "version": 99}
    )
    out_malformed = capsys.readouterr().out
    assert malformed.outcome is fr.RouteOutcome.SIGNAL_MALFORMED_RESPONSE
    assert malformed.detail == "signal-malformed-response"
    assert malformed.signal_probe is not None
    assert malformed.signal_probe.category is fr.SignalProbeCategory.MALFORMED_RESPONSE
    assert malformed.signal_probe.http_status == 200
    assert "category=signal-malformed-response, status=HTTP 200" in out_malformed


def test_healthy_routing_emits_no_warning_and_typed_healthy_probe(
    tmp_path: Path, capsys: pytest.CaptureFixture[str]
) -> None:
    """soldr#5454: healthy Signal probe stays quiet and reports pool route."""
    summary = tmp_path / "summary.md"
    env = {
        "GITHUB_EVENT_NAME": "push",
        "FORGE_ORG": ORG,
        "FORGE_POOL_LABELS": json.dumps(LABELS),
        "FORGE_POOL_LEASE_CLASS": "linux-x64-large",
        "GITHUB_STEP_SUMMARY": str(summary),
    }
    decision = fr.decide_route(env, fetch_status=lambda _org: _healthy_status())
    out = capsys.readouterr().out

    assert decision.eligible is True
    assert decision.pool_unavailable is False
    assert decision.outcome is fr.RouteOutcome.POOL_ELIGIBLE
    assert decision.detail == "pool-eligible"
    assert decision.signal_probe is not None
    assert decision.signal_probe.category is fr.SignalProbeCategory.HEALTHY
    assert decision.selected_route == f"pool ({json.dumps(LABELS)})"
    assert "::warning" not in out
    assert not summary.exists()


def test_main_route_error_redacts_embedded_credentials(
    tmp_path: Path,
    monkeypatch: pytest.MonkeyPatch,
    capsys: pytest.CaptureFixture[str],
) -> None:
    out_file = tmp_path / "out"
    summary_file = tmp_path / "summary.md"
    monkeypatch.setenv("GITHUB_OUTPUT", str(out_file))
    monkeypatch.setenv("GITHUB_STEP_SUMMARY", str(summary_file))
    monkeypatch.setattr(
        fr,
        "decide_route",
        lambda _env, **_deps: (_ for _ in ()).throw(
            RuntimeError(
                "auth failed with Bearer super_secret_token and "
                "https://user:pass@signal.forge-ci.com/v1/pool?token=abc123"
            )
        ),
    )
    assert fr.main() == 0
    stdout = capsys.readouterr().out
    summary = summary_file.read_text(encoding="utf-8")
    for text in (stdout, summary):
        assert "super_secret_token" not in text
        assert "user:pass" not in text
        assert "abc123" not in text
        assert "<redacted>" in text


# ---------------------------------------------------------------------------
# 3-tier quick-runs-on ladder: DO forge-quick -> Dell forge-pool -> hosted
# last resort (soldr#5601)
# ---------------------------------------------------------------------------

QUICK_LABELS = ["self-hosted", "forge-quick"]
QUICK_ENV = {
    "GITHUB_EVENT_NAME": "push",
    "FORGE_ORG": ORG,
    "FORGE_POOL_LABELS": json.dumps(LABELS),
    "FORGE_QUICK_LABELS": json.dumps(QUICK_LABELS),
}


def _status_with_quick(*, hosts: list[object], runners: list[object]) -> dict:
    return {
        "schema": "forge-ci.pool-status",
        "version": 1,
        "orgs": {
            ORG: {
                "state": "ok",
                "runners": runners,
                "dispatcher": {"hosts": hosts},
            }
        },
    }


def test_quick_route_prefers_digitalocean_forge_quick_when_idle() -> None:
    payload = _status_with_quick(
        hosts=[{"age_s": 2, "labels": LABELS, "idle": 4, "room": 8, "hold": None}],
        runners=[
            {
                "labels": ["Linux", "forge-quick", "self-hosted"],
                "online": 3,
                "busy": 1,
            }
        ],
    )
    decision = fr.decide_route(QUICK_ENV, fetch_status=lambda _org: payload)
    assert decision.signal_probe is not None
    assert decision.signal_probe.quick_state is fr.QuickPoolState.IDLE
    assert json.loads(decision.quick_runs_on) == QUICK_LABELS


@pytest.mark.parametrize("idle", [0, 1])
def test_busy_quick_pool_stays_quick_even_with_idle_dell_runners(idle: int) -> None:
    payload = _status_with_quick(
        hosts=[
            {
                "age_s": 2,
                "labels": LABELS,
                "idle": idle,
                "busy": 2,
                "room": 4,
                "spare": 4,
                "blocked_reason": None,
                "hold": None,
            }
        ],
        runners=[
            {
                "labels": ["Linux", "forge-quick", "self-hosted"],
                "online": 2,
                "busy": 2,
            }
        ],
    )
    decision = fr.decide_route(QUICK_ENV, fetch_status=lambda _org: payload)
    assert decision.signal_probe is not None
    assert decision.signal_probe.quick_state is fr.QuickPoolState.SATURATED
    assert json.loads(decision.quick_runs_on) == QUICK_LABELS


def test_quick_route_stays_on_quick_when_saturated_and_dell_blocked_on_ram() -> None:
    payload = _status_with_quick(
        hosts=[
            {
                "age_s": 2,
                "labels": LABELS,
                "idle": 0,
                "busy": 2,
                "room": 0,
                "spare": 0,
                "blocked_reason": "ram-headroom",
                "hold": None,
            }
        ],
        runners=[
            {
                "labels": ["Linux", "forge-quick", "self-hosted"],
                "online": 2,
                "busy": 2,
            }
        ],
    )
    decision = fr.decide_route(QUICK_ENV, fetch_status=lambda _org: payload)
    assert decision.signal_probe is not None
    assert decision.signal_probe.quick_state is fr.QuickPoolState.SATURATED
    # Never fall to GitHub hosted while DO quick is online.
    assert json.loads(decision.quick_runs_on) == QUICK_LABELS


def test_quick_route_falls_back_to_dell_pool_when_quick_offline_and_dell_healthy() -> (
    None
):
    payload = _status_with_quick(
        hosts=[
            {
                "age_s": 2,
                "labels": LABELS,
                "idle": 0,
                "busy": 8,
                "room": 0,
                "spare": 0,
                "hold": None,
            }
        ],
        runners=[
            {
                "labels": ["Linux", "forge-quick", "self-hosted"],
                "online": 0,
                "busy": 0,
            }
        ],
    )
    decision = fr.decide_route(QUICK_ENV, fetch_status=lambda _org: payload)
    assert decision.signal_probe is not None
    assert decision.signal_probe.quick_state is fr.QuickPoolState.OFFLINE
    # DO quick is down, Dell is healthy -> Dell fallback, never GitHub hosted.
    assert json.loads(decision.quick_runs_on) == LABELS


def test_quick_route_falls_back_to_hosted_only_when_quick_offline_and_dell_unavailable() -> (
    None
):
    payload = _status_with_quick(
        hosts=[{"age_s": 2, "labels": LABELS, "hold": {"reason": "drain"}}],
        runners=[],
    )
    decision = fr.decide_route(QUICK_ENV, fetch_status=lambda _org: payload)
    assert decision.pool_unavailable is True
    assert decision.signal_probe is not None
    assert decision.signal_probe.quick_state is fr.QuickPoolState.OFFLINE
    # Absolute last resort: both DO quick offline AND Dell pool unavailable.
    assert json.loads(decision.quick_runs_on) == "ubuntu-24.04"


@pytest.mark.parametrize("runs_on", [LABELS, "ubuntu-24.04"])
def test_runner_map_routes_only_the_hosted_linux_x64_names(runs_on: object) -> None:
    table = json.loads(fr.runner_map(json.dumps(runs_on)))
    assert table == {"ubuntu-24.04": runs_on, "ubuntu-latest": runs_on}
