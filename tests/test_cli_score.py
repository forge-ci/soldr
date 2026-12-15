"""Guard the distinction between schedule estimates and measured wall time."""

import gzip
import json
from pathlib import Path

import pytest
from conftest import load_script_module

SCORE = load_script_module(Path(__file__).parents[1] / "ci/cli_score.py")


def sample(path: Path, wall: float, lib: float, rss: int = 100) -> str:
    data = {
        "wall": wall,
        "revision": path.name.split("-")[0],
        "soldr": "0.9",
        "compiler": "nightly",
        "cpu": "cpu",
        "logical_cpus": 8,
        "ram_kib": 1000,
        "settings": {"profile": "dev"},
        "command": [str(path / "soldr"), "--no-cache", "cargo", "build"],
        "max_child_rss_kib": rss,
        "report": {
            "hits": None,
            "misses": None,
            "units": [
                {
                    "package": "soldr-cache",
                    "target": "",
                    "start": 0,
                    "duration": 4,
                    "frontend": 1,
                },
                {
                    "package": "soldr-cli-build",
                    "target": "",
                    "start": 1,
                    "duration": 2,
                    "frontend": 1,
                },
                {
                    "package": "soldr-cli",
                    "target": "",
                    "start": 2,
                    "duration": lib,
                    "frontend": 3,
                },
                {
                    "package": "soldr-cli",
                    "target": 'soldr "bin"',
                    "start": 2 + lib,
                    "duration": 1,
                    "link": 0.9,
                },
            ],
        },
    }
    path.write_text(json.dumps(data))
    return path.name


def layout(
    root: Path, name: str, added: int, wall: float, *, rss: int = 100, count: int = 7
):
    pairs = [
        [sample(root / f"base-{i}", 10, 7), sample(root / f"{name}-{i}", wall, 4, rss)]
        for i in range(count)
    ]
    return {"added": added, "pairs": {"gc": pairs}}


def test_score_wall_and_reject_regressions(tmp_path):
    plan = {
        "weights": {"gc": 1},
        "layouts": {
            "slower": layout(tmp_path, "slower", 1, 11),
            "memory": layout(tmp_path, "memory", 1, 7, rss=130),
            "tie": layout(tmp_path, "tie", 0, 10),
            "pilot": layout(tmp_path, "pilot", 1, 7, count=3),
        },
    }
    result = SCORE.score(tmp_path, plan)
    assert result.choice == "baseline"
    assert result.layouts["slower"].scenarios["gc"].delta_seconds == 1
    assert "wall" in result.layouts["slower"].flags[0]
    assert "RSS" in result.layouts["memory"].flags[0]
    assert "pairs" in result.layouts["pilot"].flags[0]


def test_near_tie_prefers_smaller_split(tmp_path):
    plan = {
        "weights": {"gc": 1},
        "layouts": {
            "larger": layout(tmp_path, "larger", 3, 8),
            "smaller": layout(tmp_path, "smaller", 1, 8.2),
        },
    }
    result = SCORE.score(tmp_path, plan)
    assert result.choice == "smaller"
    assert result.layouts["larger"].interval == SCORE.Interval(0.8, 0.8)


def test_missing_workload_or_duplicate_run_is_an_error(tmp_path):
    plan = {
        "weights": {"gc": 1, "warm": 1},
        "layouts": {"a": layout(tmp_path, "a", 1, 7)},
    }
    with pytest.raises(ValueError, match="workload"):
        SCORE.score(tmp_path, plan)
    plan["layouts"]["a"]["pairs"]["warm"] = plan["layouts"]["a"]["pairs"]["gc"]
    with pytest.raises(ValueError, match="duplicate"):
        SCORE.score(tmp_path, plan)


