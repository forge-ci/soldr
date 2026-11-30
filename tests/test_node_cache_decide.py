"""Replay real cache behavior and exercise the node-local policy."""

import importlib
import json
import random
import sys
from pathlib import Path

import pytest
import yaml

SCRIPTS = Path(__file__).resolve().parents[1] / ".github" / "scripts"
sys.path.insert(0, str(SCRIPTS))

try:
    decide = importlib.import_module("node_cache_decide")
    probe = importlib.import_module("node_cache_probe")
finally:
    sys.path.pop(0)

SCENARIOS = Path(__file__).parent / "scenarios" / "node-cache"


def test_historical_replay():
    case = yaml.safe_load((SCENARIOS / "run-46329054483.yaml").read_text())
    legacy, target = [], []
    for layer in case["when"]["layers"]:
        observed = probe.replay_log(layer["log"])
        hit = observed.result == "hit"
        legacy_action = decide.decide_legacy(warm=case["given"]["warm"])
        legacy.append(
            {
                "action": legacy_action,
                "hit": hit,
                "downloaded_bytes": observed.downloaded_bytes,
                "seconds": layer["seconds"],
            }
        )
        decision = decide.decide_restore(
            decide.POLICIES[layer["layer"]],
            decide.Request(**layer["request"]),
            decide.Local(**layer.get("local", {})),
            hit,
        )
        target.append(
            {
                "action": decision.action,
                "decision": decision.reason,
                "downloaded_bytes": observed.downloaded_bytes
                if decision.action == "download"
                else 0,
            }
        )
    assert legacy == case["expect"]["legacy"]
    assert target == case["expect"]["target"]
    assert legacy[1]["action"] != target[1]["action"]


@pytest.mark.parametrize(
    "path",
    [
        path
        for path in sorted(SCENARIOS.glob("*.yaml"))
        if path.stem != "run-46329054483"
    ],
    ids=lambda path: path.stem,
)
def test_scenario(path):
    case = yaml.safe_load(path.read_text())
    assert case["source"].startswith("https://github.com/")
    given, when, expected = case["given"], case["when"], case["expect"]
    if "evict" in when:
        eviction = decide.decide_evict(
            entries=[decide.Entry(**entry) for entry in given["entries"]],
            **when["evict"],
        )
        assert {
            "evict": [entry.key for entry in eviction.victims],
            "warning": eviction.warning,
        } == expected
    elif "publish" in when:
        publication = decide.decide_publish(**when["publish"], **given)
        assert {
            "publish": publication.action,
            "warning": publication.warning,
        } == expected
    else:
        decision = decide.decide_restore(
            decide.POLICIES[when["layer"]],
            decide.Request(**when["request"]),
            decide.Local(**given["local"]),
            when["remote"],
        )
        assert {"action": decision.action, "decision": decision.reason} == expected
        if path.stem == "internal-private-clone":
            assert decision.private_clone
            assert decide.decide_publish(
                trust="internal", succeeded=True
            ) == decide.Publication("keep-private")


def test_changed_lint_key_leaves_other_layers_local():
    request = decide.Request("family-new", family="family-")
    old = decide.Local("family-old", present=True)
    driver = decide.Local(request.key, present=True)
    assert [
        decide.decide_restore(decide.POLICIES[layer], request, local).action
        for layer, local in (
            ("tier-2", old),
            ("dylint-trees", old),
            ("dylint-driver", driver),
        )
    ] == ["local", "download", "local"]
    assert decide.decide_legacy(warm=True) == "skip"


def test_restore_invariants_under_random_slot_state():
    rng = random.Random(4436)
    for _ in range(2000):
        layer = rng.choice(tuple(decide.POLICIES))
        trust = rng.choice(("trusted", "internal", "fork"))
        request = decide.Request(
            "family-new", family="family-", trust=trust, epoch=rng.randrange(2)
        )
        local = decide.Local(
            key=rng.choice((None, "", "family-new", "family-old", "other-new")),
            present=bool(rng.randrange(2)),
            intact=bool(rng.randrange(2)),
            dirty=bool(rng.randrange(2)),
            stale_lease=bool(rng.randrange(2)),
            trust=rng.choice(("trusted", "internal", "fork")),
            epoch=rng.randrange(2),
            schema=rng.randrange(2),
        )
        decisions = [
            decide.decide_restore(decide.POLICIES[layer], request, local, hint)
            for hint in (None, True, False)
        ]
        if decisions[0].action == "local":
            assert decisions[0] == decisions[1] == decisions[2]
            assert local.present and local.intact and not local.stale_lease
            assert local.schema == 1 and local.epoch == request.epoch
            assert trust != "fork" and local.trust == "trusted"
            assert local.key == request.key or (
                layer == "tier-2" and local.key and local.key.startswith("family-")
            )
            assert not local.dirty or layer == "tier-2"
        else:
            assert decisions[0].action == decisions[1].action == "download"
            assert decisions[2].action == "skip"


