"""Regression fixtures for the pinned nightly timing format."""

import json
from pathlib import Path

import pytest

from conftest import load_script_module

parse_report = load_script_module(
    Path(__file__).parents[1] / "ci" / "cli_partition.py"
).parse_report


def test_overlap_and_cache():
    units = [
        {
            "i": 0,
            "name": "a",
            "target": "",
            "start": 1,
            "duration": 3,
            "unblocked_units": [],
            "unblocked_rmeta_units": [1],
            "sections": [["frontend", {"start": 0, "end": 1}]],
        },
        {
            "i": 1,
            "name": "b",
            "target": " bin",
            "start": 2,
            "duration": 3,
            "unblocked_units": [],
            "unblocked_rmeta_units": [],
            "sections": [["link", {"start": 2, "end": 3}]],
        },
    ]
    html = "const UNIT_DATA = " + json.dumps(units) + ";"
    sample = parse_report(html, "soldr: cache 1 HIT, 1 MISS (50% hit rate)", True)
    assert sample.span == 4
    assert sample.work == 6
    assert sample.units[1].link == 1
    assert sample.units[0].metadata_unlocks == [1]
    assert (sample.hits, sample.misses) == (1, 1)
    with pytest.raises(ValueError, match="cache"):
        parse_report(html, "", True)


@pytest.mark.parametrize("html", ["invalid", "const UNIT_DATA = [];"])
def test_reject_missing_timings(html: str):
    with pytest.raises(ValueError):
        parse_report(html, "", False)


def test_cache_and_phase_data_are_not_inferred():
    row = {
        "i": 0,
        "name": "linker",
        "target": "",
        "start": 0,
        "duration": 1,
        "unblocked_units": [],
        "unblocked_rmeta_units": [],
        "sections": None,
    }
    html = "const UNIT_DATA = " + json.dumps([row])
    sample = parse_report(html, "", False)
    assert sample.hits is None
    assert sample.units[0].link is None
    with pytest.raises(ValueError, match="cache"):
        parse_report(html, "soldr: cache 1 HIT, 0 MISS", False)


def test_reject_hidden_reuse(tmp_path):
    module = load_script_module(Path(__file__).parents[1] / "ci" / "cli_partition.py")
    event = {
        "reason": "compiler-artifact",
        "filenames": [str(tmp_path / "lib.rlib")],
        "target": {"name": "soldr_cli"},
        "fresh": False,
    }
    events = json.dumps(event)
    assert module.verify_rebuild(events, tmp_path) == 1
    with pytest.raises(ValueError, match="outside"):
        module.verify_rebuild(events, tmp_path / "other")
    with pytest.raises(ValueError, match="fresh"):
        module.verify_rebuild(json.dumps({**event, "fresh": True}), tmp_path)


def test_cold_cache_only_allows_reuse_inside_this_build(tmp_path):
    module = load_script_module(Path(__file__).parents[1] / "ci" / "cli_partition.py")
    log = tmp_path / "compile_journal.jsonl"
    miss = json.dumps({"outcome": "miss", "context_key": "a"})
    hit = json.dumps({"outcome": "hit", "context_key": "a"})
    log.write_text(f"{hit}\n{miss}\n")
    with pytest.raises(ValueError, match="unexplained"):
        module.verify_cold_journal(tmp_path, 1, 1)
    log.write_text(f"{miss}\n{hit}\n")
    module.verify_cold_journal(tmp_path, 1, 1)
    with pytest.raises(ValueError, match="summary"):
        module.verify_cold_journal(tmp_path, 0, 1)
