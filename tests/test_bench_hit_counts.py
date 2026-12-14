"""soldr#4632: benchmark cells carry hit counts, and a gate fails on lost hits."""

from __future__ import annotations

import copy
import json
import shutil
import subprocess
import sys
from pathlib import Path
from typing import Any

import pytest
from conftest import load_script_module

REPO_ROOT = Path(__file__).resolve().parents[1]
hit_counts = load_script_module(REPO_ROOT / "bench" / "hit_counts.py")

OUT_DIR_CRATES = ["serde_core", "serde", "serde_json", "demo_small"]

# The OUT_DIR misses measured before forge-ci/zccache#2359 was ported into
# soldr's vendored zccache (soldr#4919): the shape the expected-miss list
# had, kept here so the stale-entry and allowlist behaviour stays tested.
PRE_FIX_EXPECTED_MISSES: list[dict] = [
    {
        "cell": "comparison/rust-only/worktree-share",
        "crates": ["serde_core", "serde", "serde_json", "demo_small"],
        "issue": "forge-ci/zccache#2359",
        "reason": "Sibling checkout with an external target dir: serde_core and serde include a generated file from OUT_DIR, whose absolute path zccache does not remap, so they miss; serde_json and the binary miss because their --extern inputs changed. Measured in Benchmark Stats run 47016965014 (31 HIT, 4 MISS). Delete this entry when the zccache pin includes the OUT_DIR remap.",
    },
    {
        "cell": "comparison/rust-c/worktree-share",
        "crates": ["thiserror", "serde_core", "serde", "serde_json", "rust_native"],
        "issue": "forge-ci/zccache#2359",
        "reason": "Same OUT_DIR cause as rust-only; thiserror also includes a generated file. Measured in Benchmark Stats run 47016965014 (38 HIT, 5 MISS). Delete this entry when the zccache pin includes the OUT_DIR remap.",
    },
]
RUST_C_OUT_DIR_CRATES = [
    "thiserror",
    "serde_core",
    "serde",
    "serde_json",
    "rust_native",
]


def _log(hits: int, missed: list[str], *, color: bool = False) -> str:
    """A soldr build log shaped like a CI one: timestamps, cargo lines, color."""
    hit_tag = "\x1b[32m[HIT!]\x1b[0m" if color else "[HIT!]"
    miss_tag = "\x1b[33m[MISS]\x1b[0m" if color else "[MISS]"
    lines = ["   Compiling proc-macro2 v1.0.95"]
    lines += [f"    0.{i:02d} soldr[cache] dep{i} {hit_tag}" for i in range(hits)]
    lines += [
        f"    1.{i:02d} soldr[cache] {name} {miss_tag}" for i, name in enumerate(missed)
    ]
    lines.append("    0.50 soldr[cache] harness [NC]")
    lines.append("    Finished `release` profile [optimized] target(s) in 3.01s")
    summary_hits = f"\x1b[32m{hits} HIT\x1b[0m" if color else f"{hits} HIT"
    lines.append(
        f"    3.05 soldr: cache {summary_hits}, {len(missed)} MISS "
        "(89% hit rate, saved 9.1s)"
    )
    return "\n".join(lines) + "\n"


def _cell(hits: int, missed: list[str]) -> dict:
    counts = hit_counts.aggregate([hit_counts.parse_log(_log(hits, missed))])
    return counts.to_json()


def _row(benchmark: str, scenario: str, tool: str, counts: dict | None) -> dict:
    return {
        "benchmark": benchmark,
        "scenario_key": scenario,
        "tool": tool,
        "wall_ms": 100,
        **(counts or {"hits": None, "misses": None, "missed_crates": None}),
    }