@pytest.mark.parametrize(
    ("outcome", "cache_hit", "matched_key", "result", "downloaded_bytes"),
    (
        ("skipped", "", "", "skip", 0),
        ("success", "true", "key", "hit", None),
        ("success", "false", "older-key", "hit", None),
        ("success", "", "", "miss", 0),
        ("failure", "", "", "failure", None),
    ),
)
def test_observe(outcome, cache_hit, matched_key, result, downloaded_bytes):
    assert probe.observe(outcome, cache_hit, matched_key) == probe.Observation(
        result, downloaded_bytes
    )


def test_probe_reports_all_layers_for_held_slot_without_using_warm_marker(
    tmp_path, monkeypatch, capsys
):
    slot = tmp_path / "slot"
    (slot / "dylint-trees" / "libraries").mkdir(parents=True)
    (slot / "dylint-trees" / "target").mkdir()
    (slot / ".warm").touch()
    (tmp_path / "forge-node-cache-slot").write_text(str(slot))
    for name, value in {
        "RUNNER_TEMP": str(tmp_path),
        "FORGE_NODE_CACHE_HELD": "1",
        "FORGE_NODE_CACHE_WARM": "1",
        "PROBE_TIER_2_KEY": "tier-key",
        "PROBE_DYLINT_TREES_KEY": "trees-key",
        "PROBE_DYLINT_DRIVER_KEY": "driver-key",
    }.items():
        monkeypatch.setenv(name, value)
    monkeypatch.setattr(sys, "argv", ["node_cache_probe.py", "probe"])
    probe.main()
    rows = [json.loads(line) for line in capsys.readouterr().out.splitlines()]
    assert [row["layer"] for row in rows] == list(decide.POLICIES)
    assert all(row["legacy_action"] == "skip" for row in rows)
    assert all(row["action"] == "download" for row in rows)
    assert rows[1]["payload_present"]
    assert rows[1]["decision"] == "local-stale"


def test_report_uses_restore_outcome_and_timer(tmp_path, monkeypatch, capsys):
    clock = tmp_path / "forge-node-cache-probe-clock"
    clock.write_text("100.0", encoding="utf-8")
    monkeypatch.setattr(probe.time, "monotonic", lambda: 102.25)
    monkeypatch.setenv("PROBE_OUTCOME", "success")
    monkeypatch.setenv("PROBE_CACHE_HIT", "true")
    probe.report(clock, "tier-2")
    assert json.loads(capsys.readouterr().out) == {
        "mode": "report-only",
        "layer": "tier-2",
        "result": "hit",
        "downloaded_bytes": None,
        "seconds": 2.25,
    }


def test_workflow_probe_uses_the_restore_keys_and_keeps_legacy_gates():
    workflow = SCRIPTS.parent / "workflows" / "_build-and-test.yml"
    jobs = yaml.safe_load(workflow.read_text())["jobs"]
    steps = next(job["steps"] for job in jobs.values() if "steps" in job)
    probe_index = next(
        index
        for index, step in enumerate(steps)
        if step.get("name") == "Probe node-local cache decisions (report only)"
    )
    probe_step = steps[probe_index]
    assert probe_step["continue-on-error"]
    for layer, step_id in (
        ("tier-2", "zccache_unit_store"),
        ("dylint-trees", "dylint_trees"),
        ("dylint-driver", "dylint_driver_cache"),
    ):
        index = next(i for i, step in enumerate(steps) if step.get("id") == step_id)
        restore = steps[index]
        key_env = f"PROBE_{layer.upper().replace('-', '_')}_KEY"
        assert probe_index < index
        assert probe_step["env"][key_env] == restore["with"]["key"]
        assert restore["if"] == "env.FORGE_NODE_CACHE_WARM != '1'"
        report = next(
            step
            for step in steps
            if step.get("name") == f"Report cache restore outcome ({layer})"
        )
        assert steps.index(report) > index
        assert report["continue-on-error"]
    tier = next(step for step in steps if step.get("id") == "zccache_unit_store")
    assert (
        probe_step["env"]["PROBE_TIER_2_FAMILY"]
        == tier["with"]["restore-keys"].splitlines()[0]
    )
