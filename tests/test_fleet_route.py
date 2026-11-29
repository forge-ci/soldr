"""Tests for Dell dispatcher availability from Signal's public pool status."""

from __future__ import annotations

import importlib.util
import io
import json
from pathlib import Path

import pytest

SCRIPT = Path(__file__).resolve().parents[1] / ".github" / "scripts" / "fleet_route.py"
spec = importlib.util.spec_from_file_location("fleet_route", SCRIPT)
assert spec and spec.loader
fr = importlib.util.module_from_spec(spec)
spec.loader.exec_module(fr)

LABELS = ["self-hosted", "forge-pool"]
ORG = "forge-ci"


def _status(*hosts: object) -> dict:
    return {
        "schema": "forge-ci.pool-status",
        "version": 1,
        "orgs": {ORG: {"state": "ok", "dispatcher": {"hosts": list(hosts)}}},
    }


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


@pytest.mark.parametrize("status", [None, {"schema": "unexpected"}, _status(None)])
def test_unknown_status_keeps_the_pool_preference(status: object) -> None:
    assert fr.pool_unavailable(status, ORG, LABELS) is None


@pytest.mark.parametrize("unavailable", [True, False, None])
def test_main_writes_only_confirmed_outages(
    unavailable: bool | None, tmp_path: Path, monkeypatch: pytest.MonkeyPatch
) -> None:
    if unavailable is not None:
        status = _status() if unavailable else _status({"age_s": 2, "labels": LABELS})
        monkeypatch.setattr(
            fr,
            "urlopen",
            lambda *args, **kwargs: io.BytesIO(json.dumps(status).encode()),
        )
    else:

        def timeout(*_args: object, **_kwargs: object) -> None:
            raise TimeoutError

        monkeypatch.setattr(fr, "urlopen", timeout)
    out = tmp_path / "out"
    monkeypatch.setenv("GITHUB_OUTPUT", str(out))
    monkeypatch.setenv("FLEET_LABELS", json.dumps(LABELS))
    monkeypatch.setenv("FLEET_ORG", ORG)
    assert fr.main() == 0
    assert out.read_text(encoding="utf-8") == (
        f"pool-unavailable={str(unavailable is True).lower()}\n"
    )