def _comparison(sibling_external: dict, rust_c_external: dict | None = None) -> dict:
    # Default: the rust-c sibling cell as measured today (38 HIT / 5 MISS).
    rust_c_external = rust_c_external or _cell(38, RUST_C_OUT_DIR_CRATES)
    rows = []
    for benchmark, units, external in (
        ("rust-only", 35, sibling_external),
        ("rust-c", 43, rust_c_external),
    ):
        rows.append(_row(benchmark, "warm", "bare", None))
        rows.append(_row(benchmark, "warm", "soldr", _cell(units, [])))
        rows.append(_row(benchmark, "worktree-share", "soldr", external))
        rows.append(_row(benchmark, "worktree-share-intree", "soldr", _cell(units, [])))
    return {"results": rows}


def _expectations(tmp_path: Path, expected_misses: list[dict] | None) -> Any:
    doc = json.loads((REPO_ROOT / "bench" / "cache_hit_expectations.json").read_text())
    if expected_misses is not None:
        doc["expected_misses"] = expected_misses
    path = tmp_path / "expectations.json"
    path.write_text(json.dumps(doc), encoding="utf-8")
    return hit_counts.Expectations.load(path)


def test_parse_reads_summary_and_names_missed_crates_through_color() -> None:
    for color in (False, True):
        counts = hit_counts.parse_log(_log(31, OUT_DIR_CRATES, color=color))
        assert (counts.hits, counts.misses) == (31, 4)
        assert counts.missed_crates == OUT_DIR_CRATES


def test_parse_without_summary_is_unknown() -> None:
    counts = hit_counts.parse_log("   Compiling foo v0.1.0\n")
    assert counts.hits is None and counts.misses is None
    cell = hit_counts.aggregate([counts])
    assert cell.hits is None


def test_aggregate_reports_worst_sample_and_union_of_misses() -> None:
    samples = [
        hit_counts.parse_log(_log(35, [])),
        hit_counts.parse_log(_log(33, ["serde", "serde_json"])),
        hit_counts.parse_log(_log(34, ["serde_core"])),
    ]
    cell = hit_counts.aggregate(samples)
    assert (cell.hits, cell.misses) == (33, 2)
    assert cell.missed_crates == ["serde", "serde_json", "serde_core"]
    assert [s["hits"] for s in cell.to_json()["per_sample"]] == [35, 33, 34]


def test_red_today_the_gate_names_the_out_dir_misses(tmp_path: Path) -> None:
    """Acceptance RED: with no expected-miss entry, today's measured sibling
    cell (31 HIT / 4 MISS) fails and names every missed crate."""
    expectations = _expectations(tmp_path, [])
    errors = hit_counts.gate_comparison(
        _comparison(_cell(31, OUT_DIR_CRATES)), expectations
    )
    joined = "\n".join(errors)
    assert "comparison/rust-only/worktree-share" in joined
    for name in OUT_DIR_CRATES:
        assert name in joined
    assert "fewer than the 35 HIT" in joined


def test_expected_misses_keep_the_gate_green_until_the_fix(
    tmp_path: Path,
) -> None:
    expectations = _expectations(tmp_path, PRE_FIX_EXPECTED_MISSES)
    document = _comparison(_cell(31, OUT_DIR_CRATES))
    assert hit_counts.gate_comparison(document, expectations) == []


def test_an_unexpected_miss_still_fails_beside_the_expected_ones(
    tmp_path: Path,
) -> None:
    expectations = _expectations(tmp_path, PRE_FIX_EXPECTED_MISSES)
    document = _comparison(_cell(30, [*OUT_DIR_CRATES, "itoa"]))
    errors = hit_counts.gate_comparison(document, expectations)
    assert errors == [
        "comparison/rust-only/worktree-share: 30 HIT, 5 MISS; missed itoa",
        "comparison/rust-only/worktree-share: 30 HIT is fewer than the 35 HIT of "
        "clean-target cell comparison/rust-only/warm beyond the 4 expected misses",
    ]


def test_green_after_the_fix_the_stale_entry_fails_until_deleted(
    tmp_path: Path,
) -> None:
    """Once zccache#2359 is pinned the cells report 35/35 and 43/43. The
    expected-miss entries then fail as stale, and deleting them is GREEN."""
    fixed = _comparison(_cell(35, []), _cell(43, []))

    stale = hit_counts.gate_comparison(
        fixed, _expectations(tmp_path, PRE_FIX_EXPECTED_MISSES)
    )
    assert len(stale) == 2
    assert all("now hit" in e and "forge-ci/zccache#2359" in e for e in stale)

    assert hit_counts.gate_comparison(fixed, _expectations(tmp_path, [])) == []