def test_model_metadata_overlap_vs_one_slot(tmp_path):
    plan = {
        "sample": sample(tmp_path / "warm", 10, 7),
        "jobs": 2,
        "overhead": 0.25,
        "layouts": {
            "gc": [
                {
                    "package": "gc",
                    "ready_after": ["soldr-cache"],
                    "duration": 3,
                    "frontend": 1.5,
                }
            ],
            "reuse": [
                {
                    "package": "soldr-cli-build",
                    "ready_after": ["soldr-cache"],
                    "duration": 3,
                    "frontend": 1.5,
                }
            ],
        },
    }
    results = SCORE.model(tmp_path, plan)
    assert results["gc"].finish == pytest.approx(1 + 0.25 + 1.5 + 4 + 1)
    assert results["reuse"].finish == pytest.approx(1 + 1 + 1.5 + 4 + 1)
    assert results["gc"].added == 1
    assert results["reuse"].added == 0
    plan["jobs"] = 1
    assert SCORE.model(tmp_path, plan)["gc"].finish == pytest.approx(
        1 + 0.25 + 3 + 4 + 1
    )


def test_compressed_samples_reject_mismatched_toolchains(tmp_path):
    trial = layout(tmp_path, "gc", 1, 8)
    plan = {"weights": {"gc": 1}, "layouts": {"pilot": trial}}
    pair = trial["pairs"]["gc"][0]
    candidate = tmp_path / pair[1]
    pair[1] += ".json.gz"
    packed = tmp_path / pair[1]
    packed.write_bytes(gzip.compress(candidate.read_bytes()))
    assert SCORE.score(tmp_path, plan).choice == "pilot"
    data = json.loads(candidate.read_bytes())
    data["compiler"] = "different-nightly"
    packed.write_bytes(gzip.compress(json.dumps(data).encode()))
    with pytest.raises(ValueError, match="controls"):
        SCORE.score(tmp_path, plan)


def test_measured_metadata_release_can_follow_frontend(tmp_path):
    path = tmp_path / "warm"
    sample(path, 10, 7)
    data = json.loads(path.read_text())
    units = data["report"]["units"]
    units[0]["metadata_unlocks"] = [7]
    units[1].update(index=7, start=2)
    path.write_text(json.dumps(data))
    cut = {
        "package": "gc",
        "ready_after": ["soldr-cache"],
        "duration": 3,
        "frontend": 1.5,
    }
    plan = {"sample": "warm", "jobs": 2, "overhead": 0.25, "layouts": {"pilot": [cut]}}
    result = SCORE.model(tmp_path, plan)["pilot"]
    assert result.facade_start == pytest.approx(2 + 0.25 + 1.5)
    assert result.edits[0].seconds == 5


def test_weighted_decision_includes_unfavorable_scenario(tmp_path):
    cold = layout(tmp_path, "cold", 1, 7)
    warm = [
        [
            sample(tmp_path / f"base-w{i}", 10, 7),
            sample(tmp_path / f"cold-w{i}", 10.4, 4),
        ]
        for i in range(7)
    ]
    cold["pairs"]["warm"] = warm
    plan = {"weights": {"gc": 1, "warm": 9}, "layouts": {"candidate": cold}}
    result = SCORE.score(tmp_path, plan)
    assert result.layouts["candidate"].ratio == pytest.approx(1.006)
    assert result.choice == "baseline"


def test_uncertain_gain_does_not_win(tmp_path):
    trial = layout(tmp_path, "gc", 1, 8)
    for i in range(3):
        sample(tmp_path / f"gc-{i}", 11, 4)
    result = SCORE.score(tmp_path, {"weights": {"gc": 1}, "layouts": {"gc": trial}})
    assert result.layouts["gc"].ratio == pytest.approx(0.8)
    assert result.layouts["gc"].interval.high > 1
    assert result.choice == "baseline"


def test_unchanged_layout_competes_with_reuse(tmp_path):
    trial = layout(tmp_path, "reuse", 0, 9.8)
    result = SCORE.score(tmp_path, {"weights": {"gc": 1}, "layouts": {"reuse": trial}})
    assert not result.layouts["reuse"].flags
    assert result.choice == "baseline"
