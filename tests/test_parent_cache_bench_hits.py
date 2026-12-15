"""soldr#4632: the soldr-on-soldr sibling benchmark reports and gates hit rates."""

from __future__ import annotations

from pathlib import Path
from typing import Any

import pytest
from conftest import load_script_module

REPO_ROOT = Path(__file__).resolve().parents[1]
bench = load_script_module(REPO_ROOT / "bench" / "parent_cache_bench.py")
hit_counts = load_script_module(REPO_ROOT / "bench" / "hit_counts.py")


def _result(hits: int | None, missed: list[str]) -> Any:
    counts = hit_counts.SampleCounts(
        hits,
        None if hits is None else len(missed),
        tuple(hit_counts.MissCount(name, 1) for name in missed),
    )
    return bench.BuildResult(label="B", seconds=5.6, counts=counts)


def _floors(*specs: str) -> Any:
    return bench.parse_hit_floors(list(specs))


def test_parse_hit_floors() -> None:
    floors = bench.parse_hit_floors(["in-tree=0.95", "external=0", "in-tree=0.9"])
    assert [(f.layout, f.fraction) for f in floors] == [
        ("external", 0.0),
        ("in-tree", 0.9),
    ]
    for bad in ("in-tree", "outside=0.5", "in-tree=1.5"):
        with pytest.raises(ValueError):
            bench.parse_hit_floors([bad])


def test_hit_rate() -> None:
    assert bench.BuildResult("B", 1.0, None).hit_rate is None
    assert _result(None, []).hit_rate is None
    assert _result(3, ["a"]).hit_rate == pytest.approx(0.75)


def test_floor_passes_and_fails_naming_missed_crates() -> None:
    siblings = {
        "in-tree": _result(833, []),
        "external": _result(800, ["serde_core", "serde", "soldr_cli"]),
    }
    assert bench.check_hit_floors(siblings, _floors("in-tree=0.95")) == []
    errors = bench.check_hit_floors(siblings, _floors("in-tree=0.95", "external=0.999"))
    assert len(errors) == 1
    assert errors[0].startswith("external: hit rate 99.6% (800 HIT, 3 MISS)")
    assert "serde_core, serde, soldr_cli" in errors[0]


def test_floor_without_a_summary_or_layout_fails() -> None:
    errors = bench.check_hit_floors(
        {"in-tree": _result(None, [])}, _floors("in-tree=0.5")
    )
    assert errors and "no `soldr: cache" in errors[0]
    errors = bench.check_hit_floors({}, _floors("external=0.5"))
    assert errors == ["external: hit floor set but the layout was not built"]


def test_sibling_json_shape() -> None:
    row = bench.sibling_json("external", _result(31, ["serde"]))
    assert row == {
        "layout": "external",
        "wall_seconds": 5.6,
        "hits": 31,
        "misses": 1,
        "missed_crates": ["serde"],
        "hit_rate": pytest.approx(31 / 32),
    }


def test_external_layout_sets_an_outside_target_dir(tmp_path: Path) -> None:
    external = bench._sibling_target_dir("external", tmp_path)
    assert external == str(tmp_path / "target-b-external")
    # None removes an inherited CARGO_TARGET_DIR so B uses <worktree>/target.
    assert bench._sibling_target_dir("in-tree", tmp_path) is None