def test_reverting_the_fix_turns_the_gate_red_again(tmp_path: Path) -> None:
    expectations = _expectations(tmp_path, [])
    errors = hit_counts.gate_comparison(
        _comparison(_cell(31, OUT_DIR_CRATES)), expectations
    )
    assert any("serde_json" in e for e in errors)


def test_a_cell_without_counts_fails_rather_than_passing(tmp_path: Path) -> None:
    expectations = _expectations(tmp_path, [])
    document = _comparison(_cell(35, []))
    for row in document["results"]:
        if row["tool"] == "soldr" and row["scenario_key"] == "worktree-share-intree":
            row.update({"hits": None, "misses": None})
    errors = hit_counts.gate_comparison(document, expectations)
    assert any("no `soldr: cache" in e for e in errors)


def test_misses_without_per_unit_lines_fail(tmp_path: Path) -> None:
    expectations = _expectations(tmp_path, [])
    document = _comparison(_cell(35, []))
    sibling = next(
        r
        for r in document["results"]
        if r["tool"] == "soldr" and r["scenario_key"] == "worktree-share"
    )
    sibling.update({"hits": 33, "misses": 2, "missed_crates": [], "missed_units": {}})
    errors = hit_counts.gate_comparison(document, expectations)
    assert any("no per-unit" in e for e in errors)


def test_missing_cell_fails(tmp_path: Path) -> None:
    expectations = _expectations(tmp_path, [])
    document = _comparison(_cell(35, []))
    document["results"] = [
        r for r in document["results"] if r["scenario_key"] != "worktree-share-intree"
    ]
    errors = hit_counts.gate_comparison(document, expectations)
    assert any("worktree-share-intree: cell missing" in e for e in errors)


def test_canaries_gate(tmp_path: Path) -> None:
    expectations = _expectations(tmp_path, [])
    cache = {name: _cell(171, []) for name in expectations.canaries_all_hit}
    assert hit_counts.gate_canaries({"cache": cache}, expectations) == []

    broken = copy.deepcopy(cache)
    broken["worktree-share-medium-warm"] = _cell(170, ["regex_automata"])
    errors = hit_counts.gate_canaries({"cache": broken}, expectations)
    assert errors == [
        "canaries/worktree-share-medium-warm: 170 HIT, 1 MISS; missed regex_automata"
    ]
    assert hit_counts.gate_canaries({"wall_ms": {}}, expectations)


def test_expectations_reject_an_entry_without_an_issue(tmp_path: Path) -> None:
    with pytest.raises(ValueError, match="needs crates and an issue"):
        _expectations(tmp_path, [{"cell": "x", "crates": ["a"], "issue": ""}])


def test_cli_parse_and_gate(tmp_path: Path, capsys: pytest.CaptureFixture[str]) -> None:
    log = tmp_path / "b.log"
    log.write_text(_log(31, OUT_DIR_CRATES), encoding="utf-8")
    assert hit_counts.main(["parse", str(log)]) == 0
    parsed = json.loads(capsys.readouterr().out)
    assert parsed["missed_crates"] == OUT_DIR_CRATES and parsed["hits"] == 31

    comparison = tmp_path / "comparison.json"
    comparison.write_text(json.dumps(_comparison(_cell(31, OUT_DIR_CRATES))))
    empty = tmp_path / "empty.json"
    doc = json.loads((REPO_ROOT / "bench" / "cache_hit_expectations.json").read_text())
    doc["expected_misses"] = []
    empty.write_text(json.dumps(doc))
    rc = hit_counts.main(
        ["gate", "--comparison", str(comparison), "--expectations", str(empty)]
    )
    out = capsys.readouterr().out
    assert rc == 1
    assert "::error" in out and "serde_core" in out
    # The checked-in expectations no longer tolerate the pre-#4919 misses.
    assert hit_counts.main(["gate", "--comparison", str(comparison)]) == 1


