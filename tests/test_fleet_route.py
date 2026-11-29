"""fleet_route.py: the ci.yml `fleet` selector's runs-on decision."""

from __future__ import annotations

import importlib.util
import json
import sys
from pathlib import Path

import pytest

SCRIPT = Path(__file__).resolve().parents[1] / ".github" / "scripts" / "fleet_route.py"
spec = importlib.util.spec_from_file_location("fleet_route", SCRIPT)
assert spec and spec.loader
fr = importlib.util.module_from_spec(spec)
sys.modules["fleet_route"] = fr
spec.loader.exec_module(fr)

POOL = '["self-hosted","forge-pool"]'
HOSTED = '"ubuntu-24.04"'


def decide(**kw: str):  # noqa: ANN201 -- fleet_route.Route
    args = {"mode": "", "labels": POOL, "selected": "", "same_repo": "true"} | kw
    return fr.decide(**args)


def test_auto_uses_the_selector_answer() -> None:
    assert json.loads(decide(selected=POOL).runs_on) == ["self-hosted", "forge-pool"]


def test_auto_without_an_answer_is_hosted() -> None:
    # pool-select failed or timed out: never block on the pool.
    route = decide(selected="")
    assert route.runs_on == HOSTED and "no selector answer" in route.reason


def test_selector_hosted_answer_is_standard_hosted() -> None:
    assert decide(selected='"ubuntu-latest"').runs_on == HOSTED


@pytest.mark.parametrize(
    "bad", ['"macos-15"', '"ubuntu-24.04-64core"', "{", '["x"]', "3"]
)
def test_cost_guard_only_standard_hosted_or_the_pool(bad: str) -> None:
    assert decide(selected=bad).runs_on == HOSTED


def test_fork_is_always_hosted() -> None:
    assert decide(same_repo="false", mode="pool", selected=POOL).runs_on == HOSTED


def test_unset_labels_is_hosted() -> None:
    assert decide(labels="", mode="pool").runs_on == HOSTED


def test_kill_switch_hosted() -> None:
    route = decide(mode="hosted", selected=POOL)
    assert route.runs_on == HOSTED and "FORGE_POOL_MODE=hosted" in route.reason


def test_kill_switch_pool_skips_selection() -> None:
    assert json.loads(decide(mode="pool").runs_on) == ["self-hosted", "forge-pool"]


def test_unknown_mode_is_auto() -> None:
    assert decide(mode="bogus", selected="").runs_on == HOSTED


def test_main_writes_output_and_logs(tmp_path: Path, monkeypatch, capsys) -> None:
    out = tmp_path / "out"
    monkeypatch.setenv("GITHUB_OUTPUT", str(out))
    monkeypatch.setenv("FLEET_MODE", "hosted")
    monkeypatch.setenv("FLEET_LABELS", POOL)
    monkeypatch.setenv("FLEET_SELECTED", "")
    monkeypatch.setenv("FLEET_SAME_REPO", "true")
    assert fr.main() == 0
    assert out.read_text() == f"runs-on={HOSTED}\n"
    assert "::notice title=fleet::" in capsys.readouterr().out