def test_every_expected_miss_names_an_issue_and_a_gated_cell() -> None:
    doc = json.loads((REPO_ROOT / "bench" / "cache_hit_expectations.json").read_text())
    cells = {
        f"comparison/{b}/{s}"
        for b in ("rust-only", "rust-c")
        for s in doc["comparison"]["all_hit"]
    } | {f"canaries/{n}" for n in doc["canaries"]["all_hit"]}
    for entry in doc["expected_misses"]:
        assert entry["cell"] in cells
        assert entry["issue"] == "forge-ci/zccache#2359"


def _function_body(text: str, name: str) -> str:
    start = text.index(f"{name}() {{")
    end = text.index("\n}\n", start) + 3
    return text[start:end]


@pytest.mark.skipif(
    shutil.which("bash") is None or shutil.which("jq") is None,
    reason="needs bash and jq",
)
def test_comparison_cell_records_counts_samples_and_runner(tmp_path: Path) -> None:
    """run_comparison.sh: a soldr cell's sample logs become hits, misses,
    missed_crates, every sample and the runner on the published row."""
    script = (REPO_ROOT / "bench" / "run_comparison.sh").read_text(encoding="utf-8")
    helpers = "".join(
        _function_body(script, name)
        for name in (
            "now_ms",
            "elapsed_ms",
            "json_escape",
            "append_result",
            "measure_command",
            "median_ms",
            "samples_json",
            "cell_counts",
        )
    )
    log_text = _log(31, OUT_DIR_CRATES).replace("'", "")
    out = tmp_path / "results.jsonl"
    program = f"""set -euo pipefail
HERE={REPO_ROOT / "bench"}
BENCH_PYTHON={sys.executable}
RESULTS_JSONL={out}
RUNNER_JSON='{{"environment":"local","cpus":2}}'
CELL_LOG=""
{helpers}
fake_build() {{ printf '%s' '{log_text}' >&2; }}
samples=() logs=()
for idx in 1 2; do
    CELL_LOG="{tmp_path}/logs/sample-${{idx}}.log"
    samples+=("$(measure_command "cell sample ${{idx}}" fake_build)")
    CELL_LOG=""
    logs+=("{tmp_path}/logs/sample-${{idx}}.log")
done
counts="$(cell_counts soldr "${{logs[@]}}")"
append_result rust-only demo-small worktree-share "Agent worktree" worktree-share soldr soldr cmd "$(median_ms "${{samples[@]}}")" 7 median null null "$counts" "$(samples_json "${{samples[@]}}")"
append_result rust-only demo-small worktree-share "Agent worktree" worktree-share bare bare cmd 9 7 median null null "$(cell_counts bare "${{logs[@]}}")" "[9,9]"
"""
    log = tmp_path / "bash.log"
    with log.open("w", encoding="utf-8") as sink:
        rc = subprocess.run(
            ["bash", "-c", program], check=False, stdout=sink, stderr=subprocess.STDOUT
        ).returncode
    assert rc == 0, log.read_text(encoding="utf-8")
    soldr_row, bare_row = (json.loads(line) for line in out.read_text().splitlines())

    assert soldr_row["hits"] == 31 and soldr_row["misses"] == 4
    assert soldr_row["missed_crates"] == OUT_DIR_CRATES
    assert soldr_row["samples"] == 2 and len(soldr_row["samples_ms"]) == 2
    assert soldr_row["runner"] == {"environment": "local", "cpus": 2}
    assert bare_row["hits"] is None and bare_row["missed_crates"] is None
    assert bare_row["samples_ms"] == [9, 9]


def test_checked_in_expectations_require_every_sibling_unit_to_hit() -> None:
    """soldr#4919 ported the OUT_DIR remap, so no sibling miss is expected."""
    doc = json.loads((REPO_ROOT / "bench" / "cache_hit_expectations.json").read_text())
    assert doc["expected_misses"] == []
